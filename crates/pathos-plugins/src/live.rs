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

use pathos_assets::AssetFolder;
use pathos_folder::load_state;
use pathos_live::voice::Voice;
use pathos_plugin_ipc::app::{CHECK_EVERY, Host, HostProgram, Playback, Status};
pub use pathos_plugin_ipc::message::Change;
use pathos_plugin_ipc::wait::{Cancel, Deadline, Sleeper, Waker, pipe};

use crate::freeze::{self, FreezeError, Step};

/// How long each request may take while a run starts.
const STARTUP: Duration = Duration::from_secs(120);

/// How long a plugin that plays may take to get a group of values.
const VALUES: Duration = Duration::from_secs(10);

/// A group of values for the plugin, which are those of settings `number`.
type Order = (u64, Vec<(u32, f64)>);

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
        if self.orders.send((number, values)).is_ok() {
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
                watch(&mut host, orders, number, say);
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
/// answer to the next group.
fn watch(
    host: &mut Host,
    (sleeper, orders): &(Sleeper, mpsc::Receiver<Order>),
    mut number: u64,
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
        tell(host, number, &say);
        for (next, values) in orders.try_iter() {
            if let Err(error) = host.set_parameters(&values, Deadline::after(VALUES)) {
                return say(Said::Ended(error.to_string()));
            }
            tell(host, number, &say);
            number = next;
            say(Said::Done { number });
        }
    }
}

/// Says what the host reported by itself: a restart, and each change, made
/// while the plugin had the settings `number`.
fn tell(host: &mut Host, number: u64, say: &impl Fn(Said)) {
    let news = host.take_news();
    if let Some(latency) = news.restarted {
        say(Said::Restarted { latency });
    }
    for change in news.changes {
        say(Said::Changed { number, change });
    }
}

#[cfg(test)]
mod tests;
