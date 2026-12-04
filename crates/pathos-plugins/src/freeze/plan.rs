//! The blocks of a freeze, and where it ends. This starts no process.

use std::ops::Range;

use pathos_core::{Command, EditError, MAX_PITCH, MAX_VELOCITY, PPQ, Project};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::MAX_EVENTS;

use super::FREEZE_RATE;

const RATE: u64 = FREEZE_RATE.get() as u64;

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

/// A tempo from a frame of the song on.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tempo {
    /// The frame nearest to the change, as the schedule rounds it.
    frame: u64,
    tick: u64,
    us_per_quarter: u64,
    /// [`PPQ`] times the microseconds from the start to the exact change.
    start: u128,
}

/// What a plugin gets to play a track, at [`FREEZE_RATE`].
#[derive(Debug, PartialEq)]
pub struct Plan {
    /// The note events with their frames, in the order of the schedule.
    events: Vec<(u64, EventKind)>,
    tempo: Vec<Tempo>,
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
    /// The frames are those of the schedule of the model. The mixer does not
    /// matter: the schedule is that of the track alone and unmuted.
    pub fn new(project: &Project, track: u64, longest: u64) -> Result<Self, PlanError> {
        let alone = |project: &Project, command| {
            let applied = project.apply(0, command).map_err(PlanError::Edit)?;
            Ok::<_, PlanError>(applied.0)
        };
        let muted = false;
        let heard = alone(project, Command::SetTrackMute { track, muted })?;
        let heard = alone(&heard, Command::SetTrackSolo { track, solo: true })?;
        let mut events = Vec::new();
        let mut last_off = 0;
        // The identifier of the note that sounds on each key.
        let mut sounding = [0; MAX_PITCH as usize + 1];
        let mut notes = 0;
        for event in heard.schedule(RATE) {
            let frame = |sample: u128| {
                let frame = u64::try_from(sample).ok().filter(|frame| *frame <= longest);
                frame.ok_or(PlanError::TooLong)
            };
            match event {
                pathos_core::Event::On {
                    sample,
                    track: on,
                    pitch: key,
                    velocity,
                } if on == track => {
                    let note = note_identifier(notes).ok_or(PlanError::TooManyNotes)?;
                    notes += 1;
                    sounding[usize::from(key)] = note;
                    let velocity = f64::from(velocity) / f64::from(MAX_VELOCITY);
                    let kind = EventKind::NoteOn {
                        note,
                        key,
                        velocity,
                    };
                    events.push((frame(sample)?, kind));
                }
                pathos_core::Event::Off {
                    sample,
                    track: off,
                    pitch: key,
                } if off == track => {
                    last_off = frame(sample)?;
                    let note = sounding[usize::from(key)];
                    events.push((last_off, EventKind::NoteOff { note, key }));
                }
                _ => {}
            }
        }
        Ok(Self {
            events,
            tempo: tempo(project),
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
        let later = self.tempo.partition_point(|tempo| tempo.frame <= start);
        if let Some(next) = self.tempo.get(later) {
            end = end.min(next.frame);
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
            transport: transport(&self.tempo[..later], start),
        }
    }
}

/// CLAP's identifier of the note number `count`, counted from 0.
fn note_identifier(count: usize) -> Option<u32> {
    i32::try_from(count).ok().map(i32::unsigned_abs)
}

/// The tempo changes with their frames. More than one can be at a frame.
fn tempo(project: &Project) -> Vec<Tempo> {
    let map = project.tempo_map();
    let mut changes: Vec<Tempo> = Vec::with_capacity(project.tempo().len());
    for change in project.tempo() {
        let start = changes.last().map_or(0, |before| {
            let ticks = u128::from(change.tick - before.tick);
            before.start + ticks * u128::from(before.us_per_quarter)
        });
        changes.push(Tempo {
            // No freeze is so long that it reaches such a frame.
            frame: u64::try_from(map.sample_of(RATE, change.tick)).unwrap_or(u64::MAX),
            tick: change.tick,
            us_per_quarter: change.us_per_quarter,
            start,
        });
    }
    changes
}

/// The song at `frame`, whose tempo is the last of `tempo`. The numbers are
/// whole up to the last division, so nothing adds up over a long song.
fn transport(tempo: &[Tempo], frame: u64) -> Transport {
    let tempo = tempo.last().expect("every project has a tempo at tick 0");
    let ppq = u128::from(PPQ);
    let rate = u128::from(RATE);
    // Both are in microseconds times `PPQ` times the rate. The exact change
    // can be up to half a frame after `frame`. The song is at the change
    // then, so that its position never goes back.
    let since = (u128::from(frame) * 1_000_000 * ppq).saturating_sub(tempo.start * rate);
    let quarter = u128::from(tempo.us_per_quarter) * ppq * rate;
    let beats = u128::from(tempo.tick) * quarter + since * ppq;
    Transport {
        beats: beats as f64 / (quarter * ppq) as f64,
        seconds: frame as f64 / RATE as f64,
        tempo: 60_000_000.0 / tempo.us_per_quarter as f64,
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
