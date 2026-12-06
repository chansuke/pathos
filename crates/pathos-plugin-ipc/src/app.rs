//! The app's side: it starts a host for one plugin, watches it, stops it and
//! starts it again, and exchanges blocks with it.
//!
//! For playback, [`Host::playback`] gives a [`Playback`] for the audio thread,
//! and a thread that may wait calls [`Host::check`] regularly. For freezing,
//! start a host of its own, load the plugin and the state, set the parameters
//! that changed since the state, and take an [`Offline`] from
//! [`Host::offline`].

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustix::event::PollFlags;

use crate::block::{Event, Frame, Transport};
use crate::channel::{Channel, ChannelError};
use crate::memory::SharedRing;
use crate::message::{Activation, BadMessage, Change, Mode, Parameter, PluginInfo, Reply, Request};
use crate::process::{Inherited, Process};
use crate::ring::{Before, Link, MAX_FRAMES, NotSent, Played, Player, Sender, Taken};
use crate::wait::{Cancel, Deadline, Sleeper, Stopwatch, Waker, pipe, wait};

/// The name of the host's program.
pub const PROGRAM: &str = "pathos-plugin-host";

/// How long a block of playback may wait in the ring before the host counts
/// as hung.
pub const HANG: Duration = Duration::from_secs(2);

/// How long a restart that the host has announced may take. Blocks wait in
/// the ring meanwhile, so [`HANG`] does not apply to it.
pub const RESTART: Duration = Duration::from_secs(120);

/// How often a thread looks at a host while it waits for orders, and how
/// often a request of playback looks at the blocks while it waits.
pub const CHECK_EVERY: Duration = Duration::from_millis(100);

/// The most messages that one [`Host::check`] reads.
const NEWS_AT_ONCE: usize = 64;

/// The host's program, and what to add to its environment.
#[derive(Clone, Debug)]
pub struct HostProgram {
    path: PathBuf,
    environment: Vec<(OsString, OsString)>,
}

impl HostProgram {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            environment: Vec::new(),
        }
    }

    /// The host's program in the folder of the app's program, where the
    /// package installs it and cargo builds it. `app` is what
    /// `std::env::current_exe` returns; links are followed first.
    pub fn beside(app: &Path) -> io::Result<Self> {
        Ok(Self::new(app.canonicalize()?.with_file_name(PROGRAM)))
    }

    #[must_use]
    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.environment.push((name.into(), value.into()));
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// How a host is. Every status but [`Running`](Self::Running) is final until
/// [`Host::restart`], and nothing of the host is left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    /// The app stopped it.
    Stopped,
    /// The app cancelled a wait for it, so it was killed.
    Cancelled,
    /// It exited or crashed by itself.
    Exited(ExitStatus),
    /// It did not answer in time, so it was killed.
    Hung,
    /// It broke the protocol, for this reason, so it was killed.
    Broken(String),
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => write!(f, "the plugin host runs"),
            Self::Stopped => write!(f, "the plugin host was stopped"),
            Self::Cancelled => write!(f, "the work of the plugin host was cancelled"),
            Self::Exited(status) => write!(f, "the plugin host ended: {status}"),
            Self::Hung => write!(f, "the plugin host did not answer in time"),
            Self::Broken(reason) => write!(f, "the plugin host broke the protocol: {reason}"),
        }
    }
}

#[derive(Debug)]
pub enum HostError {
    /// The host could not be started.
    Start(io::Error),
    /// The host or the plugin refused the request. The host goes on.
    Refused(String),
    /// The request is over a limit, so it was not sent. The host goes on.
    TooLong(BadMessage),
    /// The request does not fit what the host does now. The host goes on.
    WrongState(&'static str),
    /// The host does not run.
    Ended(Status),
    /// The system refused something that the app needs.
    Io(io::Error),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(error) => write!(f, "cannot start the plugin host: {error}"),
            Self::Refused(reason) => f.write_str(reason),
            Self::TooLong(error) => error.fmt(f),
            Self::WrongState(reason) => f.write_str(reason),
            Self::Ended(status) => status.fmt(f),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for HostError {}

/// What a host reported by itself since the last [`Host::take_news`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct News {
    /// The plugin was activated again, with this latency in frames.
    pub restarted: Option<u32>,
    pub parameters_changed: bool,
    /// What the plugin changed by itself, in the order that the host sent
    /// it. All of it came before the answer that the host sent next.
    pub changes: Vec<Change>,
    /// The plugin's window was closed.
    pub window_closed: bool,
}

/// What ended a [`Host::wait_and_check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The thread was woken, so it has orders to look for.
    Order,
    /// The host sent something or closed its channel, or the wait was
    /// cancelled.
    Host,
    /// The limit passed.
    Limit,
}

/// Finds out whether the host has stopped doing blocks.
#[derive(Debug, Default)]
struct Watch {
    done: u64,
    waited: Duration,
    /// How long the restart that the host announced has taken.
    restarting: Option<Duration>,
}

impl Watch {
    /// Whether the host hangs: for [`HANG`], a block has waited and none was
    /// done, or a restart has taken [`RESTART`]. `sent` and `done` are the
    /// last blocks, and `elapsed` is the time since the last call.
    fn hangs(&mut self, sent: u64, done: u64, elapsed: Duration) -> bool {
        if let Some(restarting) = &mut self.restarting {
            *restarting = restarting.saturating_add(elapsed);
            return *restarting >= RESTART;
        }
        if sent == done || done != self.done {
            self.done = done;
            self.waited = Duration::ZERO;
        } else {
            self.waited = self.waited.saturating_add(elapsed);
        }
        self.waited >= HANG
    }

    /// Holds the check of blocks for a restart. Returns `false` if one goes
    /// on already.
    fn restarting(&mut self) -> bool {
        self.restarting.replace(Duration::ZERO).is_none()
    }

    /// Checks blocks again, each with the whole limit. Returns `false` if no
    /// restart went on.
    fn restarted(&mut self) -> bool {
        self.waited = Duration::ZERO;
        self.restarting.take().is_some()
    }
}

/// What belongs to one run of the host's process.
struct Run {
    process: Process,
    control: Channel,
    ring: SharedRing,
    waker: Waker,
    /// Taken by the activation.
    done: Option<Sleeper>,
    /// Tells the audio thread that this run has ended.
    ended: Arc<AtomicBool>,
    mode: Option<Mode>,
    watch: Watch,
}

impl Run {
    fn start(program: &HostProgram, cancel: Option<Cancel>) -> io::Result<Self> {
        let (control, host_control) = UnixStream::pair()?;
        let (ring, memory) = SharedRing::create()?;
        let (sleeper, waker) = pipe()?;
        let (done, host_done) = pipe()?;
        let mut command = Command::new(&program.path);
        command.envs(
            program
                .environment
                .iter()
                .map(|(name, value)| (name, value)),
        );
        let files = Inherited {
            control: host_control.as_fd(),
            memory: memory.as_fd(),
            sleeper: sleeper.as_fd(),
            waker: waker.as_fd(),
            done: host_done.as_fd(),
        };
        let process = Process::start(&mut command, &files)?;
        // `sleeper` closes here. A wake-up after the host has exited is then
        // an error that `Waker::wake` ignores.
        Ok(Self {
            process,
            control: Channel::cancellable(control, cancel)?,
            ring,
            waker,
            done: Some(done),
            ended: Arc::new(AtomicBool::new(false)),
            mode: None,
            watch: Watch::default(),
        })
    }
}

impl Run {
    /// Asks the host to exit and waits until it does. Returns whether it was
    /// asked.
    fn ask_to_shut_down(&mut self, deadline: Deadline) -> bool {
        let asked = self.control.send(&Request::Shutdown, deadline).is_ok();
        // The host closes the channel when it exits. Any other error means
        // that it will not.
        if asked {
            while let (Ok(_), false) = (
                self.control.receive::<Reply>(deadline),
                deadline.has_passed(),
            ) {}
        }
        asked
    }
}

/// A host process for one plugin. No method is for an audio thread. Dropping
/// it ends the process and reaps it.
pub struct Host {
    program: HostProgram,
    cancel: Option<Cancel>,
    run: Option<Run>,
    status: Status,
    news: News,
    /// What [`restart`](Self::restart) loads again.
    loaded: Option<(PathBuf, String)>,
    state: Option<Vec<u8>>,
    /// The time since the host was last looked at.
    clock: Stopwatch,
}

impl Host {
    /// Starts a host and waits until it is ready.
    pub fn start(program: HostProgram, deadline: Deadline) -> Result<Self, HostError> {
        Self::start_with(program, None, deadline)
    }

    /// The same, but `cancel` ends every wait for this host, and for those
    /// that [`restart`](Self::restart) starts. The call that finds it ends
    /// the host with [`Status::Cancelled`]. Nothing is started if it was
    /// cancelled before.
    pub fn start_cancellable(
        program: HostProgram,
        cancel: Cancel,
        deadline: Deadline,
    ) -> Result<Self, HostError> {
        Self::start_with(program, Some(cancel), deadline)
    }

    fn start_with(
        program: HostProgram,
        cancel: Option<Cancel>,
        deadline: Deadline,
    ) -> Result<Self, HostError> {
        let mut host = Self {
            program,
            cancel,
            run: None,
            status: Status::Stopped,
            news: News::default(),
            loaded: None,
            state: None,
            clock: Stopwatch::start(),
        };
        host.start_run(deadline)?;
        Ok(host)
    }

    fn start_run(&mut self, deadline: Deadline) -> Result<(), HostError> {
        if let Some(cancel) = &self.cancel
            && cancel.is_cancelled().map_err(HostError::Io)?
        {
            return Err(self.end(Status::Cancelled));
        }
        let run = Run::start(&self.program, self.cancel.clone());
        self.run = Some(run.map_err(HostError::Start)?);
        self.status = Status::Running;
        self.news = News::default();
        match self.reply(deadline)? {
            Reply::Ready => Ok(()),
            other => Err(self.unexpected(&other)),
        }
    }

    /// Ends this run, if there is one, and starts a new one with new memory,
    /// the same plugin and the state that was last loaded or saved. Activate
    /// the plugin again afterwards: the earlier [`Playback`] or [`Offline`]
    /// stays silent or failed.
    pub fn restart(&mut self, deadline: Deadline) -> Result<(), HostError> {
        self.stop();
        self.start_run(deadline)?;
        if let Some((file, id)) = self.loaded.clone() {
            self.load(&file, &id, deadline)?;
        }
        if let Some(state) = self.state.clone() {
            self.load_state(state, deadline)?;
        }
        Ok(())
    }

    /// The status at the last call of any method.
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// Whether the host has said that it restarts the plugin, and not yet
    /// that it has. The check of blocks waits meanwhile, up to [`RESTART`].
    pub fn is_restarting(&self) -> bool {
        let restarting = |run: &Run| run.watch.restarting.is_some();
        self.run.as_ref().is_some_and(restarting)
    }

    /// The number of the host's process, while it runs.
    pub fn process_id(&self) -> Option<u32> {
        self.run.as_ref().map(|run| run.process.id())
    }

    /// What the host reported by itself, in an answer's wait or in
    /// [`check`](Self::check).
    pub fn take_news(&mut self) -> News {
        std::mem::take(&mut self.news)
    }

    /// Looks whether the host still runs, reads what it reports by itself,
    /// and ends it if it has not done a block of playback for [`HANG`].
    /// `elapsed` is the time since the last call. It does not wait for the
    /// host.
    pub fn check(&mut self, elapsed: Duration) -> &Status {
        for _ in 0..NEWS_AT_ONCE {
            let Some(run) = &mut self.run else {
                return &self.status;
            };
            match run.control.receive(Deadline::after(Duration::ZERO)) {
                Ok(reply) => {
                    if let Some(answer) = self.keep_news(reply) {
                        self.unexpected(&answer);
                    }
                }
                Err(ChannelError::TimedOut) => break,
                Err(error) => {
                    self.channel_failed(error);
                }
            }
        }
        self.watch(elapsed);
        &self.status
    }

    /// Ends the host if its process has exited, or if it has not done a
    /// block of playback for [`HANG`].
    fn watch(&mut self, elapsed: Duration) {
        let Some(run) = &mut self.run else {
            return;
        };
        let (sent, done) = run.ring.progress();
        if run.process.has_exited().unwrap_or(false) {
            self.end_exited();
        } else if run.mode == Some(Mode::Playback) && run.watch.hangs(sent, done, elapsed) {
            self.end(Status::Hung);
        }
    }

    /// Waits until `wake` is woken, the host sends something or closes its
    /// channel, the wait is cancelled, or `limit` passes. Then it takes the
    /// wake-ups of `wake` and [`check`](Self::check)s the host with the time
    /// since it was last looked at, which counts at most
    /// [`MOST_PER_LOOK`](crate::wait::MOST_PER_LOOK). A host that exits and
    /// leaves its channel open is found at the limit.
    pub fn wait_and_check(
        &mut self,
        wake: &Sleeper,
        limit: Duration,
    ) -> io::Result<(Wake, &Status)> {
        // A host that has ended has nothing to wait for.
        let (control, cancel) = match &self.run {
            Some(run) => {
                let control = run.control.as_fd();
                (control, self.cancel.as_ref().map_or(control, AsFd::as_fd))
            }
            None => (wake.as_fd(), wake.as_fd()),
        };
        let files = [wake.as_fd(), control, cancel].map(|file| (file, PollFlags::IN));
        let woke = match wait(files, Deadline::after(limit))? {
            Some(0) => {
                wake.sleep()?;
                Wake::Order
            }
            Some(_) => Wake::Host,
            None => Wake::Limit,
        };
        let elapsed = self.clock.lap();
        Ok((woke, self.check(elapsed)))
    }

    /// Lists the plugins in one file.
    pub fn list(&mut self, file: &Path, deadline: Deadline) -> Result<Vec<PluginInfo>, HostError> {
        let request = Request::List {
            file: file.to_owned(),
        };
        match self.request(&request, deadline)? {
            Reply::Plugins(plugins) => Ok(plugins),
            other => Err(self.unexpected(&other)),
        }
    }

    /// Loads a plugin. A host loads one.
    pub fn load(&mut self, file: &Path, id: &str, deadline: Deadline) -> Result<(), HostError> {
        let request = Request::Load {
            file: file.to_owned(),
            id: id.to_owned(),
        };
        self.request_done(&request, deadline)?;
        self.loaded = Some((file.to_owned(), id.to_owned()));
        Ok(())
    }

    pub fn load_state(&mut self, state: Vec<u8>, deadline: Deadline) -> Result<(), HostError> {
        let request = Request::LoadState(state);
        self.request_done(&request, deadline)?;
        if let Request::LoadState(state) = request {
            self.state = Some(state);
        }
        Ok(())
    }

    pub fn save_state(&mut self, deadline: Deadline) -> Result<Vec<u8>, HostError> {
        match self.request(&Request::SaveState, deadline)? {
            Reply::State(state) => {
                self.state = Some(state.clone());
                Ok(state)
            }
            other => Err(self.unexpected(&other)),
        }
    }

    /// Sets the parameters with these identifiers all at once. Before the
    /// activation, a latency that changes with them applies from the first
    /// frame; load a state before. After it, the plugin gets them at the
    /// first frame of the next block, or in a flush while it has no blocks,
    /// and this returns once it has them. If one of them cannot be set, or
    /// the plugin cannot save its state, it gets none. A restart of the host
    /// does not set them again.
    pub fn set_parameters(
        &mut self,
        parameters: &[(u32, f64)],
        deadline: Deadline,
    ) -> Result<(), HostError> {
        self.request_done(&Request::SetParameters(parameters.to_vec()), deadline)
    }

    pub fn parameters(&mut self, deadline: Deadline) -> Result<Vec<Parameter>, HostError> {
        match self.request(&Request::Parameters, deadline)? {
            Reply::Parameters(parameters) => Ok(parameters),
            other => Err(self.unexpected(&other)),
        }
    }

    /// Opens the plugin's own window with `title`, or shows it again, and
    /// returns once it is shown. The host says
    /// [`News::window_closed`] when it closes by itself.
    pub fn open_window(&mut self, title: &str, deadline: Deadline) -> Result<(), HostError> {
        self.request_done(&Request::OpenWindow(title.to_owned()), deadline)
    }

    /// Closes the plugin's window, if one is open.
    pub fn close_window(&mut self, deadline: Deadline) -> Result<(), HostError> {
        self.request_done(&Request::CloseWindow, deadline)
    }

    /// The latency in frames, of a plugin that is active.
    pub fn latency(&mut self, deadline: Deadline) -> Result<u32, HostError> {
        self.request_latency(&Request::Latency, deadline)
    }

    /// Activates the plugin for playback, once in each run, with blocks of at
    /// most `max_frames` frames. Returns its latency in frames too.
    pub fn playback(
        &mut self,
        rate: u32,
        max_frames: u32,
        deadline: Deadline,
    ) -> Result<(Playback, u32), HostError> {
        let (ends, latency) = self.activate(rate, max_frames, Mode::Playback, deadline)?;
        Ok((Playback::new(ends), latency))
    }

    /// Activates the plugin for freezing, once in each run, with blocks of at
    /// most `max_frames` frames. Returns its latency too, which is the number
    /// of frames to drop from the start of what it gives.
    pub fn offline(
        &mut self,
        rate: u32,
        max_frames: u32,
        deadline: Deadline,
    ) -> Result<(Offline, u32), HostError> {
        let (ends, latency) = self.activate(rate, max_frames, Mode::Offline, deadline)?;
        Ok((Offline::new(ends), latency))
    }

    fn activate(
        &mut self,
        rate: u32,
        max_frames: u32,
        mode: Mode,
        deadline: Deadline,
    ) -> Result<(Ends, u32), HostError> {
        let Some(run) = &self.run else {
            return Err(HostError::Ended(self.status.clone()));
        };
        if run.done.is_none() {
            return Err(HostError::WrongState(
                "the plugin was activated in this run: restart the host first",
            ));
        }
        let frames = max_frames as usize;
        if rate == 0 || !(1..=MAX_FRAMES).contains(&frames) {
            return Err(HostError::WrongState("the rate or block size is not valid"));
        }
        // Whatever can fail in the app comes before the plugin is activated.
        let waker = run.waker.as_fd().try_clone_to_owned();
        let waker = waker.map_err(HostError::Io)?.into();
        let request = Request::Activate(Activation {
            rate,
            max_frames,
            mode,
        });
        let latency = self.request_latency(&request, deadline)?;
        match &mut self.run {
            Some(run) => match run.done.take() {
                Some(done) => {
                    run.mode = Some(mode);
                    let ends = Ends {
                        ring: run.ring.clone(),
                        waker,
                        done,
                        ended: run.ended.clone(),
                        max_frames: frames,
                    };
                    Ok((ends, latency))
                }
                None => Err(HostError::WrongState("the plugin is active")),
            },
            None => Err(HostError::Ended(self.status.clone())),
        }
    }

    /// Lets the plugin end in order, up to the deadline, and ends the host.
    pub fn shut_down(&mut self, deadline: Deadline) {
        if let Some(run) = &mut self.run {
            run.ask_to_shut_down(deadline);
        }
        self.stop();
    }

    /// Ends the host at once.
    pub fn stop(&mut self) {
        if self.run.is_some() {
            self.end(Status::Stopped);
        }
    }

    fn request_done(&mut self, request: &Request, deadline: Deadline) -> Result<(), HostError> {
        match self.request(request, deadline)? {
            Reply::Done => Ok(()),
            other => Err(self.unexpected(&other)),
        }
    }

    fn request_latency(&mut self, request: &Request, deadline: Deadline) -> Result<u32, HostError> {
        match self.request(request, deadline)? {
            Reply::Latency(frames) => Ok(frames),
            other => Err(self.unexpected(&other)),
        }
    }

    fn request(&mut self, request: &Request, deadline: Deadline) -> Result<Reply, HostError> {
        let Some(run) = &mut self.run else {
            return Err(HostError::Ended(self.status.clone()));
        };
        match run.control.send(request, deadline) {
            Ok(()) => self.reply(deadline),
            Err(error) => Err(self.channel_failed(error)),
        }
    }

    /// The next message that is not news. In playback, it looks at the
    /// blocks every [`CHECK_EVERY`] while it waits, so that a long request
    /// cannot hide a hang of the audio.
    fn reply(&mut self, deadline: Deadline) -> Result<Reply, HostError> {
        loop {
            let Some(run) = &mut self.run else {
                return Err(HostError::Ended(self.status.clone()));
            };
            let look = match run.mode {
                Some(Mode::Playback) => deadline.earlier(Deadline::after(CHECK_EVERY)),
                _ => deadline,
            };
            match run.control.receive(look) {
                Ok(reply) => match self.keep_news(reply) {
                    Some(Reply::Failed(reason)) => return Err(HostError::Refused(reason)),
                    Some(reply) => return Ok(reply),
                    None if deadline.has_passed() => return Err(self.end(Status::Hung)),
                    None => {}
                },
                Err(ChannelError::TimedOut) => {
                    if deadline.has_passed() {
                        return Err(self.end(Status::Hung));
                    }
                    let elapsed = self.clock.lap();
                    self.watch(elapsed);
                }
                Err(error) => return Err(self.channel_failed(error)),
            }
        }
    }

    /// Keeps news, and returns any other message.
    /// A restart that is announced twice, or that ends without one, is
    /// returned too, so the host is ended for it.
    fn keep_news(&mut self, reply: Reply) -> Option<Reply> {
        let watch = self.run.as_mut().map(|run| &mut run.watch);
        let kept = match reply {
            Reply::Restarting => watch.is_some_and(Watch::restarting),
            Reply::Restarted(latency) => {
                self.news.restarted = Some(latency);
                watch.is_some_and(Watch::restarted)
            }
            Reply::ParametersChanged => {
                self.news.parameters_changed = true;
                true
            }
            Reply::Changed(change) => {
                self.news.changes.push(change);
                true
            }
            Reply::WindowClosed => {
                self.news.window_closed = true;
                true
            }
            _ => false,
        };
        (!kept).then_some(reply)
    }

    fn unexpected(&mut self, reply: &Reply) -> HostError {
        let kind = match reply {
            Reply::Ready => "ready",
            Reply::Done => "done",
            Reply::Plugins(_) => "plugins",
            Reply::State(_) => "a state",
            Reply::Parameters(_) => "parameters",
            Reply::Latency(_) => "a latency",
            Reply::Failed(_) => "a failure",
            Reply::Restarting
            | Reply::Restarted(_)
            | Reply::ParametersChanged
            | Reply::Changed(_)
            | Reply::WindowClosed => "news",
        };
        self.end(Status::Broken(format!("it answered with {kind}")))
    }

    fn channel_failed(&mut self, error: ChannelError) -> HostError {
        match error {
            ChannelError::NotSent(error) => HostError::TooLong(error),
            ChannelError::Closed => self.end_exited(),
            ChannelError::TimedOut => self.end(Status::Hung),
            ChannelError::Cancelled => self.end(Status::Cancelled),
            ChannelError::Bad(_) | ChannelError::Io(_) => {
                self.end(Status::Broken(error.to_string()))
            }
        }
    }

    /// Ends what is left of a host that exited by itself.
    fn end_exited(&mut self) -> HostError {
        let exited = self.run.as_mut().map(|run| run.process.end());
        self.end(match exited {
            Some(Ok(status)) => Status::Exited(status),
            Some(Err(error)) => Status::Broken(format!("it cannot be reaped: {error}")),
            None => self.status.clone(),
        })
    }

    /// Ends this run: the audio thread stops using the memory, and the
    /// processes are killed and reaped.
    fn end(&mut self, status: Status) -> HostError {
        if let Some(run) = self.run.take() {
            run.ended.store(true, Ordering::Release);
        }
        self.status = status;
        HostError::Ended(self.status.clone())
    }
}

/// What an activation hands out.
struct Ends {
    ring: SharedRing,
    waker: Waker,
    done: Sleeper,
    ended: Arc<AtomicBool>,
    max_frames: usize,
}

/// The audio thread's end. Drop it on another thread, since that can unmap
/// the memory.
pub struct Playback {
    player: Player<SharedRing>,
    waker: Waker,
    done: Sleeper,
    ended: Arc<AtomicBool>,
    max_frames: usize,
}

impl Playback {
    fn new(ends: Ends) -> Self {
        Self {
            player: Player::new(ends.ring),
            waker: ends.waker,
            done: ends.done,
            ended: ends.ended,
            max_frames: ends.max_frames,
        }
    }

    /// Exchanges one block, as [`Player::exchange`] says, and wakes the host
    /// with one system call that does not wait. After the host has ended, it
    /// only fills `out` with silence.
    pub fn exchange(
        &mut self,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Played {
        if self.ended.load(Ordering::Acquire) {
            out.fill([0.0; 2]);
            return Played::Ended;
        }
        // A block that is too long for the plugin is refused as a whole, as
        // one that is too long for the ring is.
        let exchanged = self
            .player
            .exchange_at_most(self.max_frames, events, song, seek, out);
        if exchanged.sent.is_ok() {
            self.waker.wake();
        }
        Played::Exchanged(exchanged)
    }
}

impl Link for Playback {
    fn exchange(
        &mut self,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Played {
        Playback::exchange(self, events, song, seek, out)
    }
}

impl Playback {
    /// Waits until the block that was last sent is done, on a thread that may
    /// wait, such as in a test or a measurement. Returns `false` at the
    /// deadline, when the host has ended, and when no block is due.
    pub fn wait_until_ready(&self, deadline: Deadline) -> io::Result<bool> {
        while !self.player.is_ready() {
            let ended = self.ended.load(Ordering::Acquire);
            let (true, false) = (self.player.is_due(), ended) else {
                return Ok(false);
            };
            if wait([(self.done.as_fd(), PollFlags::IN)], deadline)?.is_none() {
                return Ok(self.player.is_ready());
            }
            let (true, false) = (self.done.sleep()?, deadline.has_passed()) else {
                return Ok(self.player.is_ready());
            };
        }
        Ok(true)
    }
}

/// Why [`Offline::render`] gave no frames.
#[derive(Debug)]
pub enum OfflineError {
    /// The block is not valid, so it was not sent. The next one can follow
    /// the last one that was.
    Invalid,
    Cancelled,
    TimedOut,
    /// The host exited, crashed or was ended. [`Host::check`] says which.
    Ended,
    /// The plugin could not process the block.
    Failed,
    /// The plugin gave a sample that is infinite or not a number.
    NotFinite,
    /// The host broke the protocol.
    Broken,
    /// An earlier block failed, so the frames after it would be wrong.
    AfterAnError,
    Io(io::Error),
}

impl fmt::Display for OfflineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => write!(f, "the block is not valid"),
            Self::Cancelled => write!(f, "it was cancelled"),
            Self::TimedOut => write!(f, "the plugin did not finish in time"),
            Self::Ended => write!(f, "the plugin host has ended"),
            Self::Failed => write!(f, "the plugin could not process a block"),
            Self::NotFinite => write!(f, "the plugin gave a sample that is not finite"),
            Self::Broken => write!(f, "the plugin host broke the protocol"),
            Self::AfterAnError => write!(f, "an earlier block failed"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for OfflineError {}

#[derive(Clone, Copy, PartialEq)]
enum Progress {
    /// The next block is the first one, before which the plugin is reset.
    First,
    Later,
    Failed,
}

/// The end for freezing, for a thread that may wait. It gives every frame
/// from the first block on, or an error.
pub struct Offline {
    sender: Sender<SharedRing>,
    waker: Waker,
    done: Sleeper,
    ended: Arc<AtomicBool>,
    max_frames: usize,
    progress: Progress,
}

impl Offline {
    fn new(ends: Ends) -> Self {
        Self {
            sender: Sender::new(ends.ring),
            waker: ends.waker,
            done: ends.done,
            ended: ends.ended,
            max_frames: ends.max_frames,
            progress: Progress::First,
        }
    }

    /// Fills `out` with the frames of the next block, whose events are
    /// `events`. `transport` is the song at its first frame. Blocks can have different lengths. The plugin is reset
    /// before the first one. After any error but [`OfflineError::Invalid`],
    /// every later call fails.
    pub fn render(
        &mut self,
        events: &[Event],
        transport: Transport,
        out: &mut [Frame],
        deadline: Deadline,
        cancel: &Cancel,
    ) -> Result<(), OfflineError> {
        if self.progress == Progress::Failed {
            return Err(OfflineError::AfterAnError);
        }
        let result = self.try_render(events, transport, out, deadline, cancel);
        match result {
            Ok(()) => self.progress = Progress::Later,
            Err(OfflineError::Invalid) => {}
            Err(_) => self.progress = Progress::Failed,
        }
        result
    }

    fn try_render(
        &mut self,
        events: &[Event],
        transport: Transport,
        out: &mut [Frame],
        deadline: Deadline,
        cancel: &Cancel,
    ) -> Result<(), OfflineError> {
        if out.len() > self.max_frames {
            return Err(OfflineError::Invalid);
        }
        let before = Before {
            stop_notes: false,
            reset: self.progress == Progress::First,
        };
        let transport = Some(transport);
        let sent = match self.sender.send(out.len(), events, transport, before) {
            Ok(sent) => sent,
            Err(NotSent::Invalid) => return Err(OfflineError::Invalid),
            // Each block is taken before the next is sent, so a full ring
            // means that the host took back what it had done.
            Err(NotSent::Full | NotSent::Broken) => return Err(OfflineError::Broken),
        };
        self.waker.wake();
        // Why to stop, after one more look for the result, which the host may
        // have written just before.
        let mut stop = None;
        loop {
            match self.sender.take(&sent, out) {
                Taken::Sound => return Ok(()),
                Taken::Late => {}
                Taken::Failed => return Err(OfflineError::Failed),
                Taken::NotFinite => return Err(OfflineError::NotFinite),
                Taken::Nothing | Taken::WrongLength | Taken::Broken => {
                    return Err(OfflineError::Broken);
                }
            }
            if let Some(error) = stop {
                return Err(error);
            }
            if self.ended.load(Ordering::Acquire) {
                return Err(OfflineError::Ended);
            }
            let files = [cancel.as_fd(), self.done.as_fd()].map(|file| (file, PollFlags::IN));
            match wait(files, deadline).map_err(OfflineError::Io)? {
                None => return Err(OfflineError::TimedOut),
                Some(0) => return Err(OfflineError::Cancelled),
                Some(_) => {}
            }
            let open = self.done.sleep().map_err(OfflineError::Io)?;
            stop = match (open, deadline.has_passed()) {
                (false, _) => Some(OfflineError::Ended),
                (true, true) => Some(OfflineError::TimedOut),
                (true, false) => None,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wait::{MOST_PER_LOOK, now};

    /// News that the host may send at any time.
    const CHANGED: Reply = Reply::Changed(Change::Other);

    #[test]
    fn a_host_hangs_once_a_block_has_waited_for_the_limit() {
        let step = HANG / 2;
        let mut watch = Watch::default();
        assert!(!watch.hangs(1, 0, step));
        assert!(watch.hangs(1, 0, step));
    }

    #[test]
    fn a_host_that_is_idle_or_still_does_blocks_does_not_hang() {
        let mut watch = Watch::default();
        for block in 0..4 {
            assert!(!watch.hangs(block + 4, block, HANG / 2), "{block}");
        }
        assert!(!watch.hangs(9, 9, HANG * 2));
        assert!(!watch.hangs(10, 9, HANG / 2));
    }

    #[test]
    fn the_host_is_found_beside_the_program_that_a_link_leads_to() {
        let folder = std::env::temp_dir().join(format!("pathos-beside-{}", std::process::id()));
        let bin = folder.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("pathos"), "").unwrap();
        let link = folder.join("link");
        std::os::unix::fs::symlink(bin.join("pathos"), &link).unwrap();
        let program = HostProgram::beside(&link).unwrap();
        let expected = bin.canonicalize().unwrap().join(PROGRAM);
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(program.path(), expected);
        assert!(HostProgram::beside(&link).is_err(), "no such program");
    }

    #[test]
    fn a_program_that_does_not_exist_cannot_be_started() {
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        let started = Host::start(program, Deadline::after(HANG));
        assert!(matches!(started, Err(HostError::Start(_))));
    }

    #[test]
    fn a_program_that_is_not_a_host_is_reported_and_reaped() {
        // It ignores its arguments and exits without an answer.
        let program = HostProgram::new("true");
        let started = Host::start(program, Deadline::after(Duration::from_secs(30)));
        match started {
            Err(HostError::Ended(Status::Exited(status))) => assert!(status.success()),
            Err(error) => panic!("{error}"),
            Ok(_) => panic!("it started"),
        }
    }

    fn soon() -> Deadline {
        Deadline::after(Duration::from_secs(30))
    }

    /// A host whose process stops itself at once and so never answers. The
    /// test answers for it, through the other end of its channel.
    fn fake() -> (Host, Channel, UnixStream) {
        fake_that("kill -STOP $$", None)
    }

    fn cancellable_fake(cancel: &Cancel) -> (Host, Channel, UnixStream) {
        fake_that("kill -STOP $$", Some(cancel.clone()))
    }

    /// The same, but its process runs a script.
    fn fake_that(script: &str, cancel: Option<Cancel>) -> (Host, Channel, UnixStream) {
        let mut command = Command::new("sh");
        command.args(["-c", script, "sh"]);
        let (control, theirs) = UnixStream::pair().unwrap();
        let (ring, memory) = SharedRing::create().unwrap();
        let (sleeper, waker) = pipe().unwrap();
        let (done, host_done) = pipe().unwrap();
        let files = Inherited {
            control: theirs.as_fd(),
            memory: memory.as_fd(),
            sleeper: sleeper.as_fd(),
            waker: waker.as_fd(),
            done: host_done.as_fd(),
        };
        let process = Process::start(&mut command, &files).unwrap();
        let host = Host {
            program: HostProgram::new("sh"),
            run: Some(Run {
                process,
                control: Channel::cancellable(control, cancel.clone()).unwrap(),
                ring,
                waker,
                done: Some(done),
                ended: Arc::new(AtomicBool::new(false)),
                mode: None,
                watch: Watch::default(),
            }),
            cancel,
            status: Status::Running,
            news: News::default(),
            loaded: None,
            state: None,
            clock: Stopwatch::start(),
        };
        let raw = theirs.try_clone().unwrap();
        (host, Channel::new(theirs).unwrap(), raw)
    }

    const START: Transport = Transport {
        beats: 0.0,
        seconds: 0.0,
        tempo: 120.0,
        playing: true,
    };

    fn passed() -> Deadline {
        Deadline::after(Duration::ZERO)
    }

    fn is_cancelled<T>(result: &Result<T, HostError>) -> bool {
        matches!(result, Err(HostError::Ended(Status::Cancelled)))
    }

    #[test]
    fn nothing_is_started_after_a_cancel() {
        let cancel = Cancel::new().unwrap();
        cancel.cancel();
        let program = HostProgram::new("/nonexistent/pathos-plugin-host");
        let started = Host::start_cancellable(program, cancel.clone(), soon());
        assert!(is_cancelled(&started), "{:?}", started.err());

        let (mut host, _control, _raw) = cancellable_fake(&cancel);
        host.program = HostProgram::new("/nonexistent/pathos-plugin-host");
        assert!(is_cancelled(&host.restart(soon())));
        assert_eq!(*host.status(), Status::Cancelled);
    }

    #[test]
    fn a_cancel_ends_the_host_even_if_its_answer_is_there() {
        type Ask = fn(&mut Host) -> Option<Status>;
        let asks: [Ask; 2] = [
            |host| match host.latency(soon()) {
                Err(HostError::Ended(status)) => Some(status),
                _ => None,
            },
            |host| Some(host.check(Duration::ZERO).clone()),
        ];
        for ask in asks {
            let cancel = Cancel::new().unwrap();
            let (mut host, mut control, _raw) = cancellable_fake(&cancel);
            let ended = host.run.as_ref().map(|run| run.ended.clone()).unwrap();
            control.send(&CHANGED, soon()).unwrap();
            control.send(&Reply::Latency(5), soon()).unwrap();
            cancel.cancel();
            assert_eq!(ask(&mut host), Some(Status::Cancelled));
            assert_eq!(host.process_id(), None);
            assert!(ended.load(Ordering::Acquire), "the audio thread is told");
            assert!(is_cancelled(&host.parameters(soon())), "it stays so");
        }
    }

    /// The answer is sent only after the cancel, so a request that returns it
    /// did not look at the cancel between two messages.
    #[test]
    fn a_cancel_is_found_while_messages_keep_arriving() {
        let cancel = Cancel::new().unwrap();
        let (mut host, mut control, _raw) = cancellable_fake(&cancel);
        let sends = std::thread::spawn(move || {
            // The socket does not hold this many, so some have been read.
            for _ in 0..100_000 {
                control.send(&CHANGED, soon()).unwrap();
            }
            cancel.cancel();
            // The host can end before it has taken these.
            for reply in [CHANGED, Reply::Latency(5)] {
                let _ = control.send(&reply, soon());
            }
        });
        let result = host.latency(soon());
        assert!(is_cancelled(&result), "{result:?}");
        sends.join().unwrap();
    }

    #[test]
    fn news_is_not_read_on_and_on_after_the_deadline() {
        let (mut host, mut control, _raw) = fake();
        for _ in 0..100 {
            control.send(&CHANGED, soon()).unwrap();
        }
        control.send(&Reply::Latency(5), soon()).unwrap();
        let error = host.latency(passed());
        assert!(
            matches!(error, Err(HostError::Ended(Status::Hung))),
            "{error:?}"
        );
    }

    #[test]
    fn a_shutdown_does_not_read_on_and_on_after_the_deadline() {
        let (mut host, mut control, _raw) = fake();
        for _ in 0..100 {
            control.send(&CHANGED, soon()).unwrap();
        }
        let Some(run) = &mut host.run else {
            panic!("it runs");
        };
        assert!(run.ask_to_shut_down(passed()));
        let left = run.control.receive::<Reply>(passed());
        assert!(matches!(left, Ok(CHANGED)), "{left:?}");
    }

    #[test]
    fn wake_ups_without_a_result_are_not_read_on_and_on_after_the_deadline() {
        let start = |mode| {
            let (mut host, mut control, _raw) = fake();
            control.send(&Reply::Latency(0), soon()).unwrap();
            let (done, wakes) = pipe().unwrap();
            if let Some(run) = &mut host.run {
                run.done = Some(done);
            }
            let ends = host.activate(48_000, 4, mode, soon()).unwrap().0;
            // More than is taken at once.
            for _ in 0..1000 {
                wakes.wake();
            }
            (host, ends, wakes)
        };
        let is_left = |done: &Sleeper| {
            let ready = wait([(done.as_fd(), PollFlags::IN)], passed());
            ready.unwrap().is_some()
        };
        let mut out = [[0.0; 2]; 4];

        let (_host, ends, _wakes) = start(Mode::Offline);
        let mut offline = Offline::new(ends);
        let cancel = Cancel::new().unwrap();
        let error = offline.render(&[], START, &mut out, passed(), &cancel);
        assert!(matches!(error, Err(OfflineError::TimedOut)), "{error:?}");
        assert!(is_left(&offline.done), "offline");

        let (_host, ends, _wakes) = start(Mode::Playback);
        let mut playback = Playback::new(ends);
        playback.exchange(&[], None, false, &mut out);
        assert!(!playback.wait_until_ready(passed()).unwrap());
        assert!(is_left(&playback.done), "playback");
    }

    #[test]
    fn nothing_is_read_or_waited_for_when_no_block_is_due() {
        let (mut host, mut control, _raw) = fake();
        control.send(&Reply::Latency(0), soon()).unwrap();
        let (done, wakes) = pipe().unwrap();
        if let Some(run) = &mut host.run {
            run.done = Some(done);
        }
        let (playback, _) = host.playback(48_000, 4, soon()).unwrap();
        wakes.wake();
        assert!(!playback.wait_until_ready(passed()).unwrap());
        let left = wait([(playback.done.as_fd(), PollFlags::IN)], passed());
        assert_eq!(left.unwrap(), Some(0), "the byte was read");
    }

    #[test]
    fn a_host_that_exits_is_found_even_if_its_channel_stays_open() {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let (mut host, _control, _raw) = fake_that("exit 3", None);
        let id = host.process_id().and_then(|id| i32::try_from(id).ok());
        let pid = WaitId::Pid(id.and_then(Pid::from_raw).unwrap());
        // It waits for the exit and leaves the process to be reaped.
        waitid(pid, WaitIdOptions::EXITED.union(WaitIdOptions::NOWAIT)).unwrap();
        match host.check(Duration::ZERO) {
            Status::Exited(status) => assert_eq!(status.code(), Some(3)),
            status => panic!("{status}"),
        }
    }

    fn is_broken(status: &Status) -> bool {
        matches!(status, Status::Broken(_))
    }

    #[test]
    fn bytes_that_are_not_a_message_end_the_host() {
        use std::io::Write;
        let (mut host, _control, mut raw) = fake();
        raw.write_all(b"a plugin prints").unwrap();
        let error = host.parameters(soon());
        assert!(matches!(error, Err(HostError::Ended(status)) if is_broken(&status)));
        assert!(is_broken(host.status()));
        assert_eq!(host.process_id(), None);
    }

    #[test]
    fn an_answer_to_another_request_ends_the_host() {
        type Ask = fn(&mut Host) -> Option<HostError>;
        let asks: [Ask; 7] = [
            |host| host.list(Path::new("a"), soon()).err(),
            |host| host.load(Path::new("a"), "a", soon()).err(),
            |host| host.save_state(soon()).err(),
            |host| host.set_parameters(&[(1, 0.5)], soon()).err(),
            |host| host.parameters(soon()).err(),
            |host| host.latency(soon()).err(),
            |host| host.playback(48_000, 64, soon()).err(),
        ];
        for (index, ask) in asks.into_iter().enumerate() {
            let (mut host, mut control, _raw) = fake();
            control.send(&Reply::Ready, soon()).unwrap();
            let error = ask(&mut host);
            let broken = matches!(&error, Some(HostError::Ended(status)) if is_broken(status));
            assert!(broken, "{index}: {error:?}");
        }
        let (mut host, mut control, _raw) = fake();
        control.send(&Reply::Done, soon()).unwrap();
        assert!(is_broken(host.check(Duration::ZERO)), "nothing was asked");
    }

    #[test]
    fn a_host_that_does_not_answer_in_time_is_ended() {
        let (mut host, _control, _raw) = fake();
        let error = host.latency(Deadline::after(Duration::from_millis(20)));
        assert!(matches!(error, Err(HostError::Ended(Status::Hung))));
        let error = host.latency(soon());
        assert!(matches!(error, Err(HostError::Ended(Status::Hung))));
    }

    #[test]
    fn a_refusal_and_a_request_over_a_limit_leave_the_host_running() {
        let (mut host, mut control, _raw) = fake();
        control
            .send(&Reply::Failed("no".to_owned()), soon())
            .unwrap();
        let refused = host.load(Path::new("a"), "a", soon());
        assert!(matches!(refused, Err(HostError::Refused(reason)) if reason == "no"));
        assert_eq!(host.loaded, None, "a restart must not load it");
        let long = host.load_state(vec![0; crate::message::MAX_BODY + 1], soon());
        assert!(matches!(long, Err(HostError::TooLong(_))));
        assert_eq!(*host.check(Duration::ZERO), Status::Running);
    }

    /// News is kept whether or not an answer is due, and the changes keep
    /// their order.
    #[test]
    fn news_is_kept_whether_or_not_an_answer_is_due() {
        let (mut host, mut control, _raw) = fake();
        let changes = [
            Change::Begin(2),
            Change::Value { id: 2, value: 0.5 },
            Change::End { id: 2, value: 0.5 },
            Change::Other,
        ];
        control.send(&Reply::Restarting, soon()).unwrap();
        control.send(&Reply::Restarted(7), soon()).unwrap();
        control.send(&Reply::Changed(changes[0]), soon()).unwrap();
        control.send(&Reply::WindowClosed, soon()).unwrap();
        control.send(&Reply::ParametersChanged, soon()).unwrap();
        control.send(&Reply::Changed(changes[1]), soon()).unwrap();
        control.send(&Reply::Latency(5), soon()).unwrap();
        assert_eq!(host.latency(soon()).unwrap(), 5);
        for change in &changes[2..] {
            control.send(&Reply::Changed(*change), soon()).unwrap();
        }
        assert_eq!(*host.check(Duration::ZERO), Status::Running);
        let news = News {
            restarted: Some(7),
            parameters_changed: true,
            changes: changes.to_vec(),
            window_closed: true,
        };
        assert_eq!(host.take_news(), news);
        assert_eq!(host.take_news(), News::default());
    }

    /// A window is opened and closed by a request each, which the host
    /// answers when it is done, or refuses with its reason.
    #[test]
    fn a_window_is_opened_and_closed_by_requests() {
        let (mut host, mut control, _raw) = fake();
        control.send(&Reply::Done, soon()).unwrap();
        host.open_window("Surge XT - Track 2", soon()).unwrap();
        let asked: Request = control.receive(soon()).unwrap();
        assert_eq!(asked, Request::OpenWindow("Surge XT - Track 2".to_owned()));
        control.send(&Reply::Done, soon()).unwrap();
        host.close_window(soon()).unwrap();
        let asked: Request = control.receive(soon()).unwrap();
        assert_eq!(asked, Request::CloseWindow);
        let no = Reply::Failed("the plugin has no window".to_owned());
        control.send(&no, soon()).unwrap();
        let refused = host.open_window("a", soon());
        assert!(matches!(refused, Err(HostError::Refused(reason)) if reason.contains("no window")));
        assert_eq!(*host.check(Duration::ZERO), Status::Running);
        control.send(&Reply::Latency(3), soon()).unwrap();
        let wrong = host.close_window(soon());
        assert!(matches!(wrong, Err(HostError::Ended(Status::Broken(_)))));
    }

    #[test]
    fn a_hang_is_found_only_in_playback_with_a_block_that_waits() {
        for (mode, hangs) in [(Mode::Playback, true), (Mode::Offline, false)] {
            let (mut host, mut control, _raw) = fake();
            control.send(&Reply::Latency(0), soon()).unwrap();
            let mut ends = host.activate(48_000, 4, mode, soon()).unwrap().0;
            assert_eq!(*host.check(HANG * 2), Status::Running, "no block waits");
            let mut sender = Sender::new(ends.ring.clone());
            sender.send(4, &[], None, Before::default()).unwrap();
            ends.max_frames = 4;
            let expected = if hangs { Status::Hung } else { Status::Running };
            assert_eq!(*host.check(HANG), expected);
            assert_eq!(ends.ended.load(Ordering::Acquire), hangs);
        }
    }

    /// Long enough for a busy machine, and short enough that a wait that is
    /// not woken fails the test soon.
    const WOKEN: Duration = Duration::from_secs(5);

    #[test]
    fn a_wait_ends_at_an_order_at_news_or_at_its_limit_and_then_checks_the_host() {
        let (mut host, mut control, _raw) = fake();
        let (sleeper, waker) = pipe().unwrap();
        let short = Duration::from_millis(20);
        let running = &Status::Running;
        let waited = host.wait_and_check(&sleeper, short).unwrap();
        assert_eq!(waited, (Wake::Limit, running));
        waker.wake();
        waker.wake();
        let waited = host.wait_and_check(&sleeper, WOKEN).unwrap();
        assert_eq!(waited, (Wake::Order, running));
        let waited = host.wait_and_check(&sleeper, short).unwrap();
        assert_eq!(waited, (Wake::Limit, running), "the wake-ups were taken");
        // Only a check finds that this is not news.
        control.send(&Reply::Done, soon()).unwrap();
        let (woke, status) = host.wait_and_check(&sleeper, WOKEN).unwrap();
        assert_eq!(woke, Wake::Host);
        assert!(is_broken(status), "{status}");
    }

    #[test]
    fn a_cancel_ends_the_wait_and_the_host() {
        let cancel = Cancel::new().unwrap();
        let (mut host, _control, _raw) = cancellable_fake(&cancel);
        let (sleeper, _waker) = pipe().unwrap();
        cancel.cancel();
        let waited = host.wait_and_check(&sleeper, WOKEN).unwrap();
        assert_eq!(waited, (Wake::Host, &Status::Cancelled));
        let short = Duration::from_millis(20);
        let waited = host.wait_and_check(&sleeper, short).unwrap();
        assert_eq!(
            waited,
            (Wake::Limit, &Status::Cancelled),
            "a host that has ended does not wake it"
        );
    }

    /// The thread that looks can be late, or the system can sleep, while a
    /// block waits.
    #[test]
    fn a_late_look_counts_only_its_limit_towards_a_hang() {
        let (mut host, mut control, _raw) = fake();
        control.send(&Reply::Latency(0), soon()).unwrap();
        let ends = host.activate(48_000, 4, Mode::Playback, soon()).unwrap().0;
        let mut sender = Sender::new(ends.ring.clone());
        sender.send(4, &[], None, Before::default()).unwrap();
        let (sleeper, _waker) = pipe().unwrap();
        let looks = HANG.div_duration_f64(MOST_PER_LOOK) as u32;
        for look in 1..looks {
            host.clock = Stopwatch(now().checked_sub(HANG * 5).unwrap());
            let waited = host.wait_and_check(&sleeper, Duration::ZERO).unwrap();
            assert_eq!(waited, (Wake::Limit, &Status::Running), "{look}");
        }
        host.clock = Stopwatch(now().checked_sub(HANG * 5).unwrap());
        let waited = host.wait_and_check(&sleeper, Duration::ZERO).unwrap();
        assert_eq!(waited, (Wake::Limit, &Status::Hung));
    }

    fn playing_fake() -> (Host, Channel, UnixStream, Ends) {
        let (mut host, mut control, raw) = fake();
        control.send(&Reply::Latency(0), soon()).unwrap();
        let ends = host.activate(48_000, 4, Mode::Playback, soon()).unwrap().0;
        (host, control, raw, ends)
    }

    /// A long request, such as a save, must not hide a hang of the audio.
    #[test]
    fn a_hang_is_found_while_a_request_of_playback_waits() {
        let (mut host, _control, _raw, ends) = playing_fake();
        let mut sender = Sender::new(ends.ring.clone());
        sender.send(4, &[], None, Before::default()).unwrap();
        assert_eq!(
            *host.check(HANG - Duration::from_millis(1)),
            Status::Running
        );
        let deadline = Deadline::after(Duration::from_secs(8));
        let error = host.save_state(deadline);
        assert!(
            matches!(error, Err(HostError::Ended(Status::Hung))),
            "{error:?}"
        );
        assert!(!deadline.has_passed(), "it was found before the deadline");
    }

    #[test]
    fn a_request_of_playback_waits_past_its_looks_for_its_answer() {
        let (mut host, mut control, _raw, _ends) = playing_fake();
        let answers = std::thread::spawn(move || {
            let (sleeper, _waker) = pipe().unwrap();
            let later = Deadline::after(CHECK_EVERY * 3);
            assert_eq!(
                wait([(sleeper.as_fd(), PollFlags::IN)], later).unwrap(),
                None
            );
            control.send(&Reply::Latency(5), soon()).unwrap();
            control
        });
        assert_eq!(host.latency(soon()).unwrap(), 5);
        answers.join().unwrap();
    }

    /// A slow reactivation keeps blocks waiting in the ring, so only the
    /// longer limit of a restart applies to it.
    #[test]
    fn a_restart_holds_the_check_of_blocks_up_to_its_own_limit() {
        let (mut host, mut control, _raw, ends) = playing_fake();
        let mut sender = Sender::new(ends.ring.clone());
        sender.send(4, &[], None, Before::default()).unwrap();
        assert!(!host.is_restarting());
        control.send(&Reply::Restarting, soon()).unwrap();
        assert_eq!(*host.check(HANG * 2), Status::Running);
        assert!(host.is_restarting());
        let left = RESTART - HANG * 2;
        assert_eq!(*host.check(left - Duration::from_nanos(1)), Status::Running);
        assert_eq!(*host.check(Duration::from_nanos(1)), Status::Hung);
        assert!(ends.ended.load(Ordering::Acquire));
    }

    #[test]
    fn after_a_restart_a_waiting_block_has_the_whole_limit_again() {
        let (mut host, mut control, _raw, ends) = playing_fake();
        let mut sender = Sender::new(ends.ring.clone());
        sender.send(4, &[], None, Before::default()).unwrap();
        let almost = HANG - Duration::from_millis(1);
        assert_eq!(*host.check(almost), Status::Running);
        control.send(&Reply::Restarting, soon()).unwrap();
        control.send(&Reply::Restarted(3), soon()).unwrap();
        assert_eq!(*host.check(Duration::ZERO), Status::Running);
        assert!(!host.is_restarting());
        assert_eq!(host.take_news().restarted, Some(3));
        assert_eq!(*host.check(almost), Status::Running);
        assert_eq!(*host.check(Duration::from_millis(1)), Status::Hung);
    }

    /// The host may already wait for the answer to another request.
    #[test]
    fn a_restart_is_heard_while_a_request_waits() {
        let (mut host, mut control, _raw, ends) = playing_fake();
        let mut sender = Sender::new(ends.ring.clone());
        sender.send(4, &[], None, Before::default()).unwrap();
        control.send(&Reply::Restarting, soon()).unwrap();
        control.send(&Reply::Latency(5), soon()).unwrap();
        assert_eq!(host.latency(soon()).unwrap(), 5);
        assert!(host.is_restarting());
        assert_eq!(*host.check(HANG * 2), Status::Running);
    }

    #[test]
    fn a_restart_out_of_order_breaks_the_protocol() {
        let twice = [Reply::Restarting, Reply::Restarting];
        let not_begun = [Reply::Restarted(0), CHANGED];
        for (index, replies) in [twice, not_begun].into_iter().enumerate() {
            let (mut host, mut control, _raw) = fake();
            for reply in &replies {
                control.send(reply, soon()).unwrap();
            }
            assert!(is_broken(host.check(Duration::ZERO)), "{index}");
            assert!(!host.is_restarting(), "{index}");
            let (mut host, mut control, _raw) = fake();
            for reply in replies.iter().chain([&Reply::Latency(5)]) {
                control.send(reply, soon()).unwrap();
            }
            let error = host.latency(soon());
            let broken = matches!(&error, Err(HostError::Ended(status)) if is_broken(status));
            assert!(broken, "{index}: {error:?}");
        }
    }

    #[test]
    fn a_block_over_the_activated_length_is_not_sent() {
        let (mut host, mut control, _raw) = fake();
        control.send(&Reply::Latency(0), soon()).unwrap();
        let (mut playback, _) = host.playback(48_000, 4, soon()).unwrap();
        let sent = |played| match played {
            Played::Exchanged(exchanged) => exchanged.sent,
            Played::Ended => Err(NotSent::Broken),
        };
        let long = playback.exchange(&[], None, false, &mut [[0.0; 2]; 5]);
        assert_eq!(sent(long), Err(NotSent::Invalid));
        let whole = playback.exchange(&[], None, false, &mut [[0.0; 2]; 4]);
        assert_eq!(sent(whole), Ok(()));
        assert!(
            !playback
                .wait_until_ready(Deadline::after(Duration::ZERO))
                .unwrap()
        );
        host.stop();
        assert_eq!(
            playback.exchange(&[], None, false, &mut [[0.0; 2]; 4]),
            Played::Ended
        );
    }

    #[test]
    fn shutting_down_asks_the_host_first_and_then_ends_it() {
        let (mut host, mut control, _raw) = fake();
        host.shut_down(Deadline::after(Duration::from_millis(20)));
        assert_eq!(
            control.receive::<Request>(soon()).unwrap(),
            Request::Shutdown
        );
        assert_eq!(*host.status(), Status::Stopped);
        assert_eq!(host.process_id(), None);
    }

    #[test]
    fn every_status_and_error_says_what_happened() {
        use std::os::unix::process::ExitStatusExt;
        let io = || io::Error::other("no disk");
        let exited = Status::Exited(ExitStatus::from_raw(9));
        let texts = [
            (Status::Running.to_string(), "runs"),
            (Status::Stopped.to_string(), "stopped"),
            (Status::Cancelled.to_string(), "cancelled"),
            (exited.to_string(), "signal: 9"),
            (Status::Hung.to_string(), "in time"),
            (
                Status::Broken("a reason".to_owned()).to_string(),
                "a reason",
            ),
            (
                HostError::Start(io()).to_string(),
                "cannot start the plugin host: no disk",
            ),
            (
                HostError::Refused("not an instrument".to_owned()).to_string(),
                "instrument",
            ),
            (
                HostError::TooLong(BadMessage::TooLong).to_string(),
                "too long",
            ),
            (HostError::WrongState("twice").to_string(), "twice"),
            (HostError::Ended(Status::Hung).to_string(), "in time"),
            (HostError::Io(io()).to_string(), "no disk"),
            (OfflineError::Invalid.to_string(), "not valid"),
            (OfflineError::Cancelled.to_string(), "cancelled"),
            (OfflineError::TimedOut.to_string(), "in time"),
            (OfflineError::Ended.to_string(), "has ended"),
            (OfflineError::Failed.to_string(), "could not process"),
            (OfflineError::NotFinite.to_string(), "not finite"),
            (OfflineError::Broken.to_string(), "protocol"),
            (OfflineError::AfterAnError.to_string(), "earlier"),
            (OfflineError::Io(io()).to_string(), "no disk"),
        ];
        for (text, part) in texts {
            assert!(text.contains(part), "{text}");
        }
    }
}
