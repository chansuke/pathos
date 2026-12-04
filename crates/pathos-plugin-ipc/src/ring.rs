//! The ring of slots that the app's audio thread and the host share, as
//! `tla/PluginBlocks.tla` specifies it (ADR 41).
//!
//! Block `n`, counted from 1, uses slot `n % SLOTS`. The app writes the
//! request and then stores `n` in `sent`. The host writes the result and then
//! stores `n` in `done`. Each store is `Release` and each load of the two
//! words is `Acquire`, so whoever sees `n` also sees what was written before
//! it. Everything else in a slot is read and written with `Relaxed`, since
//! only one side may use it at a time.
//!
//! The other process can write anything at any time. So all shared data is
//! atomic, each side counts the blocks itself, and every value that is read
//! is checked before it is used.

#[cfg(loom)]
use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering};
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use std::array;
use std::ops::Deref;

use crate::block::{EVENT_WORDS, Event, EventKind, Frame, TRANSPORT_WORDS, Transport, are_valid};

/// The number of blocks that can wait for the host.
pub const SLOTS: usize = if cfg!(loom) { 2 } else { 4 };
/// The largest number of frames of a block.
pub const MAX_FRAMES: usize = if cfg!(loom) { 1 } else { 8192 };
/// The largest number of events of a block.
pub const MAX_EVENTS: usize = if cfg!(loom) { 2 } else { 1024 };

const STOP_NOTES: u32 = 1;
const RESET: u32 = 2;
/// The words of the transport are written.
const TRANSPORT: u32 = 4;
/// Every flag that there is.
const FLAGS: u32 = 7;

const PROCESSED: u32 = 1;
const FAILED: u32 = 2;

/// A word with a cache line pair of its own, so that the two processes do
/// not slow each other down.
#[repr(C, align(128))]
struct Sequence(AtomicU64);

#[repr(C)]
struct Slot {
    /// The last block whose request is written. Only the app stores it.
    sent: Sequence,
    /// The last block whose result is written. Only the host stores it.
    done: Sequence,
    flags: AtomicU32,
    frames: AtomicU32,
    event_count: AtomicU32,
    outcome: AtomicU32,
    transport: [AtomicU64; TRANSPORT_WORDS],
    events: [[AtomicU64; EVENT_WORDS]; MAX_EVENTS],
    samples: [[AtomicU32; 2]; MAX_FRAMES],
}

/// What the shared memory holds. All of its fields are atomics, for which
/// every pattern of bits is valid, and memory full of zeros is an empty ring.
#[repr(C)]
pub struct Ring {
    slots: [Slot; SLOTS],
}

impl Ring {
    /// An empty ring in ordinary memory, for tests without a second process.
    pub fn on_heap() -> Box<Self> {
        #[cfg(not(loom))]
        {
            // SAFETY: a ring holds only atomic integers, for which zeros are
            // a valid value.
            unsafe { Box::<Self>::new_zeroed().assume_init() }
        }
        #[cfg(loom)]
        {
            let zero = |_| AtomicU32::new(0);
            Box::new(Self {
                slots: array::from_fn(|_| Slot {
                    sent: Sequence(AtomicU64::new(0)),
                    done: Sequence(AtomicU64::new(0)),
                    flags: zero(0),
                    frames: zero(0),
                    event_count: zero(0),
                    outcome: zero(0),
                    transport: array::from_fn(|_| AtomicU64::new(0)),
                    events: array::from_fn(|_| array::from_fn(|_| AtomicU64::new(0))),
                    samples: array::from_fn(|_| array::from_fn(zero)),
                }),
            })
        }
    }

    /// Writes to every page without changing the ring, so that the system
    /// provides them all.
    #[cfg(not(loom))]
    pub(crate) fn touch_pages(&self) {
        for slot in &self.slots {
            slot.sent.0.fetch_or(0, Ordering::Relaxed);
            for word in slot.events.iter().flatten() {
                word.fetch_or(0, Ordering::Relaxed);
            }
            for sample in slot.samples.iter().flatten() {
                sample.fetch_or(0, Ordering::Relaxed);
            }
        }
    }

    /// The last block that was sent and the last one that was done, for
    /// finding out whether the host hangs. Nothing else relies on them.
    #[cfg(not(loom))]
    pub(crate) fn progress(&self) -> (u64, u64) {
        let last = |word: fn(&Slot) -> &Sequence| {
            let values = self.slots.iter().map(word);
            values.fold(0, |last, word| last.max(word.0.load(Ordering::Relaxed)))
        };
        (last(|slot| &slot.sent), last(|slot| &slot.done))
    }

    fn slot(&self, block: u64) -> &Slot {
        &self.slots[(block % SLOTS as u64) as usize]
    }
}

/// Whether a sequence word has reached a block.
#[derive(PartialEq)]
enum Reached {
    Yes,
    NotYet,
    /// The word is neither this block nor the one before it in the slot.
    Broken,
}

fn reached(word: &Sequence, block: u64) -> Reached {
    let value = word.0.load(Ordering::Acquire);
    if value == block {
        Reached::Yes
    } else if value == block.saturating_sub(SLOTS as u64) {
        Reached::NotYet
    } else {
        Reached::Broken
    }
}

/// Why a block was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotSent {
    /// The host has not done the block that was last sent in the slot.
    Full,
    /// The block has no frames, too many frames or too many events, or an
    /// event or a transport that is not valid, or an event out of order.
    Invalid,
    /// The host wrote a value that the protocol does not allow.
    Broken,
}

/// What was taken for a block. The output is silence unless it is
/// [`Sound`](Self::Sound).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    Sound,
    /// No result was due: nothing was sent in the call before, or a seek
    /// dropped it.
    Nothing,
    /// The host has not done the block in time.
    Late,
    /// The plugin could not process the block.
    Failed,
    /// The plugin gave a sample that is infinite or not a number.
    NotFinite,
    /// The output does not have the length of the block.
    WrongLength,
    /// The host wrote a value that the protocol does not allow.
    Broken,
}

/// A block that was sent, with which its result is taken.
#[derive(Debug, PartialEq, Eq)]
pub struct Sent {
    block: u64,
    frames: usize,
}

/// What the host does before the events of a block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Before {
    /// Stop every note that may sound.
    pub stop_notes: bool,
    /// Reset the plugin.
    pub reset: bool,
}

/// The app's end. There is one for each ring.
pub struct Sender<R> {
    ring: R,
    next: u64,
}

impl<R: Deref<Target = Ring>> Sender<R> {
    pub fn new(ring: R) -> Self {
        Self { ring, next: 1 }
    }

    /// Sends a block of `frames` frames. The host must be woken afterwards.
    pub fn send(
        &mut self,
        frames: usize,
        events: &[Event],
        transport: Option<Transport>,
        before: Before,
    ) -> Result<Sent, NotSent> {
        let length = u32::try_from(frames).map_err(|_| NotSent::Invalid)?;
        if !(1..=MAX_FRAMES).contains(&frames)
            || events.len() > MAX_EVENTS
            || !are_valid(events, length)
            || transport.is_some_and(|transport| !transport.is_valid())
        {
            return Err(NotSent::Invalid);
        }
        let block = self.next;
        let slot = self.ring.slot(block);
        match reached(&slot.done, block.saturating_sub(SLOTS as u64)) {
            Reached::Yes => {}
            Reached::NotYet => return Err(NotSent::Full),
            Reached::Broken => return Err(NotSent::Broken),
        }
        let flags = [
            (before.stop_notes, STOP_NOTES),
            (before.reset, RESET),
            (transport.is_some(), TRANSPORT),
        ];
        let flags = flags.iter().filter(|(is_set, _)| *is_set);
        let flags = flags.map(|(_, flag)| flag).sum();
        slot.flags.store(flags, Ordering::Relaxed);
        slot.frames.store(length, Ordering::Relaxed);
        slot.event_count
            .store(events.len() as u32, Ordering::Relaxed);
        for (place, event) in slot.events.iter().zip(events) {
            for (place, word) in place.iter().zip(event.to_words()) {
                place.store(word, Ordering::Relaxed);
            }
        }
        if let Some(transport) = transport {
            for (place, word) in slot.transport.iter().zip(transport.to_words()) {
                place.store(word, Ordering::Relaxed);
            }
        }
        slot.sent.0.store(block, Ordering::Release);
        self.next += 1;
        Ok(Sent { block, frames })
    }

    /// Whether the host has done a block.
    pub fn is_done(&self, sent: &Sent) -> bool {
        reached(&self.ring.slot(sent.block).done, sent.block) == Reached::Yes
    }

    /// Takes the result of a block, if the host has done it. Any other
    /// outcome fills `out` with silence.
    pub fn take(&self, sent: &Sent, out: &mut [Frame]) -> Taken {
        let taken = self.try_take(sent, out);
        if taken != Taken::Sound {
            out.fill([0.0; 2]);
        }
        taken
    }

    fn try_take(&self, sent: &Sent, out: &mut [Frame]) -> Taken {
        if out.len() != sent.frames {
            return Taken::WrongLength;
        }
        let slot = self.ring.slot(sent.block);
        match reached(&slot.done, sent.block) {
            Reached::Yes => {}
            Reached::NotYet => return Taken::Late,
            Reached::Broken => return Taken::Broken,
        }
        match slot.outcome.load(Ordering::Relaxed) {
            PROCESSED => {}
            FAILED => return Taken::Failed,
            _ => return Taken::Broken,
        }
        let mut finite = true;
        for (out, samples) in out.iter_mut().zip(&slot.samples) {
            *out =
                array::from_fn(|channel| f32::from_bits(samples[channel].load(Ordering::Relaxed)));
            finite &= out.iter().all(|sample| sample.is_finite());
        }
        if finite {
            Taken::Sound
        } else {
            Taken::NotFinite
        }
    }
}

/// The app broke the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Broken;

/// The host's end. There is one for each ring.
pub struct Receiver<R> {
    ring: R,
    next: u64,
    max_frames: usize,
    events: Box<[Event]>,
}

impl<R: Deref<Target = Ring>> Receiver<R> {
    /// `max_frames` is the largest block that the plugin was activated for.
    pub fn new(ring: R, max_frames: usize) -> Self {
        let empty = Event {
            frame: 0,
            kind: EventKind::NoteOff { note: 0, key: 0 },
        };
        Self {
            ring,
            next: 1,
            max_frames: max_frames.min(MAX_FRAMES),
            events: vec![empty; MAX_EVENTS].into_boxed_slice(),
        }
    }

    /// The next block, if the app has sent it. A block that is not finished
    /// is received again. Empty the wake-up pipe before calling this, not
    /// after it, or a lost byte can leave a block unseen.
    pub fn receive(&mut self) -> Result<Option<Received<'_>>, Broken> {
        let block = self.next;
        let slot = self.ring.slot(block);
        match reached(&slot.sent, block) {
            Reached::Yes => {}
            Reached::NotYet => return Ok(None),
            Reached::Broken => return Err(Broken),
        }
        let flags = slot.flags.load(Ordering::Relaxed);
        let length = slot.frames.load(Ordering::Relaxed);
        let frames = length as usize;
        let count = slot.event_count.load(Ordering::Relaxed) as usize;
        let events = self.events.get_mut(..count).ok_or(Broken)?;
        if flags > FLAGS || !(1..=self.max_frames).contains(&frames) {
            return Err(Broken);
        }
        for (event, words) in events.iter_mut().zip(&slot.events) {
            let words = array::from_fn(|word| words[word].load(Ordering::Relaxed));
            *event = Event::from_words(words).ok_or(Broken)?;
        }
        if !are_valid(events, length) {
            return Err(Broken);
        }
        let transport = if flags & TRANSPORT != 0 {
            let words = array::from_fn(|word| slot.transport[word].load(Ordering::Relaxed));
            let transport = Transport::from_words(words).filter(Transport::is_valid);
            Some(transport.ok_or(Broken)?)
        } else {
            None
        };
        Ok(Some(Received {
            slot,
            next: &mut self.next,
            frames,
            transport,
            before: Before {
                stop_notes: flags & STOP_NOTES != 0,
                reset: flags & RESET != 0,
            },
            events,
        }))
    }
}

/// A block that the host processes. It is checked.
pub struct Received<'a> {
    slot: &'a Slot,
    next: &'a mut u64,
    frames: usize,
    transport: Option<Transport>,
    before: Before,
    events: &'a [Event],
}

impl Received<'_> {
    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn transport(&self) -> Option<Transport> {
        self.transport
    }

    pub fn before(&self) -> Before {
        self.before
    }

    pub fn events(&self) -> &[Event] {
        self.events
    }

    /// Hands the result to the app: the left and the right samples, or `None`
    /// if the plugin failed. Samples that are missing count as a failure.
    pub fn finish(self, result: Option<[&[f32]; 2]>) {
        let result =
            result.filter(|channels| channels.iter().all(|channel| channel.len() >= self.frames));
        let outcome = if let Some([left, right]) = result {
            let places = self.slot.samples.iter().take(self.frames);
            for ((place, left), right) in places.zip(left).zip(right) {
                place[0].store(left.to_bits(), Ordering::Relaxed);
                place[1].store(right.to_bits(), Ordering::Relaxed);
            }
            PROCESSED
        } else {
            FAILED
        };
        self.slot.outcome.store(outcome, Ordering::Relaxed);
        self.slot.done.0.store(*self.next, Ordering::Release);
        *self.next += 1;
    }
}

/// What a call of [`Player::exchange`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exchanged {
    pub taken: Taken,
    /// If the block was not sent, its notes and parameter changes are lost.
    /// The next block that is sent stops all notes first. The caller sends
    /// the values of the parameters again.
    pub sent: Result<(), NotSent>,
}

/// What the audio thread heard in a call of [`Link::exchange`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Played {
    /// The host runs, as far as the audio thread knows.
    Exchanged(Exchanged),
    /// The host has ended, so this is silence and no block was sent.
    Ended,
}

/// The audio thread's end of an exchange with a plugin, which a test can
/// answer with a ring in memory.
pub trait Link: Send {
    /// Fills `out` with the result of the block before this one, or with
    /// silence, and sends a block of as many frames with `events`, as
    /// [`Player::exchange`] says. `song` is the song at its first frame.
    fn exchange(
        &mut self,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Played;
}

/// The app's end for playback. Each call sends one block and gives the result
/// of the block that the call before it sent, so the delay is one block.
pub struct Player<R> {
    sender: Sender<R>,
    previous: Option<Sent>,
    before: Before,
}

impl<R: Deref<Target = Ring>> Player<R> {
    pub fn new(ring: R) -> Self {
        Self {
            sender: Sender::new(ring),
            previous: None,
            before: Before::default(),
        }
    }

    /// Fills `out` with the result of the block before this one, or with
    /// silence, and sends a block of as many frames with `events` and
    /// `song` at its first frame. Every block has the same length. `seek`
    /// says that this block does not follow the one before it: the plugin
    /// is reset before it, and the result that is due is dropped. It does
    /// not wait, allocate, free or panic.
    pub fn exchange(
        &mut self,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Exchanged {
        self.exchange_at_most(MAX_FRAMES, events, song, seek, out)
    }

    /// Like [`exchange`](Self::exchange), but a block of more than
    /// `max_frames` frames is not valid.
    pub(crate) fn exchange_at_most(
        &mut self,
        max_frames: usize,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Exchanged {
        let due = self.previous.take().filter(|_| !seek);
        self.before.reset |= seek;
        let taken = if let Some(due) = due {
            self.sender.take(&due, out)
        } else {
            out.fill([0.0; 2]);
            Taken::Nothing
        };
        let sent = if out.len() > max_frames {
            Err(NotSent::Invalid)
        } else {
            self.sender.send(out.len(), events, song, self.before)
        };
        let sent = match sent {
            Ok(sent) => {
                self.before = Before::default();
                self.previous = Some(sent);
                Ok(())
            }
            Err(error) => {
                self.before.stop_notes = true;
                Err(error)
            }
        };
        Exchanged { taken, sent }
    }
}

impl<R: Deref<Target = Ring> + Send> Link for Player<R> {
    fn exchange(
        &mut self,
        events: &[Event],
        song: Option<Transport>,
        seek: bool,
        out: &mut [Frame],
    ) -> Played {
        Played::Exchanged(Player::exchange(self, events, song, seek, out))
    }
}

impl<R: Deref<Target = Ring>> Player<R> {
    /// Whether the next call has a result to take, if it is done by then.
    #[cfg(not(loom))]
    pub(crate) fn is_due(&self) -> bool {
        self.previous.is_some()
    }

    /// Whether that result is done.
    #[cfg(not(loom))]
    pub(crate) fn is_ready(&self) -> bool {
        self.previous
            .as_ref()
            .is_some_and(|sent| self.sender.is_done(sent))
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::sync::Arc;

    use super::*;

    const ON: Event = Event {
        frame: 1,
        kind: EventKind::NoteOn {
            note: 1,
            key: 60,
            velocity: 1.0,
        },
    };

    type Shared = Arc<Ring>;

    fn ring() -> Shared {
        Arc::from(Ring::on_heap())
    }

    /// Does the next block with `value` in every sample, and returns what
    /// came before its events.
    fn answer(host: &mut Receiver<Shared>, value: f32) -> Before {
        let Ok(Some(block)) = host.receive() else {
            panic!("no block to do");
        };
        let before = block.before();
        let channel = vec![value; block.frames()];
        block.finish(Some([&channel, &channel]));
        before
    }

    #[test]
    fn a_result_is_played_one_call_later() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 4);
        let mut player = Player::new(ring);
        let mut out = [[9.0; 2]; 4];
        let first = player.exchange(&[ON], None, false, &mut out);
        assert_eq!((first.taken, first.sent), (Taken::Nothing, Ok(())));
        assert_eq!(out, [[0.0; 2]; 4]);
        assert_eq!(host.receive().unwrap().unwrap().events(), [ON]);
        answer(&mut host, 0.5);
        assert!(host.receive().unwrap().is_none());
        assert_eq!(
            player.exchange(&[], None, false, &mut out).taken,
            Taken::Sound
        );
        assert_eq!(out, [[0.5; 2]; 4]);
    }

    #[test]
    fn a_late_result_is_never_played() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 4);
        let mut player = Player::new(ring);
        let mut out = [[0.0; 2]; 4];
        player.exchange(&[], None, false, &mut out);
        assert_eq!(
            player.exchange(&[], None, false, &mut out).taken,
            Taken::Late
        );
        answer(&mut host, 0.1);
        answer(&mut host, 0.2);
        assert_eq!(
            player.exchange(&[], None, false, &mut out).taken,
            Taken::Sound
        );
        assert_eq!(out, [[0.2; 2]; 4]);
    }

    #[test]
    fn a_full_ring_stops_the_notes_before_the_next_block_that_is_sent() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 4);
        let mut player = Player::new(ring);
        let mut out = [[0.0; 2]; 4];
        for _ in 0..SLOTS {
            assert_eq!(player.exchange(&[ON], None, false, &mut out).sent, Ok(()));
        }
        for _ in 0..2 {
            let full = player.exchange(&[], None, false, &mut out);
            assert_eq!(full.sent, Err(NotSent::Full));
        }
        for _ in 0..SLOTS {
            assert_eq!(answer(&mut host, 0.0), Before::default());
        }
        let next = player.exchange(&[], None, false, &mut out);
        assert_eq!((next.taken, next.sent), (Taken::Nothing, Ok(())));
        player.exchange(&[], None, false, &mut out);
        assert!(answer(&mut host, 0.0).stop_notes);
        assert_eq!(answer(&mut host, 0.0), Before::default());
    }

    #[test]
    fn a_block_can_stop_the_notes_and_reset_the_plugin() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 1);
        let both = Before {
            stop_notes: true,
            reset: true,
        };
        Sender::new(ring).send(1, &[], None, both).unwrap();
        assert_eq!(answer(&mut host, 0.0), both);
    }

    #[test]
    fn a_seek_drops_the_result_that_is_due_and_resets_the_plugin() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 4);
        let mut player = Player::new(ring);
        let mut out = [[0.0; 2]; 4];
        player.exchange(&[], None, false, &mut out);
        assert!(!answer(&mut host, 0.5).reset);
        assert_eq!(
            player.exchange(&[], None, true, &mut out).taken,
            Taken::Nothing
        );
        assert_eq!(out, [[0.0; 2]; 4]);
        assert!(answer(&mut host, 0.7).reset);
        assert_eq!(
            player.exchange(&[], None, false, &mut out).taken,
            Taken::Sound
        );
        assert!(!answer(&mut host, 0.0).reset);
    }

    #[test]
    fn a_result_that_failed_or_is_not_finite_is_silence() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 2);
        let mut sender = Sender::new(ring);
        let silent = |sender: &Sender<Shared>, sent: &Sent, expected| {
            let mut out = [[9.0; 2]; 2];
            assert_eq!(sender.take(sent, &mut out), expected);
            assert_eq!(out, [[0.0; 2]; 2]);
        };
        for (left, right, expected) in [
            ([0.0, f32::NAN], [0.0; 2], Taken::NotFinite),
            ([0.0; 2], [f32::INFINITY, 0.0], Taken::NotFinite),
        ] {
            let sent = sender.send(2, &[], None, Before::default()).unwrap();
            let block = host.receive().unwrap().unwrap();
            block.finish(Some([&left, &right]));
            silent(&sender, &sent, expected);
        }
        for result in [None, Some([&[0.0; 2][..], &[0.0; 1][..]])] {
            let sent = sender.send(2, &[], None, Before::default()).unwrap();
            assert!(!sender.is_done(&sent));
            host.receive().unwrap().unwrap().finish(result);
            assert!(sender.is_done(&sent));
            silent(&sender, &sent, Taken::Failed);
            assert_eq!(sender.take(&sent, &mut [[0.0; 2]]), Taken::WrongLength);
        }
    }

    #[test]
    fn a_block_that_is_not_valid_is_not_sent() {
        let mut sender = Sender::new(ring());
        let mut send =
            |frames, events: &[Event]| sender.send(frames, events, None, Before::default()).err();
        let invalid = Some(NotSent::Invalid);
        assert_eq!(send(0, &[]), invalid);
        assert_eq!(send(MAX_FRAMES + 1, &[]), invalid);
        assert_eq!(send(1, &[ON]), invalid, "an event after the block");
        assert_eq!(send(2, &vec![ON; MAX_EVENTS + 1]), invalid);
        assert_eq!(send(MAX_FRAMES, &vec![ON; MAX_EVENTS]), None);
    }

    #[test]
    fn the_host_refuses_every_value_that_is_out_of_range() {
        let cases: [fn(&Slot); 8] = [
            |slot| slot.sent.0.store(9, Ordering::Relaxed),
            |slot| slot.flags.store(FLAGS + 1, Ordering::Relaxed),
            |slot| slot.frames.store(0, Ordering::Relaxed),
            |slot| slot.frames.store(5, Ordering::Relaxed),
            |slot| slot.event_count.store(u32::MAX, Ordering::Relaxed),
            |slot| slot.events[0][0].store(u64::MAX, Ordering::Relaxed),
            // A note with a word that only a song uses.
            |slot| slot.events[0][3].store(1, Ordering::Relaxed),
            // A song at frame 0 that plays, with the note's words: its tempo
            // is 0.
            |slot| slot.events[0][0].store(4 << 32 | 1 << 40, Ordering::Relaxed),
        ];
        for (case, corrupt) in cases.into_iter().enumerate() {
            let ring = ring();
            let mut host = Receiver::new(ring.clone(), 4);
            let mut sender = Sender::new(ring.clone());
            sender.send(4, &[ON], None, Before::default()).unwrap();
            corrupt(ring.slot(1));
            assert!(host.receive().is_err(), "case {case}");
        }
        // The event is after the end of a block that became shorter.
        let ring = ring();
        let mut sender = Sender::new(ring.clone());
        sender.send(4, &[ON], None, Before::default()).unwrap();
        ring.slot(1).frames.store(1, Ordering::Relaxed);
        assert!(Receiver::new(ring, 4).receive().is_err());
    }

    const SONG: Transport = Transport {
        beats: 1.5,
        seconds: 0.75,
        tempo: 120.0,
        playing: true,
    };

    #[test]
    fn each_block_has_its_own_transport_or_none() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 1);
        let mut sender = Sender::new(ring.clone());
        for block in 0..4 * SLOTS {
            // Each slot has some blocks with a transport and some without.
            let transport = (block % 3 != 0).then_some(Transport {
                beats: block as f64,
                playing: block % 4 < 2,
                ..SONG
            });
            let before = Before {
                stop_notes: block % 2 == 0,
                reset: block % 5 == 0,
            };
            sender.send(1, &[], transport, before).unwrap();
            assert_eq!(host.receive().unwrap().unwrap().transport(), transport);
            assert_eq!(answer(&mut host, 0.0), before, "{block}");
        }
    }

    #[test]
    fn neither_side_takes_a_transport_that_is_not_valid() {
        let bad = Transport { tempo: 0.0, ..SONG };
        let mut sender = Sender::new(ring());
        let sent = sender.send(1, &[], Some(bad), Before::default());
        assert_eq!(sent, Err(NotSent::Invalid));

        let [beats, seconds, tempo] = [-1.0, f64::NAN, 0.0].map(f64::to_bits);
        // Neither playing nor stopped.
        let playing = 2;
        for (place, word) in [beats, seconds, tempo, playing].into_iter().enumerate() {
            let ring = ring();
            let mut host = Receiver::new(ring.clone(), 1);
            let mut sender = Sender::new(ring.clone());
            for transport in [Some(SONG), None] {
                let sent = sender.send(1, &[], transport, Before::default());
                let slot = ring.slot(sent.unwrap().block);
                slot.transport[place].store(word, Ordering::Relaxed);
            }
            assert!(host.receive().is_err(), "word {place}");
            ring.slot(1).flags.store(0, Ordering::Relaxed);
            answer(&mut host, 0.0);
            assert_eq!(host.receive().unwrap().unwrap().transport(), None);
        }
    }

    /// The app's playback gives none yet.
    #[test]
    fn a_link_sends_the_song_that_it_is_given() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 1);
        let mut player: Box<dyn Link> = Box::new(Player::new(ring));
        for song in [
            Some(SONG),
            None,
            Some(Transport {
                playing: false,
                ..SONG
            }),
        ] {
            let played = player.exchange(&[], song, false, &mut [[0.0; 2]]);
            let Played::Exchanged(exchanged) = played else {
                panic!("{played:?}");
            };
            assert_eq!(exchanged.sent, Ok(()));
            assert_eq!(host.receive().unwrap().unwrap().transport(), song);
            answer(&mut host, 0.0);
        }
        let bad = Transport { tempo: 0.0, ..SONG };
        let played = player.exchange(&[], Some(bad), false, &mut [[0.0; 2]]);
        let Played::Exchanged(exchanged) = played else {
            panic!("{played:?}");
        };
        assert_eq!(exchanged.sent, Err(NotSent::Invalid));
    }

    #[test]
    fn the_app_reports_a_host_that_breaks_the_protocol() {
        let ring = ring();
        let mut host = Receiver::new(ring.clone(), 4);
        let mut sender = Sender::new(ring.clone());
        let sent = sender.send(4, &[], None, Before::default()).unwrap();
        answer(&mut host, 0.5);
        let mut out = [[9.0; 2]; 4];
        ring.slot(1).outcome.store(7, Ordering::Relaxed);
        assert_eq!(sender.take(&sent, &mut out), Taken::Broken);
        ring.slot(1).done.0.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(sender.take(&sent, &mut out), Taken::Broken);
        assert_eq!(out, [[0.0; 2]; 4]);
        ring.slot(2).done.0.store(1, Ordering::Relaxed);
        let next = sender.send(4, &[], None, Before::default());
        assert_eq!(next, Err(NotSent::Broken));
    }
}
