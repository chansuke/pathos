//! The ring checked against the invariants of `tla/PluginBlocks.tla`, on weak
//! memory. The loom tests run every interleaving of the app's audio thread
//! and the host within their bound (ADR 17, ADR 41):
//! `RUSTFLAGS="--cfg loom" cargo test -p pathos-plugin-ipc --release`.

#![cfg(loom)]
#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::ops::Deref;

use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

use pathos_plugin_ipc::block::{Event, EventKind, Transport};
use pathos_plugin_ipc::ring::{Before, NotSent, Player, Receiver, Ring, SLOTS, Sender, Taken};

#[derive(Clone)]
struct Shared(Arc<Box<Ring>>);

impl Deref for Shared {
    type Target = Ring;

    fn deref(&self) -> &Ring {
        &self.0
    }
}

fn ring() -> Shared {
    Shared(Arc::new(Ring::on_heap()))
}

/// A wake-up pipe that holds one byte. A byte written to a full pipe is lost.
#[derive(Clone)]
struct Pipe(Arc<(Mutex<bool>, Condvar)>);

impl Pipe {
    fn new() -> Self {
        Self(Arc::new((Mutex::new(false), Condvar::new())))
    }

    fn wake(&self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_one();
    }

    fn wait(&self) {
        let mut full = self.0.0.lock().unwrap();
        while !*full {
            full = self.0.1.wait(full).unwrap();
        }
        *full = false;
    }
}

/// Names the block by its number, so that a stale or torn one is seen.
fn named(block: u32) -> Event {
    Event {
        frame: 0,
        kind: EventKind::Parameter {
            id: block,
            value: f64::from(block),
        },
    }
}

/// Does the next block with its own name as the samples. Returns the name
/// and what came before its events.
fn answer(host: &mut Receiver<Shared>) -> Option<(u32, Before)> {
    let block = host.receive().unwrap()?;
    let before = block.before();
    let EventKind::Parameter { id, value } = block.events()[0].kind else {
        panic!("another event than the one that was sent");
    };
    assert_eq!(value, f64::from(id), "a torn request");
    block.finish(Some([&[id as f32], &[-(id as f32)]]));
    Some((id, before))
}

/// The host does every block it is sent, even when the byte that announced
/// one was lost; loom reports a deadlock otherwise. Requests are whole and in
/// order, and what the app plays is the block that is due. The third block
/// uses the slot of the first again.
#[test]
fn every_block_is_done_and_only_the_one_that_is_due_is_played() {
    loom::model(|| {
        let (ring, pipe) = (ring(), Pipe::new());
        let mut player = Player::new(ring.clone());
        let host_pipe = pipe.clone();
        // The app tells the host how many blocks there are at the end.
        let total = Arc::new(Mutex::new(None));
        let host_total = total.clone();
        let host = thread::spawn(move || {
            let mut host = Receiver::new(ring, 1);
            let mut done = Vec::new();
            while *host_total.lock().unwrap() != Some(done.len()) {
                host_pipe.wait();
                while let Some(block) = answer(&mut host) {
                    done.push(block);
                }
            }
            done
        });
        let mut sent = Vec::new();
        let mut previous = None;
        let mut lost = false;
        for block in 1..=SLOTS as u32 + 1 {
            let mut out = [[9.0; 2]];
            let result = player.exchange(&[named(block)], false, &mut out);
            match (result.taken, previous) {
                (Taken::Sound, Some(due)) => {
                    assert_eq!(out, [[due as f32, -(due as f32)]], "another block");
                }
                (Taken::Late, Some(_)) | (Taken::Nothing, None) => assert_eq!(out, [[0.0; 2]]),
                other => panic!("{other:?}"),
            }
            previous = match result.sent {
                Ok(()) => {
                    let before = Before {
                        stop_notes: lost,
                        reset: false,
                    };
                    sent.push((block, before));
                    lost = false;
                    if block <= SLOTS as u32 {
                        pipe.wake();
                    }
                    Some(block)
                }
                Err(error) => {
                    assert_eq!(error, NotSent::Full);
                    lost = true;
                    None
                }
            };
        }
        *total.lock().unwrap() = Some(sent.len());
        pipe.wake();
        assert_eq!(host.join().unwrap(), sent);
    });
}

/// A result from before a seek is not played, and the reset reaches the host.
#[test]
fn a_seek_resets_the_plugin_and_drops_the_result() {
    loom::model(|| {
        let ring = ring();
        let mut player = Player::new(ring.clone());
        let host = thread::spawn(move || {
            let mut host = Receiver::new(ring, 1);
            let done: Vec<_> = (0..2).filter_map(|_| answer(&mut host)).collect();
            (host, done)
        });
        let mut out = [[9.0; 2]];
        player.exchange(&[named(1)], false, &mut out);
        let seek = player.exchange(&[named(2)], true, &mut out);
        assert_eq!((seek.taken, seek.sent), (Taken::Nothing, Ok(())));
        assert_eq!(out, [[0.0; 2]]);
        let (mut host, mut done) = host.join().unwrap();
        while let Some(block) = answer(&mut host) {
            done.push(block);
        }
        let reset = Before {
            stop_notes: false,
            reset: true,
        };
        assert_eq!(done, [(1, Before::default()), (2, reset)]);
    });
}

/// A transport arrives whole with its own block, also in a slot that held
/// another one, and a block without one does not get an old one.
#[test]
fn a_transport_arrives_with_its_own_block() {
    loom::model(|| {
        let ring = ring();
        let mut sender = Sender::new(ring.clone());
        // Blocks 1 and 3 use one slot. Block 2 has no transport.
        let song = |block: u32| {
            let number = f64::from(block);
            (block != 2).then_some(Transport {
                beats: number,
                seconds: number,
                tempo: number,
                playing: true,
            })
        };
        let host = thread::spawn(move || {
            let mut host = Receiver::new(ring, 1);
            for _ in 0..2 {
                do_with_song(&mut host, song);
            }
            host
        });
        for block in 1..=SLOTS as u32 {
            let sent = sender.send(1, &[named(block)], song(block), Before::default());
            sent.unwrap();
        }
        let last = SLOTS as u32 + 1;
        let sent = sender.send(1, &[named(last)], song(last), Before::default());
        let mut host = host.join().unwrap();
        if let Err(error) = sent {
            assert_eq!(error, NotSent::Full);
        }
        while do_with_song(&mut host, song) {}
    });
}

/// Does the next block, if there is one, and checks its transport.
fn do_with_song(host: &mut Receiver<Shared>, song: impl Fn(u32) -> Option<Transport>) -> bool {
    let Some(block) = host.receive().unwrap() else {
        return false;
    };
    let EventKind::Parameter { id, .. } = block.events()[0].kind else {
        panic!("another event than the one that was sent");
    };
    assert_eq!(block.transport(), song(id), "block {id}");
    block.finish(Some([&[0.0], &[0.0]]));
    true
}
