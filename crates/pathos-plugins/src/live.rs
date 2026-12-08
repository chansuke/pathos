//! A live run of a track's plugin, on a thread of its own (ADR 41). The
//! thread owns the host: it prepares the plugin with the voice of the run,
//! hands the audio thread's end to the window, and then looks at the host
//! until it ends or the window drops the run. Meanwhile it sends the plugin
//! the values that the window gives the run. The window starts a run only
//! for a `Plan::Start` of its `pathos_live` session, which only a user's
//! click makes.

use std::io;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pathos_assets::{AssetFolder, PluginState};
use pathos_core::ContentHash;
use pathos_folder::load_state;
use pathos_live::settled::{Saves, Settled};
use pathos_live::voice::Voice;
use pathos_plugin_ipc::app::{CHECK_EVERY, Host, HostError, HostProgram, Playback, Status};
pub use pathos_plugin_ipc::message::{Change, Parameter};
use pathos_plugin_ipc::wait::{Cancel, Deadline, Sleeper, Waker, pipe};

use crate::freeze::{self, FreezeError, Step};

/// How long each request may take while a run starts.
const STARTUP: Duration = Duration::from_secs(120);

/// How long a plugin that plays may take to get a group of values.
const VALUES: Duration = Duration::from_secs(10);

/// How long a plugin that plays may take to save its state.
const SAVE: Duration = Duration::from_secs(10);

/// How long a plugin that plays may take to list its parameters.
const LIST: Duration = Duration::from_secs(10);

/// How long a plugin that plays may take to open or close its window.
const WINDOW: Duration = Duration::from_secs(10);

/// Why a capture stores nothing in a project that was never saved.
pub const NO_FOLDER: &str = "Save the project to keep these settings";

/// What the window asks of a run.
enum Order {
    /// A group of values for the plugin, which are those of settings
    /// `number`.
    Values(u64, Vec<(u32, f64)>),
    /// See [`LiveRun::capture`].
    Capture {
        ask: u64,
        compare: bool,
        folder: Option<AssetFolder>,
    },
    /// See [`LiveRun::parameters`].
    Parameters,
    /// See [`LiveRun::open_window`], with its title, and
    /// [`LiveRun::close_window`].
    Window(Option<String>),
}

/// What a run of a track's plugin starts with.
pub struct LiveStart {
    pub document: u64,
    pub track: u64,
    pub run: u64,
    /// The number of the settings of `voice`.
    pub number: u64,
    pub voice: Voice,
    /// The plugin's file, chosen when the user allowed the run.
    pub file: PathBuf,
    /// Where the state of the voice is stored.
    pub folder: Option<AssetFolder>,
    pub rate: NonZeroU32,
    /// The frames of each block.
    pub block: u32,
}

/// What a run says, with the document, the track and the run it is for.
pub struct LiveNews {
    pub document: u64,
    pub track: u64,
    pub run: u64,
    pub said: Said,
}

pub enum Said {
    /// The plugin plays the voice of its start. The window moves
    /// `playback` to the audio thread, and drops it on another thread.
    Ready { playback: Playback, latency: u32 },
    /// The plugin asked to restart, and its host does it.
    Restarting,
    /// The plugin was activated again, with this latency.
    Restarted { latency: u32 },
    /// The plugin has every group of values up to that of `number`.
    Done { number: u64 },
    /// The plugin changed something by itself while it had the settings
    /// `number`: those of the start, or of the last group that is done.
    Changed { number: u64, change: Change },
    /// The host ended or stopped answering after the plugin was ready, or
    /// the plugin did not get a group of values, for this reason. This is
    /// not said when the run was dropped.
    Ended(String),
    /// A step of the start failed, which would fail again.
    Failed(String),
    /// Whether two saves of the plugin's state, once it was ready, gave the
    /// same bytes. It is said right after [`Said::Ready`].
    Saves(Saves),
    /// Capture `ask` stored this state, or none if it was the one that the
    /// plugin had settled on, while the plugin had the settings `number`.
    /// Each change that the plugin made before is said before.
    Captured {
        ask: u64,
        number: u64,
        state: Option<ContentHash>,
    },
    /// Capture `ask` stored nothing, for this reason.
    NotCaptured { ask: u64, reason: String },
    /// The parameters of the plugin, with the values that it had after the
    /// groups of values sent before the request, or why it could not list
    /// them.
    Parameters(Result<Vec<Parameter>, String>),
    /// The plugin's window is shown, or why it could not open.
    Window(Result<(), String>),
    /// The plugin's window was closed: by the user, by the plugin, or as
    /// the window asked.
    WindowClosed,
}

/// The thread of a run. Dropping it cancels every wait for the host, which
/// then ends with its processes, and the thread ends too.
pub struct LiveRun {
    cancel: Cancel,
    orders: mpsc::Sender<Order>,
    /// Wakes the thread for an order.
    waker: Waker,
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl LiveRun {
    /// Sends `values`, which are those of settings `number`, to the plugin
    /// after the values sent before. The run says [`Said::Done`] once the
    /// plugin has them, and ends if it cannot get them. A run that has
    /// ended takes no more.
    pub fn set(&self, number: u64, values: Vec<(u32, f64)>) {
        self.send(Order::Values(number, values));
    }

    /// Saves the plugin's state after the values sent before, and stores
    /// it in `folder`, unless `compare` is set and it is the state that the
    /// plugin settled on. The run says [`Said::Captured`] or
    /// [`Said::NotCaptured`] with `ask`.
    pub fn capture(&self, ask: u64, compare: bool, folder: Option<AssetFolder>) {
        self.send(Order::Capture {
            ask,
            compare,
            folder,
        });
    }

    /// Lists the plugin's parameters after the values sent before. The run
    /// says [`Said::Parameters`].
    pub fn parameters(&self) {
        self.send(Order::Parameters);
    }

    /// Opens the plugin's own window with `title`, or shows it again. The
    /// run says [`Said::Window`], and [`Said::WindowClosed`] once it closes.
    /// A change in the window reaches the run as any change of the plugin.
    pub fn open_window(&self, title: String) {
        self.send(Order::Window(Some(title)));
    }

    /// Closes the plugin's window. The run says [`Said::WindowClosed`].
    pub fn close_window(&self) {
        self.send(Order::Window(None));
    }

    fn send(&self, order: Order) {
        if self.orders.send(order).is_ok() {
            self.waker.wake();
        }
    }
}

impl LiveStart {
    /// Starts the run on a thread named `live` and the track, which calls
    /// `say` and drops it at its end.
    pub fn spawn(
        self,
        program: HostProgram,
        say: impl Fn(LiveNews) + Send + 'static,
    ) -> io::Result<LiveRun> {
        let cancel = Cancel::new()?;
        let (sleeper, waker) = pipe()?;
        let (orders, taken) = mpsc::channel();
        let thread = thread::Builder::new().name(format!("live {}", self.track));
        let run = LiveRun {
            cancel: cancel.clone(),
            orders,
            waker,
        };
        let orders = (sleeper, taken);
        thread.spawn(move || self.run(&program, &cancel, &orders, say))?;
        Ok(run)
    }

    fn run(
        self,
        program: &HostProgram,
        cancel: &Cancel,
        orders: &(Sleeper, mpsc::Receiver<Order>),
        say: impl Fn(LiveNews),
    ) {
        let (document, track, run, number) = (self.document, self.track, self.run, self.number);
        let say = |said| {
            say(LiveNews {
                document,
                track,
                run,
                said,
            });
        };
        match self.prepare(program, cancel) {
            Ok((mut host, playback, latency)) => {
                say(Said::Ready { playback, latency });
                let (settled, saves) = Settled::new(save(&mut host), save(&mut host));
                say(Said::Saves(saves));
                watch(&mut host, orders, (number, settled), say);
            }
            Err(error) => say(Said::Failed(error.to_string())),
        }
    }

    /// A new host with the plugin of the voice, active for playback. It does
    /// not use [`Host::restart`], which would load the last state that the
    /// plugin saved and set no values.
    fn prepare(
        &self,
        program: &HostProgram,
        cancel: &Cancel,
    ) -> Result<(Host, Playback, u32), FreezeError> {
        let folder = self.folder.as_ref();
        let state = self.voice.state.map(|state| load_state(folder, state));
        let voice = freeze::Voice {
            file: self.file.clone(),
            identifier: self.voice.identifier,
            state: state.transpose()?,
            parameters: freeze::parameters(&self.voice.parameters)?,
        };
        let mut host = voice.prepare(program, cancel, STARTUP)?;
        let activated = host.playback(self.rate.get(), self.block, Deadline::after(STARTUP));
        let (playback, latency) = activated.map_err(voice.refused(Step::Activate))?;
        Ok((host, playback, latency))
    }
}

/// Looks at `host` until it ends, and says when the plugin restarts and why
/// the host ended, unless the run was dropped. It sends the plugin each group
/// of values that `orders` has, in order, and says when it has it. It says
/// each change that the plugin made by itself with the settings that it had
/// then, from those of `number` on: the host tells every change before the
/// answer to the next group. It captures the plugin's state when it is
/// asked to, and compares it with the one that the plugin `settled` on
/// (`tla/PluginEdits.tla`). A change that the plugin reports while it gets a
/// group of values counts as settled with it: no plugin says whether it is
/// an echo.
fn watch(
    host: &mut Host,
    (sleeper, orders): &(Sleeper, mpsc::Receiver<Order>),
    (mut number, mut settled): (u64, Settled),
    say: impl Fn(Said),
) {
    let mut restarting = false;
    loop {
        match host.wait_and_check(sleeper, CHECK_EVERY) {
            Ok((_, Status::Running)) => {}
            Ok((_, Status::Cancelled)) => return,
            Ok((_, status)) => return say(Said::Ended(status.to_string())),
            Err(error) => return say(Said::Ended(error.to_string())),
        }
        if host.is_restarting() && !restarting {
            say(Said::Restarting);
        }
        restarting = host.is_restarting();
        if tell(host, number, &say) {
            settled.changed();
        }
        for order in orders.try_iter() {
            match order {
                Order::Values(next, values) => {
                    if let Err(error) = host.set_parameters(&values, Deadline::after(VALUES)) {
                        return say(Said::Ended(error.to_string()));
                    }
                    settled.loaded(|| save(host));
                    tell(host, number, &say);
                    number = next;
                    say(Said::Done { number });
                }
                Order::Capture {
                    ask,
                    compare,
                    folder,
                } => {
                    let captured = capture(host, &mut settled, compare, folder.as_ref());
                    if tell(host, number, &say) {
                        settled.changed();
                    }
                    say(match captured {
                        Ok(state) => Said::Captured { ask, number, state },
                        Err(reason) => Said::NotCaptured { ask, reason },
                    });
                }
                Order::Parameters => {
                    let listed = host.parameters(Deadline::after(LIST));
                    say(Said::Parameters(listed.map_err(|error| error.to_string())));
                }
                // A host that ends meanwhile is found at the next look.
                Order::Window(Some(title)) => {
                    let opened = host.open_window(&title, Deadline::after(WINDOW));
                    say(Said::Window(opened.map_err(|error| error.to_string())));
                }
                Order::Window(None) => {
                    let _ = host.close_window(Deadline::after(WINDOW));
                    say(Said::WindowClosed);
                }
            }
        }
    }
}

/// Says what the host reported by itself: a restart, a closed window, and
/// each change, made while the plugin had the settings `number`. Returns
/// whether there was a change.
fn tell(host: &mut Host, number: u64, say: &impl Fn(Said)) -> bool {
    let news = host.take_news();
    if let Some(latency) = news.restarted {
        say(Said::Restarted { latency });
    }
    if news.window_closed {
        say(Said::WindowClosed);
    }
    let changed = !news.changes.is_empty();
    for change in news.changes {
        say(Said::Changed { number, change });
    }
    changed
}

fn save(host: &mut Host) -> Result<Vec<u8>, HostError> {
    host.save_state(Deadline::after(SAVE))
}

/// Saves the plugin's state and stores it in `folder`, unless the run may
/// `compare` and it is the one that the plugin `settled` on, which it is
/// now anyway. Gives the hash of the state that it stored, if any.
fn capture(
    host: &mut Host,
    settled: &mut Settled,
    compare: bool,
    folder: Option<&AssetFolder>,
) -> Result<Option<ContentHash>, String> {
    let folder = folder.ok_or(NO_FOLDER)?;
    let bytes = save(host).map_err(|error| error.to_string())?;
    let Some(bytes) = settled.capture(bytes, compare) else {
        return Ok(None);
    };
    let state = PluginState::new(bytes).map_err(|error| error.to_string())?;
    folder
        .store_state(&state)
        .map_err(|error| error.to_string())?;
    Ok(Some(ContentHash::from_bytes(state.id().to_bytes())))
}

#[cfg(test)]
mod tests;
