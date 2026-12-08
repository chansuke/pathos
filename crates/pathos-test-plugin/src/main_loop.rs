//! What a test asks of the main loop of the host: timers, files and, on
//! macOS, the main queue. The plugin starts each check on its main thread
//! when a parameter is set in a flush there, counts each call, and keeps
//! each thing that the host did wrong in [`MISTAKES`](crate::MISTAKES). It
//! says that its state changed once a check is done, so that the test can
//! wait for that.

use std::collections::{HashMap, HashSet};
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use clack_extensions::posix_fd::{FdFlags, HostPosixFd, PluginPosixFdImpl};
use clack_extensions::state::HostState;
use clack_extensions::timer::{HostTimer, PluginTimerImpl, TimerId};

use crate::{MainThread, hang};

/// A call on another thread than the plugin's main thread.
pub const MISTAKE_THREAD: u32 = 1 << 0;
/// A timer that is not registered was called.
pub const MISTAKE_TIMER: u32 = 1 << 1;
/// A timer got the identifier of another one.
pub const MISTAKE_IDENTIFIER: u32 = 1 << 2;
/// A registration that CLAP lets a host refuse was taken, or the other way.
pub const MISTAKE_REGISTRATION: u32 = 1 << 3;
/// A file that is not registered, or whose number was registered again, was
/// told of an event.
pub const MISTAKE_FILE: u32 = 1 << 4;
/// A file was told of other events than it has.
pub const MISTAKE_EVENTS: u32 = 1 << 5;
/// The host closed a file of the plugin.
pub const MISTAKE_CLOSED: u32 = 1 << 6;
/// The host does not support timers or files.
pub const MISTAKE_SUPPORT: u32 = 1 << 7;
/// Two timers that were due at once were not called in the order of their
/// registration.
pub const MISTAKE_ORDER: u32 = 1 << 8;

/// How often what the plugin put on the main queue ran on the main thread.
/// The work there cannot borrow the plugin, so this is the process's.
pub static MAIN_QUEUE_RUNS: AtomicU32 = AtomicU32::new(0);
static MAIN_QUEUE_MISTAKES: AtomicU32 = AtomicU32::new(0);

/// The counts of a plugin.
#[derive(Default)]
pub struct Counts {
    pub timer_calls: AtomicU32,
    pub file_calls: AtomicU32,
    mistakes: AtomicU32,
    /// 1 once the check of files has registered a number again.
    pub reused: AtomicU32,
}

impl Counts {
    pub fn mistakes(&self) -> u32 {
        self.mistakes.load(Ordering::Relaxed) | MAIN_QUEUE_MISTAKES.load(Ordering::Relaxed)
    }

    pub(crate) fn mistake(&self, mistake: u32) {
        self.mistakes.fetch_or(mistake, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// Called first, it removes itself and [`Role::Second`] and adds a
    /// [`Role::Replacement`].
    First,
    Second,
    /// It asks for a period that is too short, and ends the check of timers
    /// after its third call.
    Replacement,
    /// It says when it was first called, while a file is always ready.
    Busy,
    Hang,
    /// It ends the check of the main queue once the work there has run.
    #[cfg(target_os = "macos")]
    MainQueue,
}

/// The check of files. Each step happens in a call of the host, and the
/// host's look at the files after one finds what the next one needs.
struct FileCheck {
    /// A pipe whose writer is watched, and is always ready, until the last
    /// step.
    writer: Option<(PipeReader, PipeWriter)>,
    writes: u32,
    /// A pipe whose reader is watched. It gets a byte, and then its numbers
    /// are closed and taken by the second pipe.
    first: Option<(PipeReader, PipeWriter)>,
    first_reader: RawFd,
    /// The pipe whose reader has the number of the first reader.
    second: Option<(PipeReader, PipeWriter)>,
    second_written: bool,
    /// The number of the second reader, which is closed while it is
    /// registered, and whether the host has told of it.
    closed: Option<(RawFd, bool)>,
}

#[derive(Default)]
pub struct Checks {
    timers: HashMap<u32, Role>,
    identifiers: HashSet<u32>,
    replacement_calls: u32,
    files: Option<FileCheck>,
    busy: Option<(PipeReader, PipeWriter)>,
    busy_told: bool,
}

/// The thread that runs this. `std::thread::current` would leave a
/// destructor for the thread in this library, which a host can unload
/// before the thread ends.
pub fn this_thread() -> usize {
    // SAFETY: pthread_self has no requirement, and always succeeds.
    unsafe { libc::pthread_self() as usize }
}

/// Lets time pass, so that two timers are due when the host next looks.
#[expect(
    clippy::disallowed_methods,
    reason = "the check needs its timers to be late, and nothing signals that time has passed"
)]
fn wait(time: Duration) {
    std::thread::sleep(time);
}

impl MainThread<'_> {
    pub(crate) fn counts(&self) -> &Counts {
        &self.shared.counts
    }

    pub(crate) fn check_thread(&self) {
        if this_thread() != self.shared.main {
            self.counts().mistake(MISTAKE_THREAD);
        }
    }

    pub(crate) fn changed(&self) {
        if let Some(state) = self.host.shared().get_extension::<HostState>() {
            state.mark_dirty(&self.host);
        }
    }

    fn register_timer(&self, checks: &mut Checks, period: u32, role: Role) {
        let Some(timers) = self.host.shared().get_extension::<HostTimer>() else {
            self.counts().mistake(MISTAKE_SUPPORT);
            return;
        };
        match timers.register_timer(&self.host, period) {
            Ok(TimerId(id)) => {
                if !checks.identifiers.insert(id) {
                    self.counts().mistake(MISTAKE_IDENTIFIER);
                }
                checks.timers.insert(id, role);
            }
            Err(_) => self.counts().mistake(MISTAKE_REGISTRATION),
        }
    }

    /// Unregisters the timer, which the host must take once and only once.
    fn unregister_timer(&self, checks: &mut Checks, id: u32) {
        let Some(timers) = self.host.shared().get_extension::<HostTimer>() else {
            return;
        };
        checks.timers.remove(&id);
        let once = timers.unregister_timer(&self.host, TimerId(id)).is_ok();
        let twice = timers.unregister_timer(&self.host, TimerId(id)).is_ok();
        if !once || twice {
            self.counts().mistake(MISTAKE_REGISTRATION);
        }
    }

    fn timer_with(&self, checks: &Checks, role: Role) -> Option<u32> {
        let mut timers = checks.timers.iter();
        timers.find(|(_, r)| **r == role).map(|(id, _)| *id)
    }

    /// Starts what `value` of [`TIMERS`](crate::TIMERS) asks for.
    pub fn start_timers(&self, value: f64) {
        let mut checks = self.checks.borrow_mut();
        if value == crate::TIMERS_CHECK {
            // At 30 Hz, both due at once when the host next looks.
            self.register_timer(&mut checks, 33, Role::First);
            self.register_timer(&mut checks, 33, Role::Second);
            wait(Duration::from_millis(50));
        } else if value == crate::TIMERS_HANG {
            self.register_timer(&mut checks, 16, Role::Hang);
        }
    }

    /// Watches a pipe that is always ready for a write, and starts a timer
    /// that says when it is first called.
    pub fn start_busy(&self) {
        let mut checks = self.checks.borrow_mut();
        let Some(files) = self.host.shared().get_extension::<HostPosixFd>() else {
            self.counts().mistake(MISTAKE_SUPPORT);
            return;
        };
        let Ok((reader, writer)) = std::io::pipe() else {
            return;
        };
        if files
            .register_fd(&self.host, writer.as_raw_fd(), FdFlags::WRITE)
            .is_err()
        {
            self.counts().mistake(MISTAKE_REGISTRATION);
        }
        checks.busy = Some((reader, writer));
        self.register_timer(&mut checks, 16, Role::Busy);
    }

    /// Puts work on the main queue from another thread, and starts a timer
    /// that ends the check once it has run. Only macOS has a main queue.
    pub fn start_main_queue(&self) {
        #[cfg(target_os = "macos")]
        {
            let main = self.shared.main;
            let puts = std::thread::spawn(move || {
                dispatch2::DispatchQueue::main().exec_async(move || {
                    if this_thread() == main {
                        MAIN_QUEUE_RUNS.fetch_add(1, Ordering::Relaxed);
                    } else {
                        MAIN_QUEUE_MISTAKES.fetch_or(MISTAKE_THREAD, Ordering::Relaxed);
                    }
                });
            });
            if puts.join().is_err() {
                self.counts().mistake(MISTAKE_SUPPORT);
            }
            let mut checks = self.checks.borrow_mut();
            self.register_timer(&mut checks, 33, Role::MainQueue);
        }
    }

    /// Registers a pipe for each kind of event, after numbers that the host
    /// must refuse.
    pub fn start_files(&self) {
        let Some(files) = self.host.shared().get_extension::<HostPosixFd>() else {
            self.counts().mistake(MISTAKE_SUPPORT);
            return;
        };
        let (Ok(writer), Ok(first)) = (std::io::pipe(), std::io::pipe()) else {
            return;
        };
        let register = |fd, flags| files.register_fd(&self.host, fd, flags).is_ok();
        let taken = [
            register(-1, FdFlags::READ),
            // Above any limit of open numbers.
            register(RawFd::MAX, FdFlags::READ),
            register(writer.1.as_raw_fd(), FdFlags::WRITE),
            register(writer.1.as_raw_fd(), FdFlags::READ),
            register(first.0.as_raw_fd(), FdFlags::READ),
        ];
        if taken != [false, false, true, false, true] {
            self.counts().mistake(MISTAKE_REGISTRATION);
        }
        self.checks.borrow_mut().files = Some(FileCheck {
            writer: Some(writer),
            writes: 0,
            first_reader: first.0.as_raw_fd(),
            first: Some(first),
            second: None,
            second_written: false,
            closed: None,
        });
    }

    fn unregister_file(&self, fd: RawFd) {
        let Some(files) = self.host.shared().get_extension::<HostPosixFd>() else {
            return;
        };
        let once = files.unregister_fd(&self.host, fd).is_ok();
        let twice = files.unregister_fd(&self.host, fd).is_ok();
        if !once || twice {
            self.counts().mistake(MISTAKE_REGISTRATION);
        }
    }

    /// The watched writer is ready again. Returns whether it was its call.
    fn writer(&self, check: &mut FileCheck, fd: RawFd, flags: FdFlags) -> bool {
        let Some((_, writer)) = &mut check.writer else {
            return false;
        };
        if fd != writer.as_raw_fd() {
            return false;
        }
        if flags != FdFlags::WRITE {
            self.counts().mistake(MISTAKE_EVENTS);
        }
        check.writes += 1;
        match check.writes {
            // The first reader then has a byte.
            1 => {
                if let Some((_, first)) = &mut check.first {
                    let _ = first.write_all(&[1]);
                }
            }
            // The look that found this found the byte too, after it. Its
            // number is closed and taken by a new pipe before the host tells
            // the old one of the byte, which it must not.
            2 => {
                self.unregister_file(check.first_reader);
                check.first = None;
                let Ok((reader, second)) = std::io::pipe() else {
                    return true;
                };
                let reused = reader.as_raw_fd() == check.first_reader;
                self.counts().reused.store(reused.into(), Ordering::Relaxed);
                if let Some(files) = self.host.shared().get_extension::<HostPosixFd>()
                    && files
                        .register_fd(&self.host, reader.as_raw_fd(), FdFlags::READ)
                        .is_err()
                {
                    self.counts().mistake(MISTAKE_REGISTRATION);
                }
                check.second = Some((reader, second));
            }
            // Now the new reader gets a byte, and the writer is let go. The
            // host must not have closed it.
            _ => {
                if let Some((_, second)) = &mut check.second {
                    let _ = second.write_all(&[1]);
                    check.second_written = true;
                }
                self.unregister_file(fd);
                if writer.write_all(&[1]).is_err() {
                    self.counts().mistake(MISTAKE_CLOSED);
                }
                check.writer = None;
            }
        }
        true
    }

    /// The second reader has its byte. It is closed while it is registered,
    /// which the host finds when it is next woken.
    fn second_reader(&self, check: &mut FileCheck, fd: RawFd, flags: FdFlags) -> bool {
        let Some((reader, _)) = &mut check.second else {
            return false;
        };
        if fd != reader.as_raw_fd() {
            return false;
        }
        if !check.second_written {
            self.counts().mistake(MISTAKE_FILE);
            return true;
        }
        if flags != FdFlags::READ {
            self.counts().mistake(MISTAKE_EVENTS);
        }
        let _ = reader.read_exact(&mut [0]);
        check.closed = Some((fd, false));
        check.second = None;
        self.host.shared().request_callback();
        true
    }
}

impl PluginTimerImpl for MainThread<'_> {
    fn on_timer(&self, TimerId(id): TimerId) {
        self.check_thread();
        self.counts().timer_calls.fetch_add(1, Ordering::Relaxed);
        let mut checks = self.checks.borrow_mut();
        let Some(role) = checks.timers.get(&id).copied() else {
            self.counts().mistake(MISTAKE_TIMER);
            return;
        };
        match role {
            Role::First => {
                if let Some(second) = self.timer_with(&checks, Role::Second) {
                    self.unregister_timer(&mut checks, second);
                }
                self.unregister_timer(&mut checks, id);
                self.register_timer(&mut checks, 1, Role::Replacement);
            }
            Role::Second => self.counts().mistake(MISTAKE_ORDER),
            Role::Replacement => {
                checks.replacement_calls += 1;
                if checks.replacement_calls == 3 {
                    self.unregister_timer(&mut checks, id);
                    self.changed();
                }
            }
            Role::Busy => {
                if !checks.busy_told {
                    checks.busy_told = true;
                    self.changed();
                }
            }
            Role::Hang => hang(),
            #[cfg(target_os = "macos")]
            Role::MainQueue => {
                if MAIN_QUEUE_RUNS.load(Ordering::Relaxed) > 0 {
                    self.unregister_timer(&mut checks, id);
                    self.changed();
                }
            }
        }
    }
}

impl PluginPosixFdImpl for MainThread<'_> {
    fn on_fd(&self, fd: RawFd, flags: FdFlags) {
        self.check_thread();
        // The window's connection is a file of the plugin too.
        if self.window_file(fd) {
            return;
        }
        self.counts().file_calls.fetch_add(1, Ordering::Relaxed);
        let mut checks = self.checks.borrow_mut();
        if let Some((_, writer)) = &checks.busy
            && writer.as_raw_fd() == fd
        {
            if flags != FdFlags::WRITE {
                self.counts().mistake(MISTAKE_EVENTS);
            }
            return;
        }
        let Some(check) = &mut checks.files else {
            self.counts().mistake(MISTAKE_FILE);
            return;
        };
        if self.writer(check, fd, flags) || self.second_reader(check, fd, flags) {
            return;
        }
        match &mut check.closed {
            Some((closed, told)) if *closed == fd && !*told => {
                if flags != FdFlags::ERROR {
                    self.counts().mistake(MISTAKE_EVENTS);
                }
                *told = true;
                self.changed();
            }
            _ => self.counts().mistake(MISTAKE_FILE),
        }
    }
}
