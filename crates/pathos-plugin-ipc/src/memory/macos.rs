//! Shared memory on macOS: an object whose name is removed as soon as it is
//! made.

use std::io;
use std::os::fd::OwnedFd;
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};

use rustix::fs::Mode;
use rustix::io::Errno;
use rustix::shm;

/// How many names that are taken are tried before giving up.
const ATTEMPTS: u32 = 64;

/// `EXCL` makes sure that the object is new, whoever else uses the name, and
/// only this user can open it before its name is gone.
pub fn create() -> io::Result<OwnedFd> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    for _ in 0..ATTEMPTS {
        // macOS allows 31 bytes for a name.
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("/pathos-{:x}-{number:x}", process::id());
        let flags = shm::OFlags::CREATE
            .union(shm::OFlags::EXCL)
            .union(shm::OFlags::RDWR);
        match shm::open(name.as_str(), flags, Mode::RUSR.union(Mode::WUSR)) {
            Ok(file) => {
                shm::unlink(name.as_str())?;
                return Ok(file);
            }
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(Errno::EXIST.into())
}

/// macOS sets the size of a shared memory object only once, so it is fixed
/// already. The tests of `memory` check this.
pub fn fix_size(_file: &OwnedFd) -> io::Result<()> {
    Ok(())
}
