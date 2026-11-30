//! A CLAP instrument whose samples a test can compute, and which crashes,
//! hangs, runs late or fails when a parameter asks for it. It also prints to
//! the standard output, as some plugins do. It is never shipped.

use std::ffi::CStr;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts,
    PluginAudioPortsImpl,
};
use clack_extensions::latency::{HostLatency, PluginLatency, PluginLatencyImpl};
use clack_extensions::note_ports::{
    NoteDialect, NoteDialects, NotePortInfo, NotePortInfoWriter, PluginNotePorts,
    PluginNotePortsImpl,
};
use clack_extensions::params::{
    ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, PluginAudioProcessorParams,
    PluginMainThreadParams, PluginParams,
};
use clack_extensions::render::{PluginRender, PluginRenderImpl, RenderMode};
use clack_extensions::state::{PluginState, PluginStateImpl};
use clack_plugin::events::spaces::CoreEventSpace;
use clack_plugin::prelude::*;
use clack_plugin::stream::{InputStream, OutputStream};
use clack_plugin::utils::Cookie;

pub const ID: &str = "pathos.test-plugin";
pub const NAME: &str = "pathos test plugin";

/// How loud the notes are, from 0 to 1.
pub const GAIN: u32 = 1;
/// The latency in frames. A change takes effect after a restart, for which
/// the plugin asks.
pub const LATENCY: u32 = 2;
/// What goes wrong, which is one of the `FAULT_` values. It happens in the
/// block in which the parameter is set.
pub const FAULT: u32 = 3;
/// How often the host called `on_main_thread`. The plugin asks for it when
/// it starts. It cannot be set.
pub const CALLBACKS: u32 = 4;
/// 1 when the host said that it renders offline. It cannot be set.
pub const OFFLINE: u32 = 5;

pub const DEFAULT_GAIN: f64 = 0.5;
pub const MAX_LATENCY: u32 = 4096;

pub const FAULT_CRASH: f64 = 1.0;
pub const FAULT_HANG: f64 = 2.0;
/// The block is done only once the state is saved. Each save lets one late
/// block go on, also one that has not begun to wait.
pub const FAULT_LATE: f64 = 3.0;
/// The block holds a sample that is not a number.
pub const FAULT_NOT_FINITE: f64 = 4.0;
/// Processing the block fails.
pub const FAULT_FAILED: f64 = 5.0;
/// The block is done, and the main thread hangs after it. It first starts
/// another process, which must not outlive the host, and prints [`HANGS`] to
/// the standard error.
pub const FAULT_HANG_MAIN: f64 = 6.0;
pub const HANGS: &str = "the main thread hangs";

/// What a note adds to the left channel, `age` frames after it starts; the
/// right channel gets minus half of it. It is a ramp that starts again every
/// millisecond. A note stops on the frame of its note-off.
pub fn sample(age: u64, rate: u32, key: u8, velocity: f64, gain: f64) -> f32 {
    let period = u64::from(rate / 1000).max(1);
    let ramp = (age % period + 1) as f64 / period as f64;
    (ramp * gain * velocity * f64::from(key + 1) / 1024.0) as f32
}

/// Each parameter: its identifier, name, largest value and whether the host
/// cannot set it. The smallest value is always 0.
const PARAMETERS: [(u32, &str, f64, bool); 5] = [
    (GAIN, "Gain", 1.0, false),
    (LATENCY, "Latency", MAX_LATENCY as f64, false),
    (FAULT, "Fault", FAULT_HANG_MAIN, false),
    (CALLBACKS, "Callbacks", u32::MAX as f64, true),
    (OFFLINE, "Offline", 1.0, true),
];

pub struct TestPlugin;

pub struct Shared<'a> {
    host: HostSharedHandle<'a>,
    gain: AtomicU64,
    latency: AtomicU32,
    callbacks: AtomicU32,
    offline: AtomicU32,
    /// Whether the next `on_main_thread` hangs.
    hang_main: AtomicBool,
    /// The saves that have not let a late block go on.
    saves: Mutex<u64>,
    saved: Condvar,
}

impl Shared<'_> {
    fn gain(&self) -> f64 {
        f64::from_bits(self.gain.load(Ordering::Relaxed))
    }

    /// Sets a parameter, except the fault, and returns the fault if it is
    /// that one.
    fn set(&self, id: u32, value: f64) -> Option<f64> {
        match id {
            GAIN => self.gain.store(value.to_bits(), Ordering::Relaxed),
            LATENCY => {
                let latency = value as u32;
                if self.latency.swap(latency, Ordering::Relaxed) != latency {
                    self.host.request_restart();
                }
            }
            FAULT => return Some(value),
            _ => {}
        }
        None
    }

    fn wait_for_a_save(&self) {
        let saves = self.saves.lock().unwrap_or_else(PoisonError::into_inner);
        let mut saves = self
            .saved
            .wait_while(saves, |saves| *saves == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *saves -= 1;
    }
}

impl<'a> PluginShared<'a> for Shared<'a> {}

pub struct MainThread<'a> {
    host: HostMainThreadHandle<'a>,
    shared: &'a Shared<'a>,
    /// The latency since the last activation.
    active_latency: AtomicU32,
}

impl<'a> PluginMainThread<'a, Shared<'a>> for MainThread<'a> {
    fn on_main_thread(&self) {
        self.shared.callbacks.fetch_add(1, Ordering::Relaxed);
        if self.shared.hang_main.load(Ordering::Acquire) {
            let _child = std::process::Command::new("sleep").arg("600").spawn();
            eprintln!("{HANGS}");
            loop {
                std::thread::park();
            }
        }
    }
}

impl Plugin for TestPlugin {
    type AudioProcessor<'a> = Processor<'a>;
    type Shared<'a> = Shared<'a>;
    type MainThread<'a> = MainThread<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&Shared<'_>>) {
        builder
            .register::<PluginAudioPorts>()
            .register::<PluginLatency>()
            .register::<PluginNotePorts>()
            .register::<PluginParams>()
            .register::<PluginRender>()
            .register::<PluginState>();
    }
}

impl DefaultPluginFactory for TestPlugin {
    fn get_descriptor() -> PluginDescriptor {
        PluginDescriptor::new(ID, NAME)
    }

    fn new_shared(host: HostSharedHandle<'_>) -> Result<Shared<'_>, PluginError> {
        println!("a plugin prints \u{0} to the standard output");
        host.request_callback();
        Ok(Shared {
            host,
            gain: AtomicU64::new(DEFAULT_GAIN.to_bits()),
            latency: AtomicU32::new(0),
            callbacks: AtomicU32::new(0),
            offline: AtomicU32::new(0),
            hang_main: AtomicBool::new(false),
            saves: Mutex::new(0),
            saved: Condvar::new(),
        })
    }

    fn new_main_thread<'a>(
        host: HostMainThreadHandle<'a>,
        shared: &'a Shared<'a>,
    ) -> Result<MainThread<'a>, PluginError> {
        Ok(MainThread {
            host,
            shared,
            active_latency: AtomicU32::new(0),
        })
    }
}

#[derive(Clone, Copy)]
struct Voice {
    key: u8,
    note: Option<u32>,
    velocity: f64,
    age: u64,
}

pub struct Processor<'a> {
    shared: &'a Shared<'a>,
    rate: u32,
    voices: Vec<Voice>,
    /// The frames that are delayed by the latency, as a ring.
    delayed: Vec<[f32; 2]>,
    position: usize,
}

impl Processor<'_> {
    /// Handles an event, and returns the fault that it asks for.
    fn handle(&mut self, event: &UnknownEvent) -> Option<f64> {
        match event.as_core_event()? {
            CoreEventSpace::NoteOn(on) => {
                if self.voices.len() < self.voices.capacity() {
                    self.voices.push(Voice {
                        key: u8::try_from(*on.key().as_specific()?).ok()?,
                        note: on.note_id().into_specific(),
                        velocity: on.velocity(),
                        age: 0,
                    });
                }
                None
            }
            CoreEventSpace::NoteOff(off) => {
                let (key, note) = (off.key(), off.note_id());
                self.voices.retain(|voice| {
                    let same_note = voice.note.is_none_or(|id| note.matches(id));
                    !(key.matches(u16::from(voice.key)) && same_note)
                });
                None
            }
            CoreEventSpace::ParamValue(change) => {
                self.shared.set(change.param_id()?.get(), change.value())
            }
            _ => None,
        }
    }

    fn next_frame(&mut self) -> [f32; 2] {
        let gain = self.shared.gain();
        let mut left = 0.0;
        for voice in &mut self.voices {
            left += sample(voice.age, self.rate, voice.key, voice.velocity, gain);
            voice.age += 1;
        }
        let frame = [left, left * -0.5];
        let length = self.delayed.len();
        let Some(delayed) = self.delayed.get_mut(self.position) else {
            return frame;
        };
        self.position = (self.position + 1) % length;
        std::mem::replace(delayed, frame)
    }
}

impl<'a> PluginAudioProcessor<'a, Shared<'a>, MainThread<'a>> for Processor<'a> {
    fn activate(
        _host: HostAudioProcessorHandle<'a>,
        main_thread: &MainThread<'a>,
        shared: &'a Shared<'a>,
        config: PluginAudioConfiguration,
    ) -> Result<Self, PluginError> {
        let latency = shared.latency.load(Ordering::Relaxed);
        if main_thread.active_latency.swap(latency, Ordering::Relaxed) != latency
            && let Some(extension) = main_thread.host.shared().get_extension::<HostLatency>()
        {
            extension.changed(&main_thread.host);
        }
        Ok(Self {
            shared,
            rate: config.sample_rate as u32,
            voices: Vec::with_capacity(256),
            delayed: vec![[0.0; 2]; latency as usize],
            position: 0,
        })
    }

    fn process(
        &mut self,
        _process: Process,
        mut audio: Audio,
        events: Events,
    ) -> Result<ProcessStatus, PluginError> {
        println!("a plugin prints while it processes");
        let frames = audio.frames_count() as usize;
        let mut port = audio
            .output_port(0)
            .ok_or(PluginError::Message("no output"))?;
        let mut channels = port
            .channels()?
            .into_f32()
            .ok_or(PluginError::Message("no 32-bit output"))?;
        let mut fault = None;
        for batch in events.input.batch() {
            for event in batch.events() {
                fault = self.handle(event).or(fault);
            }
            let end = batch.next_batch_first_sample().unwrap_or(frames);
            for index in batch.first_sample()..end.min(frames) {
                let frame = self.next_frame();
                for (channel, sample) in channels.iter_mut().zip(frame) {
                    channel[index] = sample;
                }
            }
        }
        match fault {
            Some(FAULT_CRASH) => std::process::abort(),
            Some(FAULT_HANG) => loop {
                std::thread::park();
            },
            Some(FAULT_LATE) => self.shared.wait_for_a_save(),
            Some(FAULT_HANG_MAIN) => {
                self.shared.hang_main.store(true, Ordering::Release);
                self.shared.host.request_callback();
            }
            Some(FAULT_NOT_FINITE) => {
                for channel in channels.iter_mut() {
                    channel[frames - 1] = f32::NAN;
                }
            }
            Some(FAULT_FAILED) => return Err(PluginError::Message("asked to fail")),
            _ => {}
        }
        Ok(ProcessStatus::Continue)
    }

    fn reset(&mut self) {
        self.voices.clear();
        self.delayed.fill([0.0; 2]);
        self.position = 0;
    }
}

impl PluginAudioPortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        u32::from(!is_input)
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        if index == 0 && !is_input {
            writer.set(&AudioPortInfo {
                id: ClapId::new(0),
                name: b"Main",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            });
        }
    }
}

impl PluginNotePortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        u32::from(is_input)
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut NotePortInfoWriter) {
        if index == 0 && is_input {
            writer.set(&NotePortInfo {
                id: ClapId::new(0),
                name: b"Notes",
                supported_dialects: NoteDialects::CLAP,
                preferred_dialect: Some(NoteDialect::Clap),
            });
        }
    }
}

impl PluginLatencyImpl for MainThread<'_> {
    fn get(&self) -> u32 {
        self.active_latency.load(Ordering::Relaxed)
    }
}

impl PluginRenderImpl for MainThread<'_> {
    fn has_hard_realtime_requirement(&self) -> bool {
        false
    }

    fn set(&self, mode: RenderMode) -> Result<(), PluginError> {
        let offline = u32::from(mode == RenderMode::Offline);
        self.shared.offline.store(offline, Ordering::Relaxed);
        Ok(())
    }
}

impl PluginStateImpl for MainThread<'_> {
    fn save(&self, output: &mut OutputStream) -> Result<(), PluginError> {
        output.write_all(&self.shared.gain().to_le_bytes())?;
        let latency = self.shared.latency.load(Ordering::Relaxed);
        output.write_all(&latency.to_le_bytes())?;
        let mut saves = self
            .shared
            .saves
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *saves += 1;
        self.shared.saved.notify_all();
        Ok(())
    }

    fn load(&self, input: &mut InputStream) -> Result<(), PluginError> {
        let mut gain = [0; 8];
        let mut latency = [0; 4];
        input.read_exact(&mut gain)?;
        input.read_exact(&mut latency)?;
        self.shared.set(GAIN, f64::from_le_bytes(gain));
        let latency = u32::from_le_bytes(latency).min(MAX_LATENCY);
        self.shared.set(LATENCY, f64::from(latency));
        Ok(())
    }
}

impl PluginMainThreadParams for MainThread<'_> {
    fn count(&self) -> u32 {
        PARAMETERS.len() as u32
    }

    fn get_info(&self, index: u32, info: &mut ParamInfoWriter) {
        if let Some(&(id, name, max_value, read_only)) = PARAMETERS.get(index as usize) {
            info.set(&ParamInfo {
                id: ClapId::new(id),
                flags: if read_only {
                    ParamInfoFlags::IS_READONLY
                } else {
                    ParamInfoFlags::IS_AUTOMATABLE
                },
                cookie: Cookie::empty(),
                name: name.as_bytes(),
                module: b"",
                min_value: 0.0,
                max_value,
                default_value: if id == GAIN { DEFAULT_GAIN } else { 0.0 },
            });
        }
    }

    fn get_value(&self, id: ClapId) -> Option<f64> {
        let shared = self.shared;
        let count = |value: &AtomicU32| f64::from(value.load(Ordering::Relaxed));
        match id.get() {
            GAIN => Some(shared.gain()),
            LATENCY => Some(count(&shared.latency)),
            FAULT => Some(0.0),
            CALLBACKS => Some(count(&shared.callbacks)),
            OFFLINE => Some(count(&shared.offline)),
            _ => None,
        }
    }

    fn value_to_text(
        &self,
        _id: ClapId,
        value: f64,
        writer: &mut ParamDisplayWriter,
    ) -> std::fmt::Result {
        write!(writer, "{value}")
    }

    fn text_to_value(&self, _id: ClapId, text: &CStr) -> Option<f64> {
        text.to_str().ok()?.parse().ok()
    }

    fn flush(&self, input: &InputEvents, _output: &mut OutputEvents) {
        for event in input {
            if let Some(CoreEventSpace::ParamValue(change)) = event.as_core_event()
                && let Some(id) = change.param_id()
            {
                self.shared.set(id.get(), change.value());
            }
        }
    }
}

impl PluginAudioProcessorParams for Processor<'_> {
    fn flush(&mut self, input: &InputEvents, _output: &mut OutputEvents) {
        for event in input {
            self.handle(event);
        }
    }
}

clack_export_entry!(SinglePluginEntry<TestPlugin>);
