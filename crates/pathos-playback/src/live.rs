//! The plugin of a track that is not frozen, as the audio thread plays it
//! (ADR 41). Its notes go to the host early, in blocks of one length, and
//! each call of the link gives the result of the block before. A block
//! carries the song at its first frame and at each frame where the tempo
//! changes or the loop jumps.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pathos_core::{MAX_PITCH, MAX_VELOCITY};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::{Exchanged, Link, Played, Taken};
use pathos_render::{
    DeviceEvent, EventList, LISTED_EVENTS, Listed, Live, Score, Song, Track, TrackState,
};

use crate::path::advance;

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
}

impl LiveState {
    /// The state of a plugin that `link` reaches, which takes blocks of
    /// `format`. Make it off the audio thread.
    pub fn new(link: Box<dyn Link>, format: Format, report: Arc<LiveReport>) -> Self {
        let silence = || vec![[0.0; 2]; format.block].into_boxed_slice();
        Self {
            link,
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
        }
    }

    /// Writes the next frames that the plugin of `live` gives to `out`. If
    /// no blocks run, the plugin is reset and they start at `position`.
    /// Each block that it needs is made from `score` and sent.
    pub fn pull(&mut self, live: &Live, score: &Score, position: u64, out: &mut [Frame]) {
        if !self.running {
            live.track.reset(&mut self.notes);
            self.next = position;
            self.read = self.out.len();
        }
        for frame in out {
            if self.read == self.out.len() {
                self.exchange(live, score);
            }
            *frame = self.out[self.read];
            self.read += 1;
        }
    }

    /// Makes the next block, sends it, and takes the result of the one
    /// before.
    fn exchange(&mut self, live: &Live, score: &Score) {
        let looped = score.looped_frames();
        let song = transport(score.song_at(self.next), true);
        let mut frame = 0;
        while frame < self.out.len() {
            if frame > 0 {
                let song = transport(score.song_at(self.next), true);
                self.push(frame, EventKind::Song(song));
            }
            // A run of frames with one tempo and no jump.
            let mut count = (self.out.len() - frame) as u64;
            if let Some(looped) = looped.as_ref().filter(|looped| self.next < looped.end) {
                count = count.min(looped.end - self.next);
            }
            if let Some(change) = score.next_tempo(self.next) {
                count = count.min(change - self.next);
            }
            let listed = self.notes.instrument().events().len();
            let run = &mut self.scratch[..count as usize];
            live.track.add(&mut self.notes, self.next, run);
            for index in listed..self.notes.instrument().events().len() {
                let (at, event) = self.notes.instrument().events()[index];
                let kind = self.convert(event);
                self.push(at, kind);
            }
            frame += count as usize;
            self.next = advance(self.next, looped.as_ref(), count);
        }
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

#[cfg(all(test, not(loom)))]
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
