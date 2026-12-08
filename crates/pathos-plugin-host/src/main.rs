//! The process that loads one plugin for pathos (ADR 41). pathos starts it
//! and passes it the control channel, the shared memory and the wake-up
//! pipes. It is of no use alone.
//!
//! It has three threads. The main thread makes every call into the plugin
//! that CLAP reserves for it, in its main loop. The audio thread processes
//! the blocks. A third one reads the control channel and ends the process
//! when the channel closes, so that a plugin that hangs cannot outlive the
//! app.

mod audio;
mod callbacks;
#[cfg(target_os = "macos")]
mod cocoa;
mod files;
mod main_loop;
mod parameters;
mod plugin;
mod ports;
mod timers;
mod window;
#[cfg(target_os = "linux")]
mod x11;

use std::os::fd::AsFd;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use pathos_plugin_ipc::channel::{Channel, ChannelError};
use pathos_plugin_ipc::memory::SharedRing;
use pathos_plugin_ipc::message::{Reply, Request};
use pathos_plugin_ipc::process::{HostEnds, end_now, inherit};
use pathos_plugin_ipc::ring::Receiver;
use pathos_plugin_ipc::wait::{Deadline, Sleeper, Waker};
use pathos_plugin_ipc::{output, values};

use crate::audio::{Exchange, Values};
use crate::callbacks::Asked;
use crate::files::{Found, Watching};
use crate::main_loop::{MainLoop, limit, now, round};
use crate::plugin::{Failure, Plugin, failed};
use crate::window::Screens;

/// Ends the process when it is dropped, so that it does not go on without one
/// of its threads. A panic drops it too.
pub struct EndsWithThread;

impl Drop for EndsWithThread {
    fn drop(&mut self) {
        end_now();
    }
}

/// How long the app may take to read what the host sends.
const SEND_LIMIT: Duration = Duration::from_secs(60);

/// The most requests that the main thread answers before it serves the
/// plugin, its timers and its files, so that none of them waits for the
/// others.
const REQUESTS_AT_ONCE: usize = 16;

fn main() -> ExitCode {
    #[expect(
        clippy::disallowed_methods,
        reason = "the displays on which a plugin's window opens are those of the app's environment"
    )]
    let screens = Screens::new(
        std::env::var_os("DISPLAY"),
        std::env::var_os("WAYLAND_DISPLAY"),
    );
    let started = inherit(std::env::args_os().skip(1)).and_then(|ends| Host::new(ends, screens));
    match started {
        Ok((host, requests)) => host.run(&requests),
        Err(error) => {
            eprintln!("pathos-plugin-host: {error}");
            ExitCode::FAILURE
        }
    }
}

/// What the first activation takes.
struct Ends {
    ring: SharedRing,
    sleeper: Sleeper,
    done: Waker,
}

struct Host {
    control: Channel,
    main_loop: MainLoop,
    asked: Arc<Asked>,
    waker: Waker,
    ends: Option<Ends>,
    plugin: Option<Plugin>,
    /// Where the plugin's window can open.
    screens: Screens,
}

impl Host {
    /// Starts the thread that reads the control channel. It wakes the main
    /// thread, which is this one, after each request.
    fn new(ends: HostEnds, screens: Screens) -> std::io::Result<(Self, mpsc::Receiver<Request>)> {
        let mut requests = Channel::try_from(ends.control.as_fd().try_clone_to_owned()?)?;
        let (sender, receiver) = mpsc::channel();
        let (main_loop, wakes_main) = MainLoop::new()?;
        let asked = Asked::new(wakes_main);
        let main = asked.clone();
        thread::Builder::new()
            .name("control".to_owned())
            .spawn(move || {
                // Only this thread finds out that the app is gone.
                let _ends = EndsWithThread;
                loop {
                    match requests.receive(Deadline::after(Duration::MAX)) {
                        Ok(request) => {
                            if sender.send(request).is_err() {
                                return;
                            }
                            main.wake_main();
                        }
                        Err(ChannelError::TimedOut) => {}
                        // The app is gone, or it broke the protocol.
                        Err(_) => end_now(),
                    }
                }
            })?;
        let host = Self {
            control: ends.control,
            main_loop,
            asked,
            waker: ends.waker,
            ends: Some(Ends {
                ring: ends.ring,
                sleeper: ends.sleeper,
                done: ends.done,
            }),
            plugin: None,
            screens,
        };
        Ok((host, receiver))
    }

    /// The main loop, which does its rounds until one ends the process.
    fn run(mut self, requests: &mpsc::Receiver<Request>) -> ExitCode {
        self.send(&Reply::Ready);
        let mut found = Found::default();
        let mut answered = 0;
        loop {
            if let Some(exit) = round(|| self.round(requests, &mut found, &mut answered)) {
                return exit;
            }
        }
    }

    /// One round of the main loop, which answers what it can, then serves
    /// the plugin, calls its due timers and tells its files what the last
    /// wait `found`, and waits. A round that only answered a request, of
    /// which `answered` counts those in a row, does not wait. The wait takes
    /// the bytes of a wake-up before the next round looks for work, so a
    /// wake-up that comes after a look ends the next wait at once, and none
    /// is lost. Returns how the process ends, if it does.
    fn round(
        &mut self,
        requests: &mpsc::Receiver<Request>,
        found: &mut Found,
        answered: &mut usize,
    ) -> Option<ExitCode> {
        if let Some(answer) = self.plugin.as_mut().and_then(Plugin::answer) {
            // The outputs from before the plugin had the values come
            // first, so the app knows which settings they were made on.
            self.report();
            self.send(&answer.map_or_else(|reason| failed(&reason), |()| Reply::Done));
        }
        // While the audio thread has not answered a group of values, the
        // plugin is served but no other request is taken.
        let next = if self.plugin.as_ref().is_some_and(Plugin::waits) {
            Err(TryRecvError::Empty)
        } else {
            requests.try_recv()
        };
        let busy = match next {
            Ok(Request::Shutdown) => return Some(ExitCode::SUCCESS),
            Ok(request) => {
                match self.answer(request) {
                    Ok(Some(reply)) => self.send(&reply),
                    // The answer comes from the audio thread.
                    Ok(None) => {}
                    Err(reason) => self.send(&failed(&reason)),
                }
                *answered += 1;
                if *answered < REQUESTS_AT_ONCE {
                    return None;
                }
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => return Some(ExitCode::FAILURE),
        };
        *answered = 0;
        if !self.serve() {
            return Some(ExitCode::FAILURE);
        }
        let busy = self.serve_window() | busy;
        let (watching, due) = self.call_timers_and_files(found);
        let window = self.plugin.as_ref().and_then(Plugin::window_fd);
        match self
            .main_loop
            .wait(&watching, window, limit(busy, due, now()))
        {
            Ok(next) => *found = next,
            Err(error) => {
                eprintln!("pathos-plugin-host: {error}");
                return Some(ExitCode::FAILURE);
            }
        }
        None
    }

    /// Calls the plugin's timers that are due and tells its files what was
    /// `found`. Returns the files and when the next timer is due, after
    /// what these calls changed.
    fn call_timers_and_files(&mut self, found: &Found) -> (Watching, Option<Instant>) {
        let Some(plugin) = &mut self.plugin else {
            return (Watching::default(), None);
        };
        plugin.call_timers(now());
        plugin.call_files(&found.ready);
        (plugin.watching(), plugin.next_timer())
    }

    /// Does what the plugin has asked for. Returns `false` if the plugin
    /// cannot go on.
    fn serve(&mut self) -> bool {
        let Some(plugin) = &mut self.plugin else {
            return true;
        };
        let control = &mut self.control;
        match plugin.serve(&mut |news| send(control, &news)) {
            Ok(()) => true,
            Err(reason) => {
                eprintln!("pathos-plugin-host: {reason}");
                false
            }
        }
    }

    /// Serves the plugin's window. Returns whether events of its display
    /// may still wait.
    fn serve_window(&mut self) -> bool {
        let Some(plugin) = &mut self.plugin else {
            return false;
        };
        let control = &mut self.control;
        plugin.serve_window(&mut |news| send(control, &news))
    }

    fn report(&mut self) {
        if let Some(plugin) = &mut self.plugin {
            let control = &mut self.control;
            plugin.report(&mut |news| send(control, &news));
        }
    }

    fn send(&mut self, reply: &Reply) {
        send(&mut self.control, reply);
    }

    /// The answer to `request`, or `None` if the plugin gives it later.
    fn answer(&mut self, request: Request) -> Result<Option<Reply>, Failure> {
        if let Request::SetParameters(values) = &request
            && let Some(plugin) = self.plugin.as_mut().filter(|plugin| plugin.is_active())
        {
            return plugin.send_values(values).map(|()| None);
        }
        self.answer_now(request).map(Some)
    }

    fn answer_now(&mut self, request: Request) -> Result<Reply, Failure> {
        match request {
            Request::List { file } => return plugin::list(&file).map(Reply::Plugins),
            Request::Load { file, id } => {
                if self.plugin.is_some() {
                    return Err("this host has a plugin already".to_owned());
                }
                let waker = self.waker.as_fd().try_clone_to_owned();
                let waker = waker.map_err(|error| error.to_string())?.into();
                let plugin = Plugin::load(&file, &id, self.asked.clone(), waker)?;
                self.plugin = Some(plugin);
                return Ok(Reply::Done);
            }
            _ => {}
        }
        let plugin = self.plugin.as_mut().ok_or("no plugin is loaded")?;
        match request {
            Request::Activate(activation) => {
                let ends = self.ends.take().ok_or("the plugin was activated before")?;
                let (sender, receiver) = values::channel();
                let (outputs, taken) = output::channel();
                let exchange = Exchange {
                    receiver: Receiver::new(ends.ring, activation.max_frames as usize),
                    sleeper: ends.sleeper,
                    done: ends.done,
                    keys: 0,
                    time: 0,
                    values: Values::new(receiver),
                    outputs,
                };
                plugin
                    .activate(activation, exchange, (sender, taken))
                    .map(Reply::Latency)
            }
            Request::SaveState => plugin.save_state().map(Reply::State),
            Request::LoadState(state) => plugin.load_state(&state).map(|()| Reply::Done),
            Request::SetParameters(values) => plugin.set_parameters(&values).map(|()| Reply::Done),
            Request::Parameters => Ok(Reply::Parameters(plugin.parameters())),
            Request::Latency if !plugin.is_active() => {
                Err("the latency is known only once the plugin is active".to_owned())
            }
            Request::Latency => Ok(Reply::Latency(plugin.latency())),
            Request::OpenWindow(title) => plugin
                .open_window(&title, &self.screens)
                .map(|()| Reply::Done),
            Request::CloseWindow => {
                plugin.close_window();
                Ok(Reply::Done)
            }
            Request::List { .. } | Request::Load { .. } | Request::Shutdown => {
                Err("the request was handled before".to_owned())
            }
        }
    }
}

fn send(control: &mut Channel, reply: &Reply) {
    match control.send(reply, Deadline::after(SEND_LIMIT)) {
        Ok(()) => {}
        Err(ChannelError::NotSent(error)) => {
            let reason = failed(&format!("the answer cannot be sent: {error}"));
            if control.send(&reason, Deadline::after(SEND_LIMIT)).is_err() {
                end_now();
            }
        }
        Err(_) => end_now(),
    }
}
