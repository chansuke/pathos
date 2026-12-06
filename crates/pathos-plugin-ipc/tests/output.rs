//! The queue of the plugin's outputs from the host's audio thread to its main
//! thread, and the flag of a loss, on weak memory. The loom tests run every
//! interleaving of the two threads (ADR 17, ADR 41):
//! `RUSTFLAGS="--cfg loom" cargo test -p pathos-plugin-ipc --release`.

#![cfg(loom)]

use loom::thread;

use pathos_plugin_ipc::output::{Output, channel};
use pathos_plugin_ipc::values::{self, Answer};

/// The audio thread writes four outputs into two slots in a block, and then
/// answers the group of values of the block. The main thread takes outputs
/// and losses until it has the answer, as the host does before it says
/// `Done`. It sees the loss by then, and in its place: after every output
/// before it and before every output after it.
#[test]
fn a_loss_is_seen_in_its_place_and_before_the_answer() {
    loom::model(|| {
        let (mut sender, mut receiver) = channel();
        let (answers, answerer) = values::channel();
        let audio = thread::spawn(move || {
            for id in 1..=4 {
                sender.push(Output::Begin(id));
            }
            answerer.answer(1, Answer::Used);
        });
        // `None` is a loss.
        let mut seen = Vec::new();
        loop {
            let answered = answers.answer().is_some();
            receiver.take(|output| seen.push(output));
            if answered {
                break;
            }
            thread::yield_now();
        }
        audio.join().unwrap();
        // The last output seen, and whether a loss was seen after it.
        let (mut last, mut lost) = (0, false);
        for entry in &seen {
            match entry {
                None => lost = true,
                Some(Output::Begin(id)) => {
                    assert!(*id == last + 1 || *id > last && lost, "{seen:?}");
                    (last, lost) = (*id, false);
                }
                Some(other) => panic!("{other:?} was not written"),
            }
        }
        assert!(
            last == 4 || lost,
            "{seen:?}: the loss was not seen after the outputs before it"
        );
    });
}
