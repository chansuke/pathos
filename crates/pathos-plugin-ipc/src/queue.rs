//! A queue with fixed slots from one thread of the host's process to another
//! (ADR 41). One thread writes and the other reads. Both are in the host's
//! process, so nothing here is shared with the app.
//!
//! The writer writes item `n`, counted from 0, into slot `n % SLOTS` and then
//! stores `n + 1` in `written`. The reader reads it and then stores `n + 1`
//! in `read`. Each side stores its own counter with `Release` and loads the
//! other's with `Acquire`, so a slot is never read while it is written, nor
//! written while it is read. The counters wrap.

use std::marker::PhantomData;

#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU64, Ordering};

/// The items that can wait for the reader.
pub const SLOTS: usize = if cfg!(loom) { 2 } else { 1024 };

/// An item as the two words of a slot.
pub trait Words: Copy {
    fn to_words(self) -> [u64; 2];
    fn from_words(words: [u64; 2]) -> Self;
}

struct Shared {
    slots: [[AtomicU64; 2]; SLOTS],
    written: AtomicU64,
    read: AtomicU64,
}

impl Shared {
    fn slot(&self, item: u64) -> &[AtomicU64; 2] {
        &self.slots[(item % SLOTS as u64) as usize]
    }
}

/// The writer's end.
pub struct Sender<T> {
    shared: Arc<Shared>,
    written: u64,
    items: PhantomData<T>,
}

/// The reader's end.
pub struct Receiver<T> {
    shared: Arc<Shared>,
    read: u64,
    items: PhantomData<T>,
}

/// A queue with nothing in it, whose counters start at `start`.
pub(crate) fn starting_at<T>(start: u64) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        slots: std::array::from_fn(|_| [AtomicU64::new(0), AtomicU64::new(0)]),
        written: AtomicU64::new(start),
        read: AtomicU64::new(start),
    });
    let sender = Sender {
        shared: shared.clone(),
        written: start,
        items: PhantomData,
    };
    let receiver = Receiver {
        shared,
        read: start,
        items: PhantomData,
    };
    (sender, receiver)
}

impl<T: Words> Sender<T> {
    /// Writes `item` after the others, or gives it back if every slot holds
    /// one that was not read.
    pub fn push(&mut self, item: T) -> Result<(), T> {
        let read = self.shared.read.load(Ordering::Acquire);
        if self.written.wrapping_sub(read) == SLOTS as u64 {
            return Err(item);
        }
        let slot = self.shared.slot(self.written);
        for (word, value) in slot.iter().zip(item.to_words()) {
            word.store(value, Ordering::Relaxed);
        }
        self.written = self.written.wrapping_add(1);
        self.shared.written.store(self.written, Ordering::Release);
        Ok(())
    }
}

impl<T: Words> Receiver<T> {
    /// The next item, or `None` if there is none.
    pub fn pop(&mut self) -> Option<T> {
        let written = self.shared.written.load(Ordering::Acquire);
        if written == self.read {
            return None;
        }
        let slot = self.shared.slot(self.read);
        let item = T::from_words(slot.each_ref().map(|word| word.load(Ordering::Relaxed)));
        self.read = self.read.wrapping_add(1);
        self.shared.read.store(self.read, Ordering::Release);
        Some(item)
    }
}

/// The helpers are closures in the tests, since cargo-mutants would mutate
/// functions of their own.
#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::values::Item;

    #[test]
    fn a_full_queue_gives_the_item_back_and_takes_it_once_one_is_read() {
        let value = |id: u32| Item::Value {
            id,
            value: f64::from(id) + 0.5,
        };
        let (mut sender, mut receiver) = starting_at(0);
        assert_eq!(receiver.pop(), None);
        for id in 0..SLOTS as u32 {
            assert_eq!(sender.push(value(id)), Ok(()));
        }
        let end = Item::End { number: 3 };
        assert_eq!(sender.push(end), Err(end));
        assert_eq!(receiver.pop(), Some(value(0)));
        assert_eq!(sender.push(end), Ok(()));
        assert_eq!(sender.push(end), Err(end));
        for id in 1..SLOTS as u32 {
            assert_eq!(receiver.pop(), Some(value(id)));
        }
        assert_eq!(receiver.pop(), Some(end));
        assert_eq!(receiver.pop(), None);
    }

    /// Items are pushed while they fit and then popped, again and again past
    /// the end of the counters: each comes out once, whole and in order.
    #[test]
    fn the_counters_wrap() {
        let value = |id: u32| Item::Value {
            id,
            value: f64::from(id) + 0.5,
        };
        let count = 3 * SLOTS as u32 + 1;
        for start in [u64::MAX - 1, u64::MAX - SLOTS as u64, 7] {
            let (mut sender, mut receiver) = starting_at(start);
            let mut next = 0;
            while next < count {
                let pushed = (next..count).take_while(|&id| sender.push(value(id)).is_ok());
                let pushed: Vec<_> = pushed.map(value).collect();
                assert!(!pushed.is_empty(), "{start}");
                let popped: Vec<_> = std::iter::from_fn(|| receiver.pop()).collect();
                assert_eq!(popped, pushed, "{start}");
                next += pushed.len() as u32;
            }
            assert_eq!(receiver.pop(), None);
        }
    }
}
