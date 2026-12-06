//! The queue of values from the host's main thread to its audio thread, and
//! the answer to a group, on weak memory. The loom tests run every
//! interleaving of the two threads (ADR 17, ADR 41):
//! `RUSTFLAGS="--cfg loom" cargo test -p pathos-plugin-ipc --release`.

#![cfg(loom)]

use loom::sync::Arc;
use loom::sync::atomic::{AtomicU64, Ordering};
use loom::thread;

use pathos_plugin_ipc::values::{Answer, Item, Receiver, SLOTS, Sender, channel};

/// A value whose two words both name it, so that a torn one is seen.
fn value(id: u32) -> Item {
    Item::Value {
        id,
        value: f64::from(id) + 0.5,
    }
}

/// Pushes `item`, and waits while the queue is full.
fn push(sender: &mut Sender, item: Item) {
    while sender.push(item).is_err() {
        thread::yield_now();
    }
}

/// The next item, once there is one.
fn pop(receiver: &mut Receiver) -> Item {
    loop {
        if let Some(item) = receiver.pop() {
            return item;
        }
        thread::yield_now();
    }
}

/// Three items cross two slots: none is torn, lost, seen twice or out of
/// order, and both ends are free again afterwards.
#[test]
fn items_cross_whole_and_in_order_and_free_their_slots() {
    loom::model(|| {
        let (mut sender, mut receiver) = channel();
        let main = thread::spawn(move || {
            for id in 1..=3 {
                push(&mut sender, value(id));
            }
            sender
        });
        for id in 1..=3 {
            assert_eq!(pop(&mut receiver), value(id));
        }
        let mut sender = main.join().unwrap();
        assert_eq!(receiver.pop(), None);
        for id in 0..SLOTS as u32 {
            assert_eq!(sender.push(value(id)), Ok(()));
        }
        assert_eq!(sender.push(value(9)), Err(value(9)));
    });
}

/// The audio thread takes a group that does not fit into the queue at once,
/// gives the plugin its values and answers it. The main thread that sees the
/// answer also sees what the plugin has.
#[test]
fn a_group_is_answered_only_once_the_plugin_has_its_values() {
    loom::model(|| {
        let (mut sender, mut receiver) = channel();
        let plugin = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let has = plugin.clone();
        let audio = thread::spawn(move || {
            let mut batch = Vec::new();
            loop {
                match pop(&mut receiver) {
                    Item::Value { id, value } => batch.push((id, value)),
                    Item::End { number } => {
                        for (id, value) in batch {
                            has[id as usize].store(value.to_bits(), Ordering::Relaxed);
                        }
                        receiver.answer(number, Answer::Used);
                        return;
                    }
                }
            }
        });
        for item in [value(0), value(1), Item::End { number: 1 }] {
            push(&mut sender, item);
        }
        while sender.answer().is_none() {
            thread::yield_now();
        }
        assert_eq!(sender.answer(), Some((1, Answer::Used)));
        let values = plugin
            .each_ref()
            .map(|it| f64::from_bits(it.load(Ordering::Relaxed)));
        assert_eq!(values, [0.5, 1.5], "the answer came before the values");
        audio.join().unwrap();
    });
}
