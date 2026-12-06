//! The file descriptors that a plugin registers with CLAP's
//! `posix-fd-support`, and what the main thread tells it of them. The plugin
//! owns each one: the host never closes, reads or writes it, and forgets it
//! once the plugin unregisters it.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::time::Duration;

use clack_extensions::posix_fd::FdFlags;

/// The most file descriptors that one plugin has registered at once.
pub const MOST: usize = 1024;

/// One registration. A number that is registered again, after it was
/// unregistered, has another generation, so that what was found for the old
/// one is not told to the new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watched {
    pub fd: RawFd,
    pub flags: FdFlags,
    pub generation: u64,
}

/// The registrations at one time, and a number that changes with each change
/// of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Watching {
    pub version: u64,
    pub list: Vec<Watched>,
}

/// The registrations, in their order.
#[derive(Debug, Default)]
pub struct Files {
    watching: Watching,
    generations: u64,
}

impl Files {
    /// Registers `fd` if it is a number that `is_open`, is not registered yet,
    /// and the plugin has fewer than [`MOST`]. Returns whether it did.
    pub fn register(&mut self, fd: RawFd, flags: FdFlags, is_open: bool) -> bool {
        let list = &self.watching.list;
        if fd < 0 || !is_open || list.len() >= MOST || list.iter().any(|w| w.fd == fd) {
            return false;
        }
        self.generations += 1;
        let generation = self.generations;
        self.changed().push(Watched {
            fd,
            flags,
            generation,
        });
        true
    }

    /// Changes the events that the plugin is told of. Returns whether `fd`
    /// was registered.
    pub fn modify(&mut self, fd: RawFd, flags: FdFlags) -> bool {
        let Some(index) = self.watching.list.iter().position(|w| w.fd == fd) else {
            return false;
        };
        self.changed()[index].flags = flags;
        true
    }

    /// Returns whether `fd` was registered.
    pub fn unregister(&mut self, fd: RawFd) -> bool {
        let Some(index) = self.watching.list.iter().position(|w| w.fd == fd) else {
            return false;
        };
        self.changed().remove(index);
        true
    }

    /// Forgets a registration whose number was closed, unless it is another
    /// registration of the number by now.
    pub fn forget(&mut self, watched: Watched) {
        let same = |w: &Watched| (w.fd, w.generation) == (watched.fd, watched.generation);
        if let Some(index) = self.watching.list.iter().position(same) {
            self.changed().remove(index);
        }
    }

    /// The events that the plugin currently asks for, if `watched` is still
    /// the registration of its number.
    pub fn current(&self, watched: Watched) -> Option<FdFlags> {
        let same = |w: &&Watched| (w.fd, w.generation) == (watched.fd, watched.generation);
        self.watching.list.iter().find(same).map(|w| w.flags)
    }

    pub fn watching(&self) -> &Watching {
        &self.watching
    }

    fn changed(&mut self) -> &mut Vec<Watched> {
        self.watching.version += 1;
        &mut self.watching.list
    }
}

/// Whether `fd` is an open number in this process.
pub fn is_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only reads the flags of the number, and fails with
    // EBADF if it is not open.
    unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
}

/// What poll(2) is asked to look for, for the events that the plugin asks
/// for. It reports errors and hang-ups always.
fn interest(flags: FdFlags) -> libc::c_short {
    let mut events = 0;
    if flags.contains(FdFlags::READ) {
        events |= libc::POLLIN;
    }
    if flags.contains(FdFlags::WRITE) {
        events |= libc::POLLOUT;
    }
    events
}

/// What the plugin is told of what poll(2) found, for the events that it
/// currently asks for. An error, a hang-up or a number that is not open is an
/// error, also if it was not asked for, since poll(2) reports it whatever it
/// was asked. After a hang-up, a read gives the end of the file, so it is
/// also a read if one was asked for.
pub fn told(found: libc::c_short, flags: FdFlags) -> FdFlags {
    let mut told = FdFlags::empty();
    let readable = libc::POLLIN | libc::POLLPRI | libc::POLLHUP;
    if flags.contains(FdFlags::READ) && found & readable != 0 {
        told |= FdFlags::READ;
    }
    if flags.contains(FdFlags::WRITE) && found & libc::POLLOUT != 0 {
        told |= FdFlags::WRITE;
    }
    if found & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        told |= FdFlags::ERROR;
    }
    told
}

/// Whether what poll(2) found means that the number is not open.
pub fn is_closed(found: libc::c_short) -> bool {
    found & libc::POLLNVAL != 0
}

/// What one look found: whether `wake` has bytes, and each registration
/// with something to tell, in their order, with what poll(2) found.
#[derive(Debug, Default)]
pub struct Found {
    pub woken: bool,
    pub ready: Vec<(Watched, libc::c_short)>,
}

/// Waits until `wake` has bytes or closes, `display` has bytes, one of
/// `watched` has an event, or `limit` passes. `None` waits without a limit.
/// A signal ends the wait early, with nothing found. The host reads the
/// display after each wait anyway, so what it found there is not returned.
pub fn poll(
    wake: BorrowedFd<'_>,
    display: Option<BorrowedFd<'_>>,
    watched: &[Watched],
    limit: Option<Duration>,
) -> io::Result<Found> {
    let pollfd = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let mut fds = Vec::with_capacity(2 + watched.len());
    fds.push(pollfd(wake.as_raw_fd(), libc::POLLIN));
    let display = display.map(|display| pollfd(display.as_raw_fd(), libc::POLLIN));
    fds.extend(display);
    let first = fds.len();
    fds.extend(watched.iter().map(|w| pollfd(w.fd, interest(w.flags))));
    // Rounded up, so that a timer is due when the wait ends.
    let timeout = limit.map_or(-1, |limit| {
        let ms = limit.as_nanos().div_ceil(1_000_000);
        libc::c_int::try_from(ms).unwrap_or(libc::c_int::MAX)
    });
    let count = libc::nfds_t::try_from(fds.len()).map_err(io::Error::other)?;
    // SAFETY: `fds` holds `count` valid entries, which poll(2) only reads
    // and writes the found events into. A number that is not open is not
    // used; poll(2) reports it as POLLNVAL.
    if unsafe { libc::poll(fds.as_mut_ptr(), count, timeout) } < 0 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::Interrupted => Ok(Found::default()),
            _ => Err(error),
        };
    }
    let woken = fds[0].revents != 0;
    let found = watched.iter().zip(&fds[first..]);
    let ready = found
        .filter(|(_, fd)| fd.revents != 0)
        .map(|(&w, fd)| (w, fd.revents))
        .collect();
    Ok(Found { woken, ready })
}

#[cfg(test)]
mod tests {
    use std::io::{PipeReader, PipeWriter, Write};
    use std::os::fd::AsFd;

    use super::*;

    fn pipe() -> (PipeReader, PipeWriter) {
        io::pipe().unwrap()
    }

    fn now(wake: &PipeReader, watched: &[Watched]) -> Found {
        poll(wake.as_fd(), None, watched, Some(Duration::ZERO)).unwrap()
    }

    /// Above any limit of open numbers.
    const NEVER_OPEN: RawFd = RawFd::MAX;

    const READ: FdFlags = FdFlags::READ;
    const WRITE: FdFlags = FdFlags::WRITE;
    const ERROR: FdFlags = FdFlags::ERROR;

    #[test]
    fn only_open_numbers_that_are_not_registered_are_registered() {
        let (reader, writer) = pipe();
        let (read, write) = (reader.as_raw_fd(), writer.as_raw_fd());
        assert!(is_open(read));
        let mut files = Files::default();
        assert!(!files.register(-1, READ, true), "not a number");
        assert!(!files.register(read, READ, false), "not open");
        assert!(files.register(read, READ, true));
        assert!(!files.register(read, WRITE, true), "registered");
        assert!(files.register(write, FdFlags::empty(), true), "only errors");
        let list = &files.watching().list;
        assert_eq!(list.iter().map(|w| w.fd).collect::<Vec<_>>(), [read, write]);
        assert!(!is_open(NEVER_OPEN));
        assert!(!is_open(-1));
    }

    #[test]
    fn a_plugin_registers_at_most_the_most() {
        let mut files = Files::default();
        let numbers = 100_000..100_000 + MOST as RawFd;
        assert!(numbers.clone().all(|fd| files.register(fd, READ, true)));
        assert!(!files.register(5, READ, true));
        assert!(files.unregister(100_007));
        assert!(files.register(5, READ, true), "room again");
        assert!(!files.register(6, READ, true));
    }

    #[test]
    fn each_change_of_the_registrations_changes_the_version() {
        let mut files = Files::default();
        let mut versions = vec![files.watching().version];
        let mut keep = |files: &Files| versions.push(files.watching().version);
        assert!(files.register(3, READ, true));
        keep(&files);
        assert!(files.modify(3, WRITE));
        keep(&files);
        assert_eq!(files.watching().list[0].flags, WRITE);
        assert!(!files.modify(4, WRITE), "not registered");
        assert!(!files.unregister(4), "not registered");
        assert!(!files.register(3, READ, true));
        let unchanged = files.watching().version;
        assert!(files.unregister(3));
        keep(&files);
        assert!(!files.unregister(3), "only once");
        assert!(files.watching().list.is_empty());
        versions.dedup();
        assert_eq!(versions.len(), 4, "{versions:?}");
        assert!(unchanged < files.watching().version);
    }

    #[test]
    fn a_number_that_is_registered_again_is_another_registration() {
        let mut files = Files::default();
        assert!(files.register(3, READ, true));
        let old = files.watching().list[0];
        assert_eq!(files.current(old), Some(READ));
        assert!(files.unregister(3));
        assert_eq!(files.current(old), None);
        assert!(files.register(3, READ | WRITE, true));
        let new = files.watching().list[0];
        assert_ne!(new.generation, old.generation);
        assert_eq!(files.current(old), None, "the old one is not told");
        assert_eq!(files.current(new), Some(READ | WRITE));
        files.forget(old);
        assert_eq!(files.current(new), Some(READ | WRITE), "not the new one");
        files.forget(new);
        assert_eq!(files.current(new), None);
        assert!(files.watching().list.is_empty());
    }

    #[test]
    fn the_plugin_is_told_what_it_asks_for_and_every_error() {
        let all = READ | WRITE | ERROR;
        let cases = [
            (libc::POLLIN, READ, READ),
            (libc::POLLIN, WRITE, FdFlags::empty()),
            (libc::POLLPRI, READ, READ),
            (libc::POLLOUT, WRITE, WRITE),
            (libc::POLLOUT, READ, FdFlags::empty()),
            (libc::POLLIN | libc::POLLOUT, all, READ | WRITE),
            (libc::POLLERR, FdFlags::empty(), ERROR),
            (libc::POLLERR | libc::POLLOUT, WRITE, WRITE | ERROR),
            (libc::POLLHUP, READ, READ | ERROR),
            (libc::POLLHUP, WRITE, ERROR),
            (libc::POLLNVAL, all, ERROR),
            (0, all, FdFlags::empty()),
        ];
        for (found, asked, expected) in cases {
            assert_eq!(told(found, asked), expected, "{found:#x} {asked:?}");
        }
        assert!(is_closed(libc::POLLNVAL));
        assert!(!is_closed(libc::POLLHUP | libc::POLLERR | libc::POLLIN));
    }

    #[test]
    fn a_look_finds_the_wake_up_and_the_files_with_events_in_their_order() {
        let (wake, waker) = pipe();
        let (reader, mut writer) = pipe();
        let (idle, _idle_writer) = pipe();
        let mut files = Files::default();
        for (fd, flags) in [
            (writer.as_raw_fd(), WRITE),
            (idle.as_raw_fd(), READ),
            (reader.as_raw_fd(), READ),
        ] {
            assert!(files.register(fd, flags, is_open(fd)));
        }
        let list = files.watching().list.clone();
        let found = now(&wake, &list);
        assert!(!found.woken);
        assert_eq!(found.ready, [(list[0], libc::POLLOUT)], "always writable");
        writer.write_all(&[1]).unwrap();
        (&waker).write_all(&[1]).unwrap();
        let found = now(&wake, &list);
        assert!(found.woken);
        let ready: Vec<_> = found.ready.iter().map(|(w, _)| w.fd).collect();
        assert_eq!(ready, [writer.as_raw_fd(), reader.as_raw_fd()]);
        drop(writer);
        let found = now(&wake, &list[1..]);
        let (watched, events) = found.ready[0];
        assert_eq!(watched, list[2]);
        assert_eq!(told(events, READ), READ | ERROR, "{events:#x}: hung up");
    }

    /// The tests that run beside it open and close numbers, so a closed one
    /// could be open again; this one never is.
    #[test]
    fn a_look_finds_a_number_that_is_not_open() {
        let (wake, _waker) = pipe();
        let (reader, _writer) = pipe();
        let mut files = Files::default();
        assert!(files.register(reader.as_raw_fd(), READ, true));
        assert!(files.register(NEVER_OPEN, READ, true));
        let list = files.watching().list.clone();
        let found = now(&wake, &list);
        assert_eq!(found.ready.len(), 1);
        assert_eq!(found.ready[0].0, list[1]);
        assert!(is_closed(found.ready[0].1));
    }

    #[test]
    fn a_look_waits_until_its_limit_or_a_wake_up() {
        let (wake, waker) = pipe();
        let start = crate::main_loop::now();
        let limit = Duration::from_millis(30);
        let found = poll(wake.as_fd(), None, &[], Some(limit)).unwrap();
        assert!(!found.woken);
        assert!(start.elapsed() >= limit);
        let wakes = std::thread::spawn(move || (&waker).write_all(&[1]).unwrap());
        let found = poll(wake.as_fd(), None, &[], None).unwrap();
        assert!(found.woken);
        wakes.join().unwrap();
    }

    /// Bytes of the display end the wait, and the files after it are still
    /// those that are found.
    #[test]
    fn bytes_of_the_display_end_a_look() {
        let (wake, _waker) = pipe();
        let (display, mut sends) = pipe();
        let (reader, mut writer) = pipe();
        let watched = [Watched {
            fd: reader.as_raw_fd(),
            flags: READ,
            generation: 1,
        }];
        let look = |limit| poll(wake.as_fd(), Some(display.as_fd()), &watched, limit);
        assert!(look(Some(Duration::ZERO)).unwrap().ready.is_empty());
        let wakes = std::thread::spawn(move || sends.write_all(&[1]).unwrap());
        let found = look(None).unwrap();
        assert!(!found.woken && found.ready.is_empty());
        wakes.join().unwrap();
        writer.write_all(&[1]).unwrap();
        let found = look(None).unwrap();
        assert_eq!(found.ready, [(watched[0], libc::POLLIN)]);
    }
}
