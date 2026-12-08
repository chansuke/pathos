//! Where the main thread waits: for a wake-up on its pipe, a file of the
//! plugin, or its next timer. The control thread and every thread of the
//! plugin wake it with one write to the pipe that does not wait.
//!
//! On Linux, it waits in poll(2). On macOS, it waits in the system's run
//! loop, so that what a plugin puts on the main queue or into the run loop
//! of its main thread also runs, and then looks at the files without a wait.

#[cfg(target_os = "macos")]
mod run_loop;

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

use pathos_plugin_ipc::wait::{Sleeper, Waker, pipe};

use crate::files::{self, Found, Watching};

#[expect(
    clippy::disallowed_methods,
    reason = "the timers of a plugin are due at a time, which only the clock says"
)]
pub fn now() -> Instant {
    Instant::now()
}

pub struct MainLoop {
    sleeper: Sleeper,
    #[cfg(target_os = "macos")]
    run_loop: run_loop::RunLoop,
}

impl MainLoop {
    /// The loop, and the end of its pipe that wakes it.
    pub fn new() -> io::Result<(Self, Waker)> {
        let (sleeper, waker) = pipe()?;
        let main_loop = Self {
            #[cfg(target_os = "macos")]
            run_loop: run_loop::RunLoop::new(sleeper.as_fd())?,
            sleeper,
        };
        Ok((main_loop, waker))
    }

    /// Waits until the loop is woken, one of the files in `watching` or the
    /// display of the plugin's `window` has an event, or `limit` passes, and
    /// returns the files with an event. It takes the bytes of a wake-up
    /// before it returns, so the work to look for after it includes all that
    /// came before the bytes. Only Linux has a display to wait for.
    pub fn wait(
        &mut self,
        watching: &Watching,
        window: Option<BorrowedFd<'_>>,
        limit: Option<Duration>,
    ) -> io::Result<Found> {
        #[cfg(target_os = "macos")]
        let limit = {
            self.run_loop.wait(watching, limit);
            Some(Duration::ZERO)
        };
        let found = files::poll(self.sleeper.as_fd(), window, &watching.list, limit)?;
        if found.woken && !self.sleeper.sleep()? {
            return Err(io::Error::other("every waker of the main thread is closed"));
        }
        Ok(found)
    }
}

/// Does one round of the main loop's `work`. On macOS, what AppKit, Core
/// Foundation and the plugin autorelease in it is released at its end: the
/// host never enters NSApplication's `run`, which would drain a pool for each
/// event, and nothing else drains one on the main thread.
#[cfg(target_os = "macos")]
pub fn round<T>(work: impl FnOnce() -> T) -> T {
    objc2::rc::autoreleasepool(|_| work())
}

/// Does one round of the main loop's `work`; only macOS has a pool to drain.
#[cfg(not(target_os = "macos"))]
pub fn round<T>(work: impl FnOnce() -> T) -> T {
    work()
}

/// How long the main thread may wait before the timer `due` next: none if
/// there is work, no limit without a timer.
pub fn limit(busy: bool, due: Option<Instant>, now: Instant) -> Option<Duration> {
    if busy {
        return Some(Duration::ZERO);
    }
    due.map(|due| due.saturating_duration_since(now))
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn the_wait_ends_at_the_next_timer_or_at_once_with_work() {
        let start = now();
        let ms = Duration::from_millis;
        assert_eq!(limit(false, None, start), None);
        assert_eq!(limit(true, None, start), Some(Duration::ZERO));
        assert_eq!(limit(false, Some(start + ms(16)), start), Some(ms(16)));
        assert_eq!(
            limit(true, Some(start + ms(16)), start),
            Some(Duration::ZERO)
        );
        assert_eq!(
            limit(false, Some(start), start + ms(5)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn a_wake_up_ends_the_wait_and_its_bytes_are_taken() {
        let (mut main_loop, waker) = MainLoop::new().unwrap();
        let none = Watching::default();
        let found = main_loop.wait(&none, None, Some(Duration::ZERO)).unwrap();
        assert!(!found.woken);
        for _ in 0..3 {
            waker.wake();
        }
        let found = main_loop.wait(&none, None, None).unwrap();
        assert!(found.woken);
        let found = main_loop.wait(&none, None, Some(Duration::ZERO)).unwrap();
        assert!(!found.woken, "the bytes were taken");
        let wakes = thread::spawn(move || waker.wake());
        assert!(main_loop.wait(&none, None, None).unwrap().woken);
        wakes.join().unwrap();
    }

    #[test]
    fn a_wait_ends_at_its_limit() {
        let (mut main_loop, _waker) = MainLoop::new().unwrap();
        let start = now();
        let limit = Duration::from_millis(30);
        let found = main_loop
            .wait(&Watching::default(), None, Some(limit))
            .unwrap();
        assert!(!found.woken);
        assert!(start.elapsed() >= limit);
    }

    /// The host never enters NSApplication's `run`, which drains a pool for
    /// each event, so each round has its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_a_round_autoreleases_is_released_at_its_end() {
        use objc2::rc::{Retained, Weak};
        use objc2::runtime::NSObject;

        let weak = round(|| {
            let object = NSObject::new();
            let weak = Weak::from_retained(&object);
            let _autoreleased = Retained::autorelease_ptr(object);
            assert!(weak.load().is_some(), "the round's pool keeps it");
            weak
        });
        assert!(weak.load().is_none(), "released at the end of the round");
    }

    #[test]
    fn a_wait_ends_when_a_file_has_an_event() {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        use clack_extensions::posix_fd::FdFlags;

        let (mut main_loop, _waker) = MainLoop::new().unwrap();
        let (reader, mut writer) = io::pipe().unwrap();
        let mut files = files::Files::default();
        let fd = reader.as_raw_fd();
        assert!(files.register(fd, FdFlags::READ, true));
        let watching = files.watching().clone();
        let found = main_loop
            .wait(&watching, None, Some(Duration::ZERO))
            .unwrap();
        assert!(found.ready.is_empty());
        let writes = thread::spawn(move || writer.write_all(&[1]).unwrap());
        let found = main_loop.wait(&watching, None, None).unwrap();
        assert_eq!(found.ready.len(), 1);
        assert_eq!(found.ready[0].0.fd, fd);
        writes.join().unwrap();
    }
}
