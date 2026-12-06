//! Waiting for another process, on threads that may wait: deadlines,
//! cancellation, and the pipes with which the processes wake each other.

use std::io::{self, PipeReader, PipeWriter, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, read, retry_on_intr};

/// The most bytes that are taken from a pipe at once.
const DRAIN: usize = 64;

/// A moment after which to stop waiting.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    /// The moment after `limit`, which is at most an hour.
    pub fn after(limit: Duration) -> Self {
        Self(now() + limit.min(Duration::from_secs(3600)))
    }

    /// The earlier of the two moments.
    pub(crate) fn earlier(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }

    /// Whether the moment has passed. A loop that can go on without a wait
    /// must ask this, since the other process can always have something
    /// ready.
    pub fn has_passed(self) -> bool {
        self.left().is_zero()
    }

    fn left(self) -> Duration {
        self.0.saturating_duration_since(now())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wait can end early and go on, so only the clock says how much of its limit is left"
)]
pub(crate) fn now() -> Instant {
    Instant::now()
}

/// The most time that one look at a host counts. A sleep of the system or a
/// delay of the thread that looks then cannot alone count as a hang.
pub const MOST_PER_LOOK: Duration = Duration::from_millis(200);

/// The time between two looks at a host, each at most [`MOST_PER_LOOK`].
#[derive(Debug)]
pub(crate) struct Stopwatch(pub(crate) Instant);

impl Stopwatch {
    pub(crate) fn start() -> Self {
        Self(now())
    }

    /// The time since the last lap, or since the start.
    pub(crate) fn lap(&mut self) -> Duration {
        self.lap_at(now())
    }

    fn lap_at(&mut self, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.0);
        self.0 = now;
        elapsed.min(MOST_PER_LOOK)
    }
}

/// Waits until one of `files` is ready for its flags or is closed, and
/// returns which one is, the first before the others. Returns `None` at the
/// deadline.
pub(crate) fn wait<const N: usize>(
    files: [(BorrowedFd<'_>, PollFlags); N],
    deadline: Deadline,
) -> io::Result<Option<usize>> {
    let mut files = files.map(|(file, flags)| PollFd::from_borrowed_fd(file, flags));
    loop {
        let timeout = Timespec::try_from(deadline.left()).map_err(io::Error::other)?;
        match poll(&mut files, Some(&timeout)) {
            Ok(0) => return Ok(None),
            Err(Errno::INTR) => {}
            Ok(_) => return Ok(files.iter().position(|file| !file.revents().is_empty())),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Makes reads or writes of `file` return at once. This applies to every
/// process that has the same end of a pipe or socket.
pub(crate) fn set_nonblocking(file: impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(&file)?;
    Ok(fcntl_setfl(&file, flags.union(OFlags::NONBLOCK))?)
}

/// The end of a pipe that wakes a thread of another process.
#[derive(Debug)]
pub struct Waker(PipeWriter);

impl Waker {
    /// Wakes the other thread, with one system call that does not wait. It
    /// fails without harm when the pipe is full: the bytes in it have not
    /// been read, so the other thread will read them, and it looks for work
    /// after it has read, not before.
    pub fn wake(&self) {
        let _ = (&self.0).write(&[1]);
    }
}

impl From<OwnedFd> for Waker {
    fn from(file: OwnedFd) -> Self {
        Self(file.into())
    }
}

impl AsFd for Waker {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// The end of a pipe on which a thread is woken.
#[derive(Debug)]
pub struct Sleeper(PipeReader);

impl Sleeper {
    /// Waits for a byte, and takes the bytes there are. Look for work after
    /// this. Returns `false` when every waker is closed.
    pub fn sleep(&self) -> io::Result<bool> {
        let count = retry_on_intr(|| read(&self.0, &mut [0; DRAIN]))?;
        Ok(count > 0)
    }
}

impl From<OwnedFd> for Sleeper {
    fn from(file: OwnedFd) -> Self {
        Self(file.into())
    }
}

impl AsFd for Sleeper {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A pipe whose waker never waits. Both ends close when the process starts
/// another program.
pub fn pipe() -> io::Result<(Sleeper, Waker)> {
    let (reader, writer) = io::pipe()?;
    set_nonblocking(&writer)?;
    Ok((Sleeper(reader), Waker(writer)))
}

/// Cancels a wait from any thread, for good. Clones cancel the same wait.
#[derive(Clone, Debug)]
pub struct Cancel(Arc<(Sleeper, Waker)>);

impl Cancel {
    pub fn new() -> io::Result<Self> {
        Ok(Self(Arc::new(pipe()?)))
    }

    /// The byte is never read, so each later wait is cancelled too.
    pub fn cancel(&self) {
        self.0.1.wake();
    }

    /// Whether it was cancelled. Work that can go on without a wait must ask
    /// this, as with [`Deadline::has_passed`].
    pub fn is_cancelled(&self) -> io::Result<bool> {
        let now = Deadline::after(Duration::ZERO);
        Ok(wait([(self.as_fd(), PollFlags::IN)], now)?.is_some())
    }
}

impl AsFd for Cancel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.0.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    fn readable<const N: usize>(files: [BorrowedFd<'_>; N], limit: Duration) -> Option<usize> {
        let files = files.map(|file| (file, PollFlags::IN));
        match wait(files, Deadline::after(limit)) {
            Ok(ready) => ready,
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn a_wait_ends_at_its_deadline_and_not_before() {
        let (sleeper, _waker) = pipe().unwrap();
        let started = now();
        let limit = Duration::from_millis(20);
        assert_eq!(readable([sleeper.as_fd()], limit), None);
        assert!(started.elapsed() >= limit);
        assert_eq!(readable([sleeper.as_fd()], Duration::ZERO), None);
    }

    /// A sleep waits without a deadline, so the test gives up on it at its
    /// own deadline instead.
    #[test]
    fn a_waker_wakes_a_thread_that_sleeps() {
        let (sleeper, waker) = pipe().unwrap();
        let (wakes, woke) = mpsc::channel();
        thread::spawn(move || wakes.send(sleeper.sleep().unwrap()));
        waker.wake();
        assert_eq!(woke.recv_timeout(LONG), Ok(true));
    }

    #[test]
    fn a_full_pipe_neither_blocks_the_waker_nor_loses_the_wake_up() {
        let (sleeper, waker) = pipe().unwrap();
        // More bytes than a pipe holds on any system.
        for _ in 0..200_000 {
            waker.wake();
        }
        assert_eq!(readable([sleeper.as_fd()], Duration::ZERO), Some(0));
        assert!(sleeper.sleep().unwrap());
        assert_eq!(readable([sleeper.as_fd()], Duration::ZERO), Some(0));
    }

    #[test]
    fn a_closed_waker_ends_the_sleep() {
        let (sleeper, waker) = pipe().unwrap();
        drop(waker);
        assert_eq!(readable([sleeper.as_fd()], LONG), Some(0));
        assert!(!sleeper.sleep().unwrap());
    }

    #[test]
    fn a_lap_is_the_time_since_the_last_one_up_to_its_limit() {
        let start = now();
        let mut stopwatch = Stopwatch(start);
        let ms = Duration::from_millis;
        assert_eq!(stopwatch.lap_at(start + ms(50)), ms(50));
        assert_eq!(stopwatch.lap_at(start + ms(50)), Duration::ZERO);
        let late = start + ms(50) + Duration::from_secs(3600);
        assert_eq!(stopwatch.lap_at(late), MOST_PER_LOOK, "a sleep of an hour");
        assert_eq!(stopwatch.lap_at(late + MOST_PER_LOOK), MOST_PER_LOOK);
        assert_eq!(stopwatch.lap_at(late + ms(399)), ms(199));
    }

    #[test]
    fn a_cancelled_wait_stays_cancelled() {
        let (sleeper, _waker) = pipe().unwrap();
        let cancel = Cancel::new().unwrap();
        let files = || [cancel.as_fd(), sleeper.as_fd()];
        assert_eq!(readable(files(), Duration::ZERO), None);
        assert!(!cancel.is_cancelled().unwrap());
        let other = cancel.clone();
        let cancels = thread::spawn(move || other.cancel());
        assert_eq!(readable(files(), LONG), Some(0));
        cancels.join().unwrap();
        assert_eq!(readable(files(), LONG), Some(0));
        assert!(cancel.is_cancelled().unwrap());
        assert!(cancel.is_cancelled().unwrap(), "asking does not change it");
    }
}
