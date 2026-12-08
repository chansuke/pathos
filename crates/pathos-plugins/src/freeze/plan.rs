//! The blocks of a freeze, and where it ends. This starts no process.

use std::ops::Range;

use pathos_core::{EditError, MAX_VELOCITY, Project};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::MAX_EVENTS;
use pathos_render::{Song, SongClock, plugin_notes};

use super::FREEZE_RATE;

/// A sample is quiet up to this level, which is about -120 dBFS.
const QUIET_LEVEL: f32 = 1.0 / (1 << 20) as f32;

/// Why there is no plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The last note ends after the most frames that a freeze can have.
    TooLong,
    /// CLAP cannot tell so many notes apart.
    TooManyNotes,
    Edit(EditError),
}

/// What a plugin gets to play a track, at [`FREEZE_RATE`].
#[derive(Debug, PartialEq)]
pub struct Plan {
    /// The note events with their frames, in the order of the schedule.
    events: Vec<(u64, EventKind)>,
    clock: SongClock,
    last_off: u64,
}

/// One block: its frames, its events and the song at its first frame.
#[derive(Debug, PartialEq)]
pub struct Block {
    pub frames: Range<u64>,
    pub events: Vec<Event>,
    pub transport: Transport,
}

impl Plan {
    /// The plan of `track`, unless its last note ends after `longest` frames.
    /// The notes are those that a live plugin of the track plays: the mixer
    /// does not matter.
    pub fn new(project: &Project, track: u64, longest: u64) -> Result<Self, PlanError> {
        let notes = plugin_notes(project, track, FREEZE_RATE).map_err(PlanError::Edit)?;
        let frame = |sample: u128| {
            let frame = u64::try_from(sample).ok().filter(|frame| *frame <= longest);
            frame.ok_or(PlanError::TooLong)
        };
        let mut events = Vec::with_capacity(2 * notes.len());
        // The notes are in the order of their note-ons, so the identifiers
        // are too.
        for (count, note) in notes.iter().enumerate() {
            let id = note_identifier(count).ok_or(PlanError::TooManyNotes)?;
            events.push((frame(note.on)?, true, note.pitch, id, note.velocity));
            events.push((frame(note.off)?, false, note.pitch, id, note.velocity));
        }
        // The order of the schedule: by frame, then the note-offs, so that a
        // key may start where it stops, then by key.
        events.sort_unstable_by_key(|&(frame, on, key, ..)| (frame, on, key));
        // A note-off is the last event, since it comes after its note-on.
        let last_off = events.last().map_or(0, |&(frame, ..)| frame);
        let events = events.into_iter().map(|(frame, on, key, note, velocity)| {
            let kind = if on {
                let velocity = f64::from(velocity) / f64::from(MAX_VELOCITY);
                EventKind::NoteOn {
                    note,
                    key,
                    velocity,
                }
            } else {
                EventKind::NoteOff { note, key }
            };
            (frame, kind)
        });
        Ok(Self {
            events: events.collect(),
            clock: SongClock::new(project, FREEZE_RATE),
            last_off,
        })
    }

    /// The frame of the last note-off, or 0 without notes.
    pub fn last_off(&self) -> u64 {
        self.last_off
    }

    /// The block from `start` on. It has at most `most` frames, ends at `end`
    /// at the latest, and has one tempo and at most [`MAX_EVENTS`] events. It
    /// has at least one frame if `most` is not 0 and `start` is before `end`.
    pub fn block(&self, start: u64, end: u64, most: usize) -> Block {
        let mut end = end.min(start.saturating_add(most as u64));
        if let Some(next) = self.clock.next_change(start) {
            end = end.min(next);
        }
        let first = self.events.partition_point(|(frame, _)| *frame < start);
        // At one frame there are at most as many offs and ons as keys, so this
        // event is at a later frame than `start`.
        if let Some((frame, _)) = self.events.get(first + MAX_EVENTS) {
            end = end.min(*frame);
        }
        let events = self.events[first..]
            .iter()
            .take_while(|(frame, _)| *frame < end);
        let events = events.map(|&(frame, kind)| Event {
            // A block is far shorter than this.
            frame: u32::try_from(frame - start).unwrap_or(u32::MAX),
            kind,
        });
        Block {
            frames: start..end,
            events: events.collect(),
            transport: transport(self.clock.song_at(start)),
        }
    }
}

/// CLAP's identifier of the note number `count`, counted from 0.
fn note_identifier(count: usize) -> Option<u32> {
    i32::try_from(count).ok().map(i32::unsigned_abs)
}

/// The song that a freeze sends, which always plays.
fn transport(song: Song) -> Transport {
    Transport {
        beats: song.beats,
        seconds: song.seconds,
        tempo: song.tempo,
        playing: true,
    }
}

/// How a freeze ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreezeEnd {
    /// The plugin was quiet.
    Quiet,
    /// The plugin was not quiet for long enough, so its sound was cut here
    /// without a fade.
    Cut,
}

/// How many frames a freeze renders. They depend only on the notes of the
/// track, on the sound and on limits, as the freeze of a track does not
/// change with any other track.
#[derive(Debug)]
pub struct End {
    /// Where the plugin starts to be quiet: after the last note-off and the
    /// last frame that is not quiet.
    quiet_from: u64,
    /// The frame after the last one that is not quiet.
    loud_end: u64,
    /// How many quiet frames end the freeze.
    quiet: u64,
    /// The most frames.
    most: u64,
}

impl End {
    /// `tail` frames can follow the last note-off, which is at most
    /// `longest`, and all frames are at most `longest`.
    pub fn new(last_off: u64, quiet: u64, tail: u64, longest: u64) -> Self {
        Self {
            quiet_from: last_off,
            loud_end: 0,
            quiet,
            most: last_off.saturating_add(tail).min(longest),
        }
    }

    /// The most frames that the freeze can have.
    pub fn most(&self) -> u64 {
        self.most
    }

    /// Where the freeze ends if the rest is quiet. No frame after it is
    /// needed.
    pub fn frames(&self) -> u64 {
        self.quiet_from.saturating_add(self.quiet).min(self.most)
    }

    /// Takes note of the sound from the frame `start` on.
    pub fn hear(&mut self, start: u64, sound: &[Frame]) {
        let is_loud = |frame: &Frame| frame.iter().any(|sample| sample.abs() > QUIET_LEVEL);
        if let Some(last) = sound.iter().rposition(is_loud) {
            self.loud_end = start + last as u64 + 1;
            self.quiet_from = self.quiet_from.max(self.loud_end);
        }
    }

    /// The number of frames to keep and how the freeze ended, once all of
    /// [`frames`](Self::frames) were heard. At least one frame is kept after
    /// a quiet end. Everything is kept when the sound is cut.
    pub fn result(&self) -> (u64, FreezeEnd) {
        if self.quiet_from.saturating_add(self.quiet) <= self.most {
            (self.loud_end.max(1), FreezeEnd::Quiet)
        } else {
            (self.most, FreezeEnd::Cut)
        }
    }
}

#[cfg(test)]
mod tests;
