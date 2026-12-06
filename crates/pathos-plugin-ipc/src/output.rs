//! What the plugin reports on the host's audio thread about its parameters,
//! for the host's main thread, through a [`queue`](crate::queue) (ADR 41).
//!
//! An output that does not fit is lost, and so is every one after it until
//! the main thread has taken the loss, so the plugin's change is never lost
//! unseen. The audio thread stores the flag of a loss with `Release`, and the
//! main thread loads it with `Acquire` before it takes the outputs that wait.
//! It thus has every output from before the loss, and none from after it,
//! and gives the loss after those. The audio thread stores the answer to a
//! group of values with `Release` after any loss in its block, so a main
//! thread that has the answer and then takes the outputs also has the loss.

#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::sync::atomic::{AtomicBool, Ordering};

use crate::queue::{self, Words};

/// An output event of the plugin about one of its parameters. The audio
/// thread copies only these; the main thread knows the parameters and checks
/// them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Output {
    /// The start of a gesture on the parameter.
    Begin(u32),
    End(u32),
    /// A value of the parameter for every note and channel. `record` is
    /// false if CLAP's flag `DONT_RECORD` is set, as it is when no user
    /// changed it.
    Value {
        id: u32,
        value: f64,
        record: bool,
    },
}

impl Words for Output {
    /// The kind is in the high half of the first word, under the identifier.
    fn to_words(self) -> [u64; 2] {
        let (kind, id, value) = match self {
            Self::Begin(id) => (0, id, 0.0),
            Self::End(id) => (1, id, 0.0),
            Self::Value { id, value, record } => (2 + u64::from(!record), id, value),
        };
        [(kind << 32) + u64::from(id), value.to_bits()]
    }

    fn from_words([first, second]: [u64; 2]) -> Self {
        let id = first as u32;
        match first >> 32 {
            0 => Self::Begin(id),
            1 => Self::End(id),
            kind => Self::Value {
                id,
                value: f64::from_bits(second),
                record: kind == 2,
            },
        }
    }
}

/// The audio thread's end.
pub struct Sender {
    queue: queue::Sender<Output>,
    lost: Arc<AtomicBool>,
}

/// The main thread's end.
pub struct Receiver {
    queue: queue::Receiver<Output>,
    lost: Arc<AtomicBool>,
}

/// A queue with nothing in it and nothing lost.
pub fn channel() -> (Sender, Receiver) {
    let (sender, receiver) = queue::starting_at(0);
    let lost = Arc::new(AtomicBool::new(false));
    let sender = Sender {
        queue: sender,
        lost: lost.clone(),
    };
    let receiver = Receiver {
        queue: receiver,
        lost,
    };
    (sender, receiver)
}

impl Sender {
    /// Writes `output` after the others, unless it does not fit or an
    /// output was lost and the main thread has not taken it yet. Then it is
    /// lost too. Returns whether it was written.
    pub fn push(&mut self, output: Output) -> bool {
        let written = !self.lost.load(Ordering::Relaxed) && self.queue.push(output).is_ok();
        if !written {
            self.lost.store(true, Ordering::Release);
        }
        written
    }
}

impl Receiver {
    /// Gives `each` the outputs that wait, in order, and then `None` if one
    /// was lost after them.
    pub fn take(&mut self, mut each: impl FnMut(Option<Output>)) {
        let lost = self.lost.load(Ordering::Acquire);
        while let Some(output) = self.queue.pop() {
            each(Some(output));
        }
        if lost {
            self.lost.store(false, Ordering::Relaxed);
            each(None);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::queue::SLOTS;

    #[test]
    fn every_output_keeps_its_kind_and_bits() {
        let (mut sender, mut receiver) = channel();
        let outputs = [
            Output::Begin(0),
            Output::Begin(u32::MAX),
            Output::End(u32::MAX),
            Output::End(7),
            Output::Value {
                id: u32::MAX,
                value: -0.0,
                record: true,
            },
            Output::Value {
                id: 1,
                value: f64::MAX,
                record: false,
            },
        ];
        for output in outputs {
            assert!(sender.push(output));
        }
        let mut taken = Vec::new();
        receiver.take(|output| taken.push(output));
        assert_eq!(taken, outputs.map(Some));
        for (taken, output) in taken.into_iter().zip(outputs) {
            if let (Some(Output::Value { value: a, .. }), Output::Value { value: b, .. }) =
                (taken, output)
            {
                assert_eq!(a.to_bits(), b.to_bits());
            }
        }
        receiver.take(|output| panic!("{output:?} was taken twice"));
    }

    /// The output that does not fit is lost, and so is every one after it
    /// until the loss is taken, also once there is room again. The loss comes
    /// after the outputs before it.
    #[test]
    fn nothing_is_written_after_a_loss_until_it_is_taken() {
        let begin = |id: u32| Output::Begin(id);
        let (mut sender, mut receiver) = channel();
        for id in 0..SLOTS as u32 {
            assert!(sender.push(begin(id)));
        }
        assert!(!sender.push(begin(9999)));
        let mut taken = Vec::new();
        receiver.take(|output| {
            if output == Some(begin(0)) {
                assert!(
                    !sender.push(begin(10_000)),
                    "written with room after a loss"
                );
            }
            taken.push(output);
        });
        let before = (0..SLOTS as u32).map(|id| Some(begin(id)));
        assert_eq!(taken, before.chain([None]).collect::<Vec<_>>());
        assert!(sender.push(begin(11)));
        let mut after = Vec::new();
        receiver.take(|output| after.push(output));
        assert_eq!(after, [Some(begin(11))]);
    }
}
