//! The states that the snapshots share (ADR 39), as
//! `tla/SnapshotHandoff.tla` specifies them.
//!
//! What a track keeps from one frame to the next is one allocation, shared by
//! every snapshot that contains the track, so an edit leaves its sound. The
//! audio thread reaches it through the snapshot it plays and never clones or
//! drops a reference to it. The UI thread frees a snapshot (ADR 18), and
//! with the last one that refers to a state, the state.

use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
// loom's `Arc` has no `Weak`. Only the UI thread counts the references, so
// there is no interleaving of them to run.
use std::sync::{Arc, Weak};

#[cfg(loom)]
use loom::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};
#[cfg(not(loom))]
use std::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

/// A state that one thread at a time can reach. A thread that finds it taken
/// does not wait. The hand-off lets only the audio thread reach a published
/// state (ADR 18), so it never finds one taken; the cell makes the state safe
/// to use whatever its callers do.
///
/// A state that must not leave its thread cannot be shared:
///
/// ```compile_fail,E0277
/// fn shared<T: Sync>() {}
/// shared::<pathos_playback::state::StateCell<std::rc::Rc<u8>>>();
/// ```
pub struct StateCell<T> {
    taken: AtomicBool,
    state: UnsafeCell<T>,
}

// SAFETY: threads that share the cell reach the state only through a guard,
// and while a guard lives, `taken` stays set and `take` makes no other. So
// the state only moves from one thread to another, for which it is `Send`.
unsafe impl<T: Send> Sync for StateCell<T> {}

impl<T> StateCell<T> {
    pub fn new(state: T) -> Self {
        Self {
            taken: AtomicBool::new(false),
            state: UnsafeCell::new(state),
        }
    }

    /// The state, unless it is taken. It stays taken until the guard is
    /// dropped. The `Acquire` pairs with the `Release` of that drop, so each
    /// guard sees what the one before it wrote.
    pub fn take(&self) -> Option<StateGuard<'_, T>> {
        let taken = self.taken.swap(true, Ordering::Acquire);
        // A guard made in vain would give back what another one holds.
        (!taken).then(|| StateGuard {
            cell: self,
            state: PhantomData,
        })
    }

    /// A pointer to the state. loom checks here that the thread sees every
    /// earlier access.
    fn pointer(&self) -> *mut T {
        #[cfg(loom)]
        return self.state.with_mut(|state| state);
        #[cfg(not(loom))]
        return self.state.get();
    }
}

/// The right to read and write the state of a [`StateCell`]. It gives the
/// state back when it is dropped.
///
/// It stands for a `&mut T`, so threads can share it only if they can share
/// the state:
///
/// ```compile_fail,E0277
/// fn shared<T: Sync>() {}
/// shared::<pathos_playback::state::StateGuard<'_, std::cell::Cell<u8>>>();
/// ```
pub struct StateGuard<'a, T> {
    cell: &'a StateCell<T>,
    state: PhantomData<&'a mut T>,
}

impl<T> Deref for StateGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this is the only guard of the cell, and the cell outlives
        // it. The reference borrows the guard, so no `&mut T` from
        // `deref_mut` lives at the same time.
        unsafe { &*self.cell.pointer() }
    }
}

impl<T> DerefMut for StateGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this is the only guard of the cell, and the cell outlives
        // it. The reference borrows the guard mutably, so it is the only one
        // to the state.
        unsafe { &mut *self.cell.pointer() }
    }
}

impl<T> Drop for StateGuard<'_, T> {
    fn drop(&mut self) {
        // A store would do, but loom lets a later swap in `take` miss a plain
        // store (https://github.com/tokio-rs/loom/issues/254).
        self.cell.taken.swap(false, Ordering::Release);
    }
}

/// The states of the tracks of one project, for the UI thread. It does not
/// keep them alive: they live as long as the snapshots that refer to them.
///
/// A track is known by its place. A project gains tracks at its end and loses
/// them only there, by undo, so a track keeps its place for as long as it
/// exists, and only a track from [`keep`](Self::keep)'s `count` on can become
/// another one.
#[derive(Debug)]
pub struct States<T> {
    tracks: Vec<Weak<StateCell<T>>>,
}

impl<T> Default for States<T> {
    fn default() -> Self {
        Self { tracks: Vec::new() }
    }
}

impl<T> States<T> {
    /// Forgets the states of the tracks after the first `count`. Call it with
    /// the number of tracks after each edit, so that a track that comes back,
    /// or another at its place, gets a new state, even when no snapshot
    /// is made between the two edits. Start from a new value for another
    /// project.
    pub fn keep(&mut self, count: usize) {
        self.tracks.truncate(count);
    }

    /// The state of each of `tracks`, which are all the tracks of the
    /// project: the one that the living snapshots have, or if there is none,
    /// the one that `new` makes. Forgets the states of any further track.
    pub fn of<P>(&mut self, tracks: &[P], new: impl Fn(&P) -> T) -> Vec<Arc<StateCell<T>>> {
        self.tracks.resize_with(tracks.len(), Weak::new);
        let known = self.tracks.iter_mut();
        known
            .zip(tracks)
            .map(|(known, track)| {
                known.upgrade().unwrap_or_else(|| {
                    let state = Arc::new(StateCell::new(new(track)));
                    *known = Arc::downgrade(&state);
                    state
                })
            })
            .collect()
    }
}
