//! The values that the host's main thread sends to its audio thread, in
//! groups, and the answer to each group (ADR 41). Both threads are in the
//! host's process, so nothing here is shared with the app.
//!
//! The main thread writes item `n`, counted from 0, into slot `n % SLOTS` and
//! then stores `n + 1` in `written`. The audio thread reads it and then stores
//! `n + 1` in `read`. Each side stores its own counter with `Release` and loads
//! the other's with `Acquire`, so a slot is never read while it is written,
//! nor written while it is read. The counters wrap. The audio thread stores
//! the answer with `Release` once the plugin has the values, so the main
//! thread that loads it with `Acquire` never answers early.

#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU64, Ordering};

/// The items that can wait for the audio thread. The main thread sends a
/// larger group in parts.
pub const SLOTS: usize = if cfg!(loom) { 2 } else { 1024 };

/// The first word of an end, which no identifier of a parameter has.
const END: u64 = 1 << 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Item {
    Value {
        id: u32,
        value: f64,
    },
    /// The end of the group `number`, after all of its values.
    End {
        number: u64,
    },
}

impl Item {
    fn to_words(self) -> [u64; 2] {
        match self {
            Self::Value { id, value } => [id.into(), value.to_bits()],
            Self::End { number } => [END, number],
        }
    }

    fn from_words([first, second]: [u64; 2]) -> Self {
        match u32::try_from(first) {
            Ok(id) => Self::Value {
                id,
                value: f64::from_bits(second),
            },
            Err(_) => Self::End { number: second },
        }
    }
}

/// Whether the plugin used all of the values of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Used,
    /// The call that had them failed, so the plugin may have used only some.
    Failed,
}

struct Shared {
    slots: [[AtomicU64; 2]; SLOTS],
    written: AtomicU64,
    read: AtomicU64,
    /// The number of the last group that was answered, twice, plus 1 if the
    /// plugin used it.
    answered: AtomicU64,
}

impl Shared {
    fn slot(&self, item: u64) -> &[AtomicU64; 2] {
        &self.slots[(item % SLOTS as u64) as usize]
    }
}

/// The main thread's end.
pub struct Sender {
    shared: Arc<Shared>,
    written: u64,
}

/// The audio thread's end.
pub struct Receiver {
    shared: Arc<Shared>,
    read: u64,
}

/// A queue with nothing in it, whose counters start at `start`.
fn starting_at(start: u64) -> (Sender, Receiver) {
    let shared = Arc::new(Shared {
        slots: std::array::from_fn(|_| [AtomicU64::new(0), AtomicU64::new(0)]),
        written: AtomicU64::new(start),
        read: AtomicU64::new(start),
        answered: AtomicU64::new(0),
    });
    let sender = Sender {
        shared: shared.clone(),
        written: start,
    };
    let receiver = Receiver {
        shared,
        read: start,
    };
    (sender, receiver)
}

/// A queue with nothing in it and no answer.
pub fn channel() -> (Sender, Receiver) {
    starting_at(0)
}

impl Sender {
    /// Writes `item` after the others, or gives it back if every slot holds
    /// one that was not read.
    pub fn push(&mut self, item: Item) -> Result<(), Item> {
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

    /// The number of the last group that was answered, and its answer, or
    /// `None` before the first one.
    pub fn answer(&self) -> Option<(u64, Answer)> {
        let answered = self.shared.answered.load(Ordering::Acquire);
        let answer = match answered & 1 {
            1 => Answer::Used,
            _ => Answer::Failed,
        };
        (answered > 0).then_some((answered >> 1, answer))
    }
}

impl Receiver {
    /// The next item, or `None` if there is none.
    pub fn pop(&mut self) -> Option<Item> {
        let written = self.shared.written.load(Ordering::Acquire);
        if written == self.read {
            return None;
        }
        let slot = self.shared.slot(self.read);
        let item = Item::from_words(slot.each_ref().map(|word| word.load(Ordering::Relaxed)));
        self.read = self.read.wrapping_add(1);
        self.shared.read.store(self.read, Ordering::Release);
        Some(item)
    }

    /// Answers the group `number`, which is never 0, once the plugin has had
    /// its values.
    pub fn answer(&self, number: u64, answer: Answer) {
        let used = u64::from(answer == Answer::Used);
        self.shared
            .answered
            .store((number << 1) + used, Ordering::Release);
    }
}

/// The helpers are closures in the tests, since cargo-mutants would mutate
/// functions of their own.
#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_gives_the_item_back_and_takes_it_once_one_is_read() {
        let value = |id: u32| Item::Value {
            id,
            value: f64::from(id) + 0.5,
        };
        let (mut sender, mut receiver) = channel();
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

    #[test]
    fn every_item_keeps_its_bits() {
        let (mut sender, mut receiver) = channel();
        let items = [
            Item::Value {
                id: u32::MAX,
                value: -0.0,
            },
            Item::Value {
                id: 0,
                value: f64::MAX,
            },
            Item::End { number: 0 },
            Item::End { number: u64::MAX },
        ];
        for item in items {
            sender.push(item).unwrap();
            let popped = receiver.pop().unwrap();
            assert_eq!(popped, item);
            if let (Item::Value { value: a, .. }, Item::Value { value: b, .. }) = (popped, item) {
                assert_eq!(a.to_bits(), b.to_bits());
            }
        }
    }

    #[test]
    fn the_last_answer_is_given_with_its_number() {
        let (sender, receiver) = channel();
        assert_eq!(sender.answer(), None);
        receiver.answer(1, Answer::Failed);
        assert_eq!(sender.answer(), Some((1, Answer::Failed)));
        receiver.answer(2, Answer::Used);
        assert_eq!(sender.answer(), Some((2, Answer::Used)));
        let last = u64::MAX >> 1;
        receiver.answer(last, Answer::Failed);
        assert_eq!(sender.answer(), Some((last, Answer::Failed)));
    }
}
