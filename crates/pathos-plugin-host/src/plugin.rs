//! The plugin, on the host's main thread.
//!
//! This host takes instruments only: a main output with one or two channels
//! and an input for notes in CLAP's form or MIDI. A single channel is played
//! on both sides. Audio inputs are silent, and other outputs are not played.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use clack_extensions::audio_ports::PluginAudioPorts;
use clack_extensions::latency::PluginLatency;
use clack_extensions::note_ports::{NoteDialect, NotePortInfoBuffer, PluginNotePorts};
use clack_extensions::params::{ParamInfoBuffer, ParamInfoFlags, PluginParams};
use clack_extensions::posix_fd::PluginPosixFd;
use clack_extensions::render::{PluginRender, RenderMode};
use clack_extensions::state::PluginState;
use clack_extensions::timer::{PluginTimer, TimerId};
use clack_host::plugin::features::INSTRUMENT;
use clack_host::prelude::*;
use pathos_plugin_ipc::message::{
    Activation, Change, MAX_ITEMS, MAX_TEXT, Mode, Parameter, PluginInfo, Reply,
};
use pathos_plugin_ipc::output;
use pathos_plugin_ipc::ring::MAX_FRAMES;
use pathos_plugin_ipc::state::LimitedState;
use pathos_plugin_ipc::values::{self, Answer, Item};
use pathos_plugin_ipc::wait::Waker;

use crate::audio::{AudioThread, Exchange, Form, Stopped};
use crate::callbacks::{Asked, Callbacks, MainThread, Shared, take};
use crate::files::{self, Watched, Watching};
use crate::parameters::{self, Limits};
use crate::ports::Layout;

/// How often a plugin may ask for a restart while it is activated, before the
/// host goes on with what it has.
const RESTARTS_AT_ONCE: usize = 4;

/// How often the host activates a plugin that changes its audio ports during
/// the activation, before it gives up.
const ACTIVATIONS_AT_ONCE: usize = 4;

/// A failure, for the user.
pub type Failure = String;

fn open(file: &Path) -> Result<PluginEntry, Failure> {
    if !file.exists() {
        return Err(format!("{} does not exist", file.display()));
    }
    // SAFETY: none can be given, since this runs native code that nobody has
    // checked. That is why it runs in this process, apart from the app.
    unsafe { PluginEntry::load(file) }
        .map_err(|error| format!("{} is not a CLAP plugin: {error}", file.display()))
}

/// The text in at most the length that a message can hold.
fn text(bytes: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    text.truncate(text.floor_char_boundary(MAX_TEXT));
    text
}

pub fn failed(reason: &str) -> Reply {
    Reply::Failed(text(reason.as_bytes()))
}

/// Lists the plugins in one file. One without an identifier, or with one that
/// cannot be sent, cannot be loaded and is left out.
pub fn list(file: &Path) -> Result<Vec<PluginInfo>, Failure> {
    let entry = open(file)?;
    let factory = entry
        .get_plugin_factory()
        .ok_or_else(|| format!("{} has no plugins", file.display()))?;
    let plugins = factory.plugin_descriptors().filter_map(|descriptor| {
        let id = descriptor.id()?.to_str().ok()?;
        (!id.is_empty() && id.len() <= MAX_TEXT).then(|| PluginInfo {
            id: id.to_owned(),
            name: text(descriptor.name().unwrap_or_default().to_bytes()),
            instrument: descriptor.features().any(|feature| feature == INSTRUMENT),
        })
    });
    Ok(plugins.take(MAX_ITEMS).collect())
}

/// A plugin that is active, and the form that it had before.
type Activated = (StoppedPluginAudioProcessor<Callbacks>, Form);

struct Active {
    thread: AudioThread,
    activation: Activation,
}

/// A group of values for the audio thread, which has not answered it yet.
struct Group {
    number: u64,
    /// Its values and then its end.
    items: Vec<Item>,
    /// How many of them are in the queue.
    sent: usize,
}

pub struct Plugin {
    instance: PluginInstance<Callbacks>,
    asked: Arc<Asked>,
    active: Option<Active>,
    /// Wakes the audio thread.
    waker: Waker,
    /// The main thread's end of the values, from the activation on.
    values: Option<values::Sender>,
    group: Option<Group>,
    /// The groups so far.
    groups: u64,
    /// The main thread's end of the plugin's outputs, from the activation on.
    outputs: Option<output::Receiver>,
    /// The parameters as the plugin last described them.
    limits: HashMap<ClapId, Limits>,
    /// Whether the plugin has CLAP's state extension.
    has_state: bool,
    /// Its own window, while it is open.
    window: Option<gui::Open>,
}

impl Plugin {
    pub fn load(file: &Path, id: &str, asked: Arc<Asked>, waker: Waker) -> Result<Self, Failure> {
        let entry = open(file)?;
        let name = CString::new(id).map_err(|_| "the identifier holds a zero".to_owned())?;
        let info = HostInfo::new(
            "pathos",
            "pathos",
            env!("CARGO_PKG_REPOSITORY"),
            env!("CARGO_PKG_VERSION"),
        )
        .map_err(|error| error.to_string())?;
        let for_main = asked.clone();
        let for_shared = asked.clone();
        let instance = PluginInstance::new(
            move |_| Shared(for_shared),
            move |_| MainThread::new(for_main),
            &entry,
            &name,
            &info,
        )
        .map_err(|error| format!("cannot load the plugin {id}: {error}"))?;
        let mut plugin = Self {
            instance,
            asked,
            active: None,
            waker,
            values: None,
            group: None,
            groups: 0,
            outputs: None,
            limits: HashMap::new(),
            has_state: false,
            window: None,
        };
        plugin.has_state = plugin.extension::<PluginState>().is_some();
        plugin.form()?;
        Ok(plugin)
    }

    fn extension<E>(&self) -> Option<E>
    where
        E: clack_host::extensions::Extension<
                ExtensionSide = clack_host::extensions::PluginExtensionSide,
            >,
    {
        self.instance.plugin_shared_handle().get_extension()
    }

    /// What the plugin takes and gives, or why this host cannot use it. CLAP
    /// lets a host read this only while the plugin is inactive.
    fn form(&mut self) -> Result<Form, Failure> {
        let params = self.extension();
        let notes: Option<PluginNotePorts> = self.extension();
        let audio: Option<PluginAudioPorts> = self.extension();
        let handle = self.instance.plugin_handle();
        let audio = audio.ok_or("the plugin has no audio output")?;
        let ports = Layout::read(&audio, &handle)?;
        let dialects = notes
            .filter(|notes| notes.count(&handle, true) > 0)
            .and_then(|notes| {
                let mut buffer = NotePortInfoBuffer::new();
                let port = notes.get(&handle, 0, true, &mut buffer)?;
                Some(port.supported_dialects)
            })
            .ok_or("the plugin takes no notes, so it is not an instrument")?;
        let dialect = [NoteDialect::Clap, NoteDialect::Midi]
            .into_iter()
            .find(|dialect| dialects.supports(*dialect))
            .ok_or("the plugin takes notes neither in CLAP's form nor as MIDI")?;
        Ok(Form {
            dialect,
            ports,
            params,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Activates the plugin and starts its audio thread, which gets values
    /// through `values` and `exchange` and gives outputs to `outputs`.
    /// Returns its latency.
    pub fn activate(
        &mut self,
        activation: Activation,
        exchange: Exchange,
        (values, outputs): (values::Sender, output::Receiver),
    ) -> Result<u32, Failure> {
        if activation.rate == 0 || !(1..=MAX_FRAMES).contains(&(activation.max_frames as usize)) {
            return Err("the rate or block size is not valid".to_owned());
        }
        if activation.mode == Mode::Offline
            && let Some(render) = self.extension::<PluginRender>()
        {
            let handle = self.instance.plugin_handle();
            if render.has_realtime_requirement(&handle) {
                return Err("the plugin works only in real time, so it cannot be frozen".to_owned());
            }
            // It would go on as for playback, and can leave out sound that is
            // not ready in real time.
            if render.set(&handle, RenderMode::Offline).is_err() {
                return Err(
                    "the plugin refuses to render offline, so it cannot be frozen".to_owned(),
                );
            }
        }
        let mut activated = self.activate_instance(activation)?;
        // What the plugin asks for at once is done before the first block,
        // so that the latency that the app gets is the final one.
        for _ in 0..RESTARTS_AT_ONCE {
            self.call_back();
            if !self.needs_restart() {
                break;
            }
            self.instance.deactivate(activated.0);
            activated = self.activate_instance(activation)?;
        }
        self.limits = self.limits();
        self.start_thread(activated, exchange, activation)?;
        self.values = Some(values);
        self.outputs = Some(outputs);
        Ok(self.latency())
    }

    /// The parameters as the plugin describes them now, or none if it has
    /// too many, so that each of its changes is another change.
    fn limits(&mut self) -> HashMap<ClapId, Limits> {
        let Some(params) = self.extension::<PluginParams>() else {
            return HashMap::new();
        };
        parameters::read(&params, &self.instance.plugin_handle()).unwrap_or_default()
    }

    /// Tells the app what the plugin reported on its audio thread about its
    /// parameters, in order, and any output that was lost.
    pub fn report(&mut self, tell: &mut impl FnMut(Reply)) {
        let mut outputs = Vec::new();
        if let Some(receiver) = &mut self.outputs {
            receiver.take(|output| outputs.push(output));
        }
        let params = self.extension::<PluginParams>();
        for output in outputs {
            let change = match output {
                Some(output) => {
                    let limits = ClapId::from_raw(parameters::id(output))
                        .and_then(|id| self.limits.get(&id).copied());
                    let handle = self.instance.plugin_handle();
                    let read = |id| params?.get_value(&handle, ClapId::from_raw(id)?);
                    parameters::change(output, limits, read)
                }
                None => Some(Change::Other),
            };
            // A project keeps no value of a plugin without state.
            if let Some(change) = change {
                let kept = if self.has_state {
                    change
                } else {
                    Change::Other
                };
                tell(Reply::Changed(kept));
            }
        }
    }

    /// Whether the plugin asked for a restart, or said that its ports have
    /// changed. Only the next reading of the ports ends the latter.
    fn needs_restart(&self) -> bool {
        take(&self.asked.restart) | self.ports_changed()
    }

    fn ports_changed(&self) -> bool {
        self.asked.ports_changed.load(Ordering::Acquire)
    }

    /// Reads the form of the plugin and activates it, again if its ports
    /// changed meanwhile, so that the form that this returns is the final one.
    fn activate_instance(&mut self, activation: Activation) -> Result<Activated, Failure> {
        for _ in 0..ACTIVATIONS_AT_ONCE {
            take(&self.asked.ports_changed);
            let form = self.form()?;
            let processor = self.activate_once(activation)?;
            if !self.ports_changed() {
                return Ok((processor, form));
            }
            self.instance.deactivate(processor);
        }
        Err("the plugin changes its audio ports each time that it is activated".to_owned())
    }

    fn activate_once(
        &mut self,
        activation: Activation,
    ) -> Result<StoppedPluginAudioProcessor<Callbacks>, Failure> {
        let set_activating = |instance: &PluginInstance<Callbacks>, activating| {
            instance.access_handler(|main: &MainThread| main.activating.set(activating));
        };
        set_activating(&self.instance, true);
        let configuration = PluginAudioConfiguration {
            sample_rate: f64::from(activation.rate),
            min_frames_count: 1,
            max_frames_count: activation.max_frames,
        };
        let processor = self.instance.activate(|_, _| (), configuration);
        set_activating(&self.instance, false);
        processor.map_err(|error| format!("cannot activate the plugin: {error}"))
    }

    fn start_thread(
        &mut self,
        (processor, form): Activated,
        exchange: Exchange,
        activation: Activation,
    ) -> Result<(), Failure> {
        let max_frames = activation.max_frames as usize;
        let thread = AudioThread::start(processor, exchange, form, max_frames, self.asked.clone())
            .map_err(|error| format!("cannot start the audio thread: {error}"))?;
        self.active = Some(Active { thread, activation });
        Ok(())
    }

    /// The latency, which CLAP lets a host read only while the plugin is
    /// active.
    pub fn latency(&mut self) -> u32 {
        match self.extension::<PluginLatency>() {
            Some(latency) if self.instance.is_active() => {
                latency.get(&self.instance.plugin_handle())
            }
            _ => 0,
        }
    }

    pub fn save_state(&mut self) -> Result<Vec<u8>, Failure> {
        let state: PluginState = self.extension().ok_or("the plugin has no state")?;
        // A failed write fails the state, even if the plugin then says that
        // it saved it.
        let mut saved = LimitedState::new();
        let result = state.save(&self.instance.plugin_handle(), &mut saved);
        let saved = saved.finish().map_err(|failure| failure.to_string())?;
        result.map_err(|_| "the plugin could not save its state")?;
        Ok(saved)
    }

    pub fn load_state(&mut self, saved: &[u8]) -> Result<(), Failure> {
        let state: PluginState = self.extension().ok_or("the plugin has no state")?;
        state
            .load(&self.instance.plugin_handle(), &mut &*saved)
            .map_err(|_| "the plugin could not load the state".to_owned())
    }

    /// The plugin's parameters and `values`, if all of them can be set. CLAP
    /// says that a host should not save and restore them for a plugin without
    /// the state extension, which the values of a project would do.
    fn checked(
        &mut self,
        values: &[(u32, f64)],
    ) -> Result<(PluginParams, Vec<(ClapId, f64)>), Failure> {
        self.extension::<PluginState>().ok_or(
            "the plugin cannot save its state, so CLAP does not let a host restore its parameters",
        )?;
        let params: PluginParams = self.extension().ok_or("the plugin has no parameters")?;
        let checked = parameters::checked(&params, &self.instance.plugin_handle(), values)?;
        Ok((params, checked))
    }

    /// Sets all of the parameters of an inactive plugin in one flush, or
    /// none. CLAP lets the main thread flush them only while the plugin is
    /// inactive; [`send_values`](Self::send_values) sets those of an active
    /// one.
    pub fn set_parameters(&mut self, values: &[(u32, f64)]) -> Result<(), Failure> {
        let (params, checked) = self.checked(values)?;
        let mut plugin = self
            .instance
            .inactive_plugin_handle()
            .ok_or("the plugin is active, so its audio thread sets them")?;
        let mut events = EventBuffer::with_capacity(checked.len());
        for value in checked {
            events.push(&parameters::event(value));
        }
        params.flush(&mut plugin, &events.as_input(), &mut OutputEvents::void());
        Ok(())
    }

    /// Sends all of the values to the audio thread of an active plugin as one
    /// group, or none. It sets them at the first frame of the next block, or
    /// in a flush while no block comes. [`answer`](Self::answer) says when it
    /// did. This thread does not wait for it, and sends what does not fit
    /// into the queue later. The caller sends one group at a time.
    pub fn send_values(&mut self, values: &[(u32, f64)]) -> Result<(), Failure> {
        let (_, checked) = self.checked(values)?;
        self.groups += 1;
        let number = self.groups;
        let values = checked.into_iter().map(|(id, value)| Item::Value {
            id: id.get(),
            value,
        });
        let items = values.chain([Item::End { number }]).collect();
        self.group = Some(Group {
            number,
            items,
            sent: 0,
        });
        self.send_group();
        Ok(())
    }

    /// Puts the items of the group into the queue while they fit, and wakes
    /// the audio thread if there were any.
    fn send_group(&mut self) {
        let (Some(group), Some(sender)) = (&mut self.group, &mut self.values) else {
            return;
        };
        let before = group.sent;
        while let Some(&item) = group.items.get(group.sent)
            && sender.push(item).is_ok()
        {
            group.sent += 1;
        }
        if group.sent > before {
            self.waker.wake();
        }
    }

    /// Whether the audio thread has not answered a group of values yet.
    pub fn waits(&self) -> bool {
        self.group.is_some()
    }

    /// Sends more of the group of values, and gives the answer to it once the
    /// audio thread has given it.
    pub fn answer(&mut self) -> Option<Result<(), Failure>> {
        self.send_group();
        let number = self.group.as_ref()?.number;
        let (answered, answer) = self.values.as_ref()?.answer()?;
        if answered != number {
            return None;
        }
        self.group = None;
        Some(match answer {
            Answer::Used => Ok(()),
            Answer::Failed => Err(
                "the plugin failed to process the block with the values, so it may have used only some of them"
                    .to_owned(),
            ),
        })
    }

    pub fn parameters(&mut self) -> Vec<Parameter> {
        let Some(params) = self.extension::<PluginParams>() else {
            return Vec::new();
        };
        let handle = self.instance.plugin_handle();
        let count = params.count(&handle).min(MAX_ITEMS as u32);
        let parameters = (0..count).filter_map(|index| {
            let mut buffer = ParamInfoBuffer::new();
            let info = params.get_info(&handle, index, &mut buffer)?;
            Some(Parameter {
                id: info.id.get(),
                name: text(info.name),
                min: info.min_value,
                max: info.max_value,
                default: info.default_value,
                value: params.get_value(&handle, info.id)?,
                read_only: info.flags.contains(ParamInfoFlags::IS_READONLY),
            })
        });
        parameters.collect()
    }

    /// When the plugin's next timer is due.
    pub fn next_timer(&self) -> Option<Instant> {
        self.instance
            .access_handler(|main: &MainThread| main.timers.borrow().next_due())
    }

    /// The files that the plugin has registered.
    pub fn watching(&self) -> Watching {
        self.instance
            .access_handler(|main: &MainThread| main.files.borrow().watching().clone())
    }

    /// Calls each timer that is due at `now` once, in the order of their
    /// registration. A timer that a call before it removed is not called,
    /// and one that it added waits for its time.
    pub fn call_timers(&mut self, now: Instant) {
        let extension = self.extension::<PluginTimer>();
        let due = self
            .instance
            .access_handler(|main: &MainThread| main.timers.borrow().due(now));
        for id in due {
            let fire = |main: &MainThread| main.timers.borrow_mut().fire(id, now);
            if self.instance.access_handler(fire)
                && let Some(timer) = extension
            {
                timer.on_timer(&self.instance.plugin_handle(), TimerId(id));
            }
        }
    }

    /// Tells each file what `found` found for it, in the order of
    /// `found`, if the plugin still has the same registration of its
    /// number. One whose number is not open is forgotten first, and told of
    /// an error once.
    pub fn call_files(&mut self, found: &[(Watched, libc::c_short)]) {
        let extension = self.extension::<PluginPosixFd>();
        for &(watched, events) in found {
            let told = |main: &MainThread| {
                let mut files = main.files.borrow_mut();
                let flags = files.current(watched)?;
                if files::is_closed(events) {
                    files.forget(watched);
                }
                Some(files::told(events, flags))
            };
            if let Some(told) = self.instance.access_handler(told)
                && !told.is_empty()
                && let Some(files) = extension
            {
                files.on_fd(&self.instance.plugin_handle(), watched.fd, told);
            }
        }
    }

    /// Calls `on_main_thread` if the plugin asked for it.
    fn call_back(&mut self) {
        if take(&self.asked.callback) {
            self.instance.call_on_main_thread_callback();
        }
    }

    /// Does what the plugin has asked for, and gives `tell` the news for the
    /// app as it comes. A restart is told before the plugin is deactivated,
    /// so that the app waits for its blocks while it may be slow. A restart
    /// waits while the plugin renders offline: it would lose the notes that
    /// sound, and the latency cannot change without it. A change of the
    /// ports then is a failure, since the blocks fail from there on.
    pub fn serve(&mut self, tell: &mut impl FnMut(Reply)) -> Result<(), Failure> {
        self.call_back();
        match &self.active {
            Some(active) if active.activation.mode == Mode::Playback => {
                if self.needs_restart() {
                    tell(Reply::Restarting);
                    tell(Reply::Restarted(self.restart()?));
                }
            }
            Some(_) if self.ports_changed() => {
                return Err(
                    "the plugin changed its audio ports while it rendered offline".to_owned(),
                );
            }
            Some(_) => {}
            // An inactive plugin is activated anew anyway.
            None => {
                take(&self.asked.restart);
            }
        }
        if self.active.is_some() {
            // The audio thread flushes the parameters of an active plugin.
            self.waker.wake();
        } else if take(&self.asked.flush)
            && let Some(params) = self.extension::<PluginParams>()
            && let Some(mut handle) = self.instance.inactive_plugin_handle()
        {
            let mut output = OutputEvents::void();
            params.flush(&mut handle, &InputEvents::empty(), &mut output);
        }
        // A rescan may have changed a range or the list, which the outputs
        // after it are checked with. What the main thread was told comes
        // after the outputs that the audio thread had by now.
        if take(&self.asked.parameters_changed) {
            self.limits = self.limits();
            tell(Reply::ParametersChanged);
        }
        self.report(tell);
        if take(&self.asked.state_changed) {
            tell(Reply::Changed(Change::Other));
        }
        Ok(())
    }

    /// Deactivates the plugin and activates it again. The blocks that arrive
    /// meanwhile wait in the ring.
    fn restart(&mut self) -> Result<u32, Failure> {
        let Some((exchange, activation)) = self.deactivate()? else {
            return Ok(0);
        };
        let activated = self.activate_instance(activation)?;
        self.start_thread(activated, exchange, activation)?;
        Ok(self.latency())
    }

    fn deactivate(&mut self) -> Result<Option<(Exchange, Activation)>, Failure> {
        let Some(Active { thread, activation }) = self.active.take() else {
            return Ok(None);
        };
        let Some(Stopped {
            processor,
            mut exchange,
        }) = thread.stop(&self.waker)
        else {
            return Err("the audio thread panicked".to_owned());
        };
        self.instance.deactivate(processor);
        // Deactivating ends the notes, so none of them has to be stopped.
        exchange.keys = 0;
        Ok(Some((exchange, activation)))
    }
}

impl Drop for Plugin {
    /// CLAP requires that a plugin's window is destroyed and the plugin is
    /// deactivated before the plugin is destroyed.
    fn drop(&mut self) {
        self.close_window();
        let _ = self.deactivate();
    }
}

mod gui;
#[cfg(test)]
mod tests;
