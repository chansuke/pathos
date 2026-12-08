//! Shared memory on Linux: a memfd, which never has a name that can be opened.

use std::io;
use std::os::fd::OwnedFd;

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};

pub fn create() -> io::Result<OwnedFd> {
    let flags = MemfdFlags::CLOEXEC.union(MemfdFlags::ALLOW_SEALING);
    Ok(memfd_create("pathos-plugin", flags)?)
}

/// Stops either process from changing the size. Otherwise the host could
/// shrink the memory, and the app would crash when it touches what is gone.
pub fn fix_size(file: &OwnedFd) -> io::Result<()> {
    let seals = SealFlags::SHRINK
        .union(SealFlags::GROW)
        .union(SealFlags::SEAL);
    Ok(fcntl_add_seals(file, seals)?)
}
