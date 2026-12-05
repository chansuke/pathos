//! The memory that the app shares with one host. It has no name that another
//! process could open: the host gets it by inheriting its file descriptor.
//! Each host gets new memory, so an old host cannot reach that of a new one.

use std::io;
use std::ops::Deref;
use std::os::fd::{AsFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::Arc;

use rustix::fs::{fstat, ftruncate};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};

use crate::ring::Ring;

#[cfg(target_os = "linux")]
#[path = "memory/linux.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "memory/macos.rs"]
mod system;

/// The size of the memory. It is a multiple of the largest page of any
/// system, since macOS rounds the size that it reports up to whole pages.
pub const SIZE: usize = size_of::<Ring>().next_multiple_of(1 << 16);

/// The shared memory, mapped. Clones are of the same mapping, and dropping
/// the last one unmaps it, so do not drop that one on an audio thread.
#[derive(Clone)]
pub struct SharedRing(Arc<Mapping>);

struct Mapping(NonNull<Ring>);

// SAFETY: the mapping belongs to no thread, and it is reached only as a
// `Ring`, which holds only atomics.
unsafe impl Send for Mapping {}
// SAFETY: as for `Send`.
unsafe impl Sync for Mapping {}

impl SharedRing {
    /// Makes new memory that holds an empty ring, and maps it. The file
    /// descriptor is for the host and closes when the app starts another
    /// program.
    pub fn create() -> io::Result<(Self, OwnedFd)> {
        let file = system::create()?;
        ftruncate(&file, SIZE as u64)?;
        system::fix_size(&file)?;
        Ok((Self::map(&file)?, file))
    }

    /// Maps memory that another process made, if it has the right size.
    pub fn map(file: impl AsFd) -> io::Result<Self> {
        if u64::try_from(fstat(&file)?.st_size) != Ok(SIZE as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the shared memory does not have the expected size",
            ));
        }
        // SAFETY: the system chooses an address that is not in use, so this
        // changes no memory that exists.
        let start = unsafe {
            mmap(
                ptr::null_mut(),
                SIZE,
                ProtFlags::READ.union(ProtFlags::WRITE),
                MapFlags::SHARED,
                file,
                0,
            )
        }?;
        let Some(start) = NonNull::new(start.cast()) else {
            return Err(io::Error::other("the shared memory is mapped at zero"));
        };
        let shared = Self(Arc::new(Mapping(start)));
        // The first use of a page takes time that an audio thread lacks.
        shared.touch_pages();
        Ok(shared)
    }
}

impl Deref for SharedRing {
    type Target = Ring;

    fn deref(&self) -> &Ring {
        // SAFETY: the mapping lives as long as `self`, is aligned to a page,
        // which is more than a ring needs, and is at least as large as a ring.
        // The size was checked and cannot shrink (see `system::fix_size`). A
        // ring holds only atomics, for which every value is valid, so the
        // other process may write to it at any time.
        unsafe { self.0.0.as_ref() }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `map` made this mapping with this size, and this was its
        // last owner, so no reference to it is left. It fails only for an
        // address or a size that is not valid, and these are.
        let _ = unsafe { munmap(self.0.as_ptr().cast(), SIZE) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::{Before, Receiver, Sender, Taken};

    #[test]
    fn two_mappings_of_the_same_memory_share_one_ring() {
        let (app, file) = SharedRing::create().unwrap();
        let mut host = Receiver::new(SharedRing::map(&file).unwrap(), 2);
        drop(file);
        let mut sender = Sender::new(app);
        let sent = sender.send(2, &[], None, Before::default()).unwrap();
        let block = host.receive().unwrap().unwrap();
        block.finish(Some([&[0.1, 0.2], &[0.3, 0.4]]));
        let mut out = [[0.0; 2]; 2];
        assert_eq!(sender.take(&sent, &mut out), Taken::Sound);
        assert_eq!(out, [[0.1, 0.3], [0.2, 0.4]]);
    }

    #[test]
    fn new_memory_is_not_shared_with_older_memory() {
        let (old, _) = SharedRing::create().unwrap();
        let (new, _) = SharedRing::create().unwrap();
        let mut sender = Sender::new(old);
        sender.send(1, &[], None, Before::default()).unwrap();
        assert!(Receiver::new(new, 1).receive().unwrap().is_none());
    }

    #[test]
    fn the_size_of_the_memory_cannot_change() {
        let (_app, file) = SharedRing::create().unwrap();
        assert!(ftruncate(&file, 0).is_err());
        assert!(ftruncate(&file, 2 * SIZE as u64).is_err());
        assert!(SharedRing::map(&file).is_ok());
    }

    #[test]
    fn memory_of_another_size_is_not_mapped() {
        let file = system::create().unwrap();
        ftruncate(&file, SIZE as u64 / 2).unwrap();
        assert!(SharedRing::map(&file).is_err());
    }
}
