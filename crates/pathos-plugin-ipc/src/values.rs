//! The values that the host's main thread sends to its audio thread, in
//! groups, through a [`queue`](crate::queue), and the answer to each group
//! (ADR 41). The audio thread stores the answer with `Release` once the
//! plugin has the values, so the main thread that loads it with `Acquire`
//! never answers early.

#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU64, Ordering};

pub use crate::queue::SLOTS;
use crate::queue::{self, Words};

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

impl Words for Item {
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

/// The main thread's end.
pub struct Sender {
    queue: queue::Sender<Item>,
    /// The number of the last group that was answered, twice, plus 1 if the
    /// plugin used it.
    answered: Arc<AtomicU64>,
}

/// The audio thread's end.
pub struct Receiver {
    queue: queue::Receiver<Item>,
    answered: Arc<AtomicU64>,
}

/// A queue with nothing in it and no answer.
pub fn channel() -> (Sender, Receiver) {
    let (sender, receiver) = queue::starting_at(0);
    let answered = Arc::new(AtomicU64::new(0));
    let sender = Sender {
        queue: sender,
        answered: answered.clone(),
    };
    let receiver = Receiver {
        queue: receiver,
        answered,
    };
    (sender, receiver)
}

impl Sender {
    /// Writes `item` after the others, or gives it back if every slot holds
    /// one that was not read.
    pub fn push(&mut self, item: Item) -> Result<(), Item> {
        self.queue.push(item)
    }

    /// The number of the last group that was answered, and its answer, or
    /// `None` before the first one.
    pub fn answer(&self) -> Option<(u64, Answer)> {
        let answered = self.answered.load(Ordering::Acquire);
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
        self.queue.pop()
    }

    /// Answers the group `number`, which is never 0, once the plugin has had
    /// its values.
    pub fn answer(&self, number: u64, answer: Answer) {
        let used = u64::from(answer == Answer::Used);
        self.answered.store((number << 1) + used, Ordering::Release);
    }
}

/// The helpers are closures in the tests, since cargo-mutants would mutate
/// functions of their own.
#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn a_group_crosses_the_queue_in_order() {
        let (mut sender, mut receiver) = channel();
        let items = [Item::Value { id: 1, value: 0.5 }, Item::End { number: 2 }];
        for item in items {
            assert_eq!(sender.push(item), Ok(()));
        }
        assert_eq!(receiver.pop(), Some(items[0]));
        assert_eq!(receiver.pop(), Some(items[1]));
        assert_eq!(receiver.pop(), None);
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
