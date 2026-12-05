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

/// The song of a block, also named by its number.
fn song(block: u32) -> Transport {
    let number = f64::from(block);
    Transport {
        beats: number,
        seconds: number,
        tempo: number,
        playing: block % 2 == 1,
    }
}

/// The events of a block: its song, and then its name.
fn request(block: u32) -> [Event; 2] {
    let song = Event {
        frame: 0,
        kind: EventKind::Song(song(block)),
    };
    [song, named(block)]
}

/// Does the next block with its own name as the samples. Returns the name
/// and what came before its events. The block has its song as its transport
/// and its events.
fn answer(host: &mut Receiver<Shared>) -> Option<(u32, Before)> {
    let block = host.receive().unwrap()?;
    let before = block.before();
    let Some(EventKind::Parameter { id, value }) = block.events().last().map(|event| event.kind)
    else {
        panic!("another event than the one that was sent");
    };
    assert_eq!(value, f64::from(id), "a torn request");
    assert_eq!(block.events(), request(id), "a torn or stale song");
    assert_eq!(block.transport(), Some(song(id)));
    block.finish(Some([&[id as f32], &[-(id as f32)]]));
    Some((id, before))
}

/// The host does every block it is sent, even when the byte that announced
/// one was lost; loom reports a deadlock otherwise. Requests are whole and in
/// order, and what the app plays is the block that is due. The third block
/// uses the slot of the first again, with a song of its own.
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
            let result = player.exchange(&request(block), Some(song(block)), false, &mut out);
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
/// The block of the seek finds the ring full unless the host has done the
/// first block. Then the next block that is sent resets the plugin, and it
/// stops the notes, since those of the lost block are lost.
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
        for block in 1..=SLOTS as u32 {
            player.exchange(&request(block), Some(song(block)), false, &mut out);
        }
        let seek = SLOTS as u32 + 1;
        let sought = player.exchange(&request(seek), Some(song(seek)), true, &mut out);
        assert_eq!(sought.taken, Taken::Nothing);
        assert_eq!(out, [[0.0; 2]]);
        let (mut host, mut done) = host.join().unwrap();
        let mut answer_all = |host: &mut Receiver<Shared>| {
            while let Some(block) = answer(host) {
                done.push(block);
            }
        };
        answer_all(&mut host);
        let next = seek + 1;
        let after = player.exchange(&request(next), Some(song(next)), false, &mut out);
        assert_eq!(after.sent, Ok(()));
        answer_all(&mut host);
        let mut expected: Vec<_> = (1..=SLOTS as u32)
            .map(|block| (block, Before::default()))
            .collect();
        let reset = Before {
            stop_notes: false,
            reset: true,
        };
        match sought.sent {
            Ok(()) => expected.extend([(seek, reset), (next, Before::default())]),
            Err(NotSent::Full) => expected.push((
                next,
                Before {
                    stop_notes: true,
                    ..reset
                },
            )),
            Err(error) => panic!("{error:?}"),
        }
        assert_eq!(done, expected);
    });
}

/// A transport and a song arrive whole with their own block, also in a slot
/// that held another one, and a block without them does not get old ones.
#[test]
fn a_transport_arrives_with_its_own_block() {
    loom::model(|| {
        let ring = ring();
        let mut sender = Sender::new(ring.clone());
        // Blocks 1 and 3 use one slot. Block 1 has a song in its events,
        // and block 2 has neither a song nor a transport.
        let transport = |block: u32| (block != 2).then_some(song(block));
        let events = |block: u32| -> Vec<Event> {
            if block == 1 {
                request(block).to_vec()
            } else {
                vec![named(block)]
            }
        };
        let host = thread::spawn(move || {
            let mut host = Receiver::new(ring, 1);
            for _ in 0..2 {
                do_with_song(&mut host, transport, events);
            }
            host
        });
        for block in 1..=SLOTS as u32 {
            let sent = sender.send(1, &events(block), transport(block), Before::default());
            sent.unwrap();
        }
        let last = SLOTS as u32 + 1;
        let sent = sender.send(1, &events(last), transport(last), Before::default());
        let mut host = host.join().unwrap();
        if let Err(error) = sent {
            assert_eq!(error, NotSent::Full);
        }
        while do_with_song(&mut host, transport, events) {}
    });
}

/// Does the next block, if there is one, and checks its transport and its
/// events.
fn do_with_song(
    host: &mut Receiver<Shared>,
    transport: impl Fn(u32) -> Option<Transport>,
    events: impl Fn(u32) -> Vec<Event>,
) -> bool {
    let Some(block) = host.receive().unwrap() else {
        return false;
    };
    let Some(EventKind::Parameter { id, .. }) = block.events().last().map(|event| event.kind)
    else {
        panic!("another event than the one that was sent");
    };
    assert_eq!(block.transport(), transport(id), "block {id}");
    assert_eq!(block.events(), events(id), "block {id}");
    block.finish(Some([&[0.0], &[0.0]]));
    true
}
