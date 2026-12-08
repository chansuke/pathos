//! The plugin of a track that is not frozen, as the audio thread plays it
//! (ADR 41). Its notes go to the host early, in blocks of one length, and
//! each call of the link gives the result of the block before. A block
//! carries the song at its first frame and at each frame where the tempo
//! changes or the loop jumps.

use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use pathos_core::{MAX_PITCH, MAX_VELOCITY};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::{Exchanged, Link, Played, Taken};
use pathos_render::{
    DeviceEvent, EventList, LISTED_EVENTS, Listed, Live, Score, Song, Track, TrackState,
};

use crate::path::{advance, same_path};
use crate::state::StateCell;

/// The sample rate of a host and the length of each of its blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: NonZeroU32,
    pub block: usize,
}

/// What went wrong with the blocks of a plugin. The audio thread only adds
/// to it.
#[derive(Debug, Default)]
pub struct LiveReport {
    late: AtomicU64,
    failed: AtomicU64,
    unsent: AtomicU64,
    ended: AtomicBool,
}

impl LiveReport {
    /// The blocks whose result was not there in time.
    pub fn late(&self) -> u64 {
        self.late.load(Ordering::Relaxed)
    }

    /// The blocks whose result was there but could not be played.
    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }

    /// The blocks that were not sent, such as those with too many events.
    pub fn unsent(&self) -> u64 {
        self.unsent.load(Ordering::Relaxed)
    }

    /// Whether the host has ended.
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
}

/// What the audio thread keeps for the plugin of a track: its end of the
/// link, the result of the last block, and the notes that it sent. It holds
/// all the memory that it needs, so only [`new`](Self::new) allocates.
pub struct LiveState {
    link: Box<dyn Link>,
    rate: NonZeroU32,
    report: Arc<LiveReport>,
    /// The result of the last block, played from `read` on.
    out: Box<[Frame]>,
    read: usize,
    /// As many frames as a block, for the event list, which makes no sound.
    scratch: Box<[Frame]>,
    notes: TrackState<Listed>,
    /// The events of the next block, up to one more than a block can have.
    events: Vec<Event>,
    /// The identifier of the note that sounds on each key.
    keys: [u32; MAX_PITCH as usize + 1],
    next_note: u32,
    /// Whether the next block follows the one sent last.
    running: bool,
    /// The frame of the song at which the next block starts.
    next: u64,
    /// The frames before the song that are still to be sent, in which it
    /// stands still.
    lead_in: u64,
    /// The latency of the plugin and the loop when the last block was made.
    latency: u32,
    looped: Option<Range<u64>>,
}

impl LiveState {
    /// The state of a plugin that `link` reaches, which takes blocks of
    /// `format`. Make it off the audio thread.
    pub fn new(link: Box<dyn Link>, format: Format, report: Arc<LiveReport>) -> Self {
        let silence = || vec![[0.0; 2]; format.block].into_boxed_slice();
        Self {
            link,
            rate: format.rate,
            report,
            out: silence(),
            read: format.block,
            scratch: silence(),
            notes: Track::<EventList>::default().new_state(),
            events: Vec::with_capacity(LISTED_EVENTS),
            keys: [0; MAX_PITCH as usize + 1],
            next_note: 0,
            running: false,
            next: 0,
            lead_in: 0,
            latency: 0,
            looped: None,
        }
    }

    /// Writes the next frames that the plugin of `live` gives to `out`,
    /// while the hearing head is at `position` and stays there for `hold`
    /// more frames. Each block that it needs is made from `score` and sent.
    ///
    /// The blocks go early by the [lead](Self::lead), so that each frame of
    /// the song sounds when the hearing head reaches it. They start again
    /// if they did not run, if the plugin has another `latency`, or if the
    /// loop takes another path through the frames that went early: the
    /// plugin is reset and the result that was due is dropped. Then the
    /// song stands still before the hold ends, or the first frame that is
    /// sent is the one heard one lead later. Without a lead, the plugin is
    /// silent and gets no blocks.
    pub fn pull(
        &mut self,
        live: &Live,
        score: &Score,
        latency: u32,
        position: u64,
        hold: u64,
        out: &mut [Frame],
    ) {
        let Some(lead) = self.lead(latency) else {
            self.running = false;
            out.fill([0.0; 2]);
            return;
        };
        let looped = score.looped_frames();
        let early = lead + self.out.len() as u64;
        if latency != self.latency
            || !same_path(self.looped.as_ref(), looped.as_ref(), position, early)
        {
            self.running = false;
        }
        self.looped = looped;
        if !self.running {
            live.track.reset(&mut self.notes);
            self.latency = latency;
            (self.lead_in, self.next) = match hold.checked_sub(lead) {
                Some(lead_in) => (lead_in, position),
                None => (0, advance(position, self.looped.as_ref(), lead - hold)),
            };
            self.read = self.out.len();
        }
        // The notes that sound and that a new version of the track does not
        // have stop at the start of the next block.
        live.track.release_missing(&mut self.notes);
        for frame in out {
            if self.read == self.out.len() {
                self.exchange(live, score);
            }
            *frame = self.out[self.read];
            self.read += 1;
        }
    }

    /// Stops the blocks, so that the next [`pull`](Self::pull) starts them
    /// again.
    pub fn stop(&mut self) {
        self.running = false;
    }

    /// How many frames a block goes before the hearing head: one block, for
    /// the exchange, and the `latency` of the plugin. There is none if the
    /// host has ended or the latency is more than a second.
    pub fn lead(&self, latency: u32) -> Option<u64> {
        let valid = latency <= self.rate.get() && !self.report.has_ended();
        valid.then(|| self.out.len() as u64 + u64::from(latency))
    }

    /// Makes the next block, sends it, and takes the result of the one
    /// before.
    fn exchange(&mut self, live: &Live, score: &Score) {
        let looped = score.looped_frames();
        // Before the song starts, the plugin hears it stand still there.
        let lead_in = self.lead_in.min(self.out.len() as u64);
        self.lead_in -= lead_in;
        let song = transport(score.song_at(self.next), lead_in == 0);
        let lead_in = lead_in as usize;
        // The events of the list that are in the block. The first may stop
        // notes that an edit removed before the block.
        let mut listed = 0;
        // Taking the frames for the list leaves an empty slice, which does
        // not allocate.
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut rest = &mut scratch[lead_in..];
        while !rest.is_empty() {
            let frame = self.out.len() - rest.len();
            if frame > 0 {
                let song = transport(score.song_at(self.next), true);
                self.push(frame, EventKind::Song(song));
            }
            // A run of frames with one tempo and no jump.
            let mut count = rest.len() as u64;
            if let Some(looped) = looped.as_ref().filter(|looped| self.next < looped.end) {
                count = count.min(looped.end - self.next);
            }
            if let Some(change) = score.next_tempo(self.next) {
                count = count.min(change - self.next);
            }
            debug_assert!(count > 0, "each run takes a frame, so the loop ends");
            let (run, after) = rest.split_at_mut(count as usize);
            rest = after;
            live.track.add(&mut self.notes, self.next, run);
            for index in listed..self.notes.instrument().events().len() {
                let (at, event) = self.notes.instrument().events()[index];
                let kind = self.convert(event);
                self.push(lead_in + at, kind);
            }
            listed = self.notes.instrument().events().len();
            self.next = advance(self.next, looped.as_ref(), count);
        }
        self.scratch = scratch;
        let seek = !self.running;
        self.running = true;
        let played = self
            .link
            .exchange(&self.events, Some(song), seek, &mut self.out);
        self.events.clear();
        self.notes.instrument_mut().clear();
        self.read = 0;
        match played {
            Played::Ended => self.report.ended.store(true, Ordering::Relaxed),
            Played::Exchanged(Exchanged { taken, sent }) => {
                let counter = match taken {
                    Taken::Sound | Taken::Nothing => None,
                    Taken::Late => Some(&self.report.late),
                    _ => Some(&self.report.failed),
                };
                if let Some(counter) = counter {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                if sent.is_err() {
                    self.report.unsent.fetch_add(1, Ordering::Relaxed);
                    // The next block stops every note.
                    live.track.reset(&mut self.notes);
                }
            }
        }
    }

    /// Adds an event at `frame` of the block, unless the list already has
    /// one event too many for a block.
    fn push(&mut self, frame: usize, kind: EventKind) {
        if self.events.len() < LISTED_EVENTS {
            // A block is far shorter.
            let frame = frame as u32;
            self.events.push(Event { frame, kind });
        }
    }

    /// The event for the plugin of an event of the list. A note gets an
    /// identifier that no note of the run had, up to the largest that CLAP
    /// allows, and then 0 again.
    fn convert(&mut self, event: DeviceEvent) -> EventKind {
        match event {
            DeviceEvent::NoteOn {
                pitch, velocity, ..
            } => {
                let note = self.next_note;
                self.next_note = if note == i32::MAX as u32 { 0 } else { note + 1 };
                self.keys[usize::from(pitch)] = note;
                let velocity = f64::from(velocity) / f64::from(MAX_VELOCITY);
                EventKind::NoteOn {
                    note,
                    key: pitch,
                    velocity,
                }
            }
            DeviceEvent::NoteOff { pitch } => EventKind::NoteOff {
                note: self.keys[usize::from(pitch)],
                key: pitch,
            },
        }
    }
}

fn transport(song: Song, playing: bool) -> Transport {
    Transport {
        beats: song.beats,
        seconds: song.seconds,
        tempo: song.tempo,
        playing,
    }
}

/// The live states of the tracks of one project, for the UI thread, and the
/// latency of each plugin. A new state is kept alive only until a snapshot
/// takes it. From then on, as with [`States`](crate::state::States), only
/// the snapshots keep it, so the UI thread frees it with the last of them.
pub struct LiveEnds<T = LiveState> {
    tracks: Vec<Option<End<T>>>,
}

struct End<T> {
    /// The run of the plugin that the state is for.
    run: u64,
    latency: u32,
    state: Shared<T>,
}

enum Shared<T> {
    /// Not in a snapshot yet.
    New(Arc<StateCell<T>>),
    Known(Weak<StateCell<T>>),
}

impl<T> Default for LiveEnds<T> {
    fn default() -> Self {
        Self { tracks: Vec::new() }
    }
}

impl<T> LiveEnds<T> {
    /// Gives `track` the state of a new `run` of its plugin, which has
    /// `latency`. The next snapshot has it instead of the state before.
    pub fn put(&mut self, track: usize, run: u64, latency: u32, state: T) {
        if self.tracks.len() <= track {
            self.tracks.resize_with(track + 1, || None);
        }
        let state = Shared::New(Arc::new(StateCell::new(state)));
        self.tracks[track] = Some(End {
            run,
            latency,
            state,
        });
    }

    /// The plugin of `track` has `latency` now, if it is still in `run`.
    pub fn set_latency(&mut self, track: usize, run: u64, latency: u32) {
        if let Some(Some(end)) = self.tracks.get_mut(track)
            && end.run == run
        {
            end.latency = latency;
        }
    }

    /// The next snapshot has no live state for `track`.
    pub fn remove(&mut self, track: usize) {
        if let Some(end) = self.tracks.get_mut(track) {
            *end = None;
        }
    }

    /// Forgets the states of the tracks after the first `count`, as
    /// [`States::keep`](crate::state::States::keep) does.
    pub fn keep(&mut self, count: usize) {
        self.tracks.truncate(count);
    }

    /// For each of `count` tracks, the state that the living snapshots have
    /// or the one put last, and the latency of its plugin.
    pub fn of(&mut self, count: usize) -> Vec<Option<(Arc<StateCell<T>>, u32)>> {
        (0..count)
            .map(|track| {
                let end = self.tracks.get_mut(track)?.as_mut()?;
                let state = match &end.state {
                    Shared::New(state) => state.clone(),
                    Shared::Known(state) => state.upgrade()?,
                };
                end.state = Shared::Known(Arc::downgrade(&state));
                Some((state, end.latency))
            })
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    struct Silent;

    impl Link for Silent {
        fn exchange(
            &mut self,
            _: &[Event],
            _: Option<Transport>,
            _: bool,
            _: &mut [Frame],
        ) -> Played {
            Played::Ended
        }
    }

    /// After the largest identifier that CLAP allows, notes count from 0
    /// again, and a note-off has the identifier of its key's note-on.
    #[test]
    fn note_identifiers_start_again_after_the_largest() {
        let format = Format {
            rate: NonZeroU32::MIN,
            block: 1,
        };
        let mut state = LiveState::new(Box::new(Silent), format, Arc::default());
        state.next_note = i32::MAX as u32 - 1;
        let on = |pitch| DeviceEvent::NoteOn {
            pitch,
            velocity: 127,
            length: 1,
        };
        let kinds = [on(1), on(2), on(3), DeviceEvent::NoteOff { pitch: 2 }]
            .map(|event| state.convert(event));
        let note = |note, key| EventKind::NoteOn {
            note,
            key,
            velocity: 1.0,
        };
        let largest = i32::MAX as u32;
        let expected = [
            note(largest - 1, 1),
            note(largest, 2),
            note(0, 3),
            EventKind::NoteOff {
                note: largest,
                key: 2,
            },
        ];
        assert_eq!(kinds, expected);
    }
}
