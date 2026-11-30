//! The deterministic render of pathos (ADR 15): the note schedule of a
//! project, played by the devices of its tracks (ADR 38).
//!
//! The reference render of a project is the render of its frames from 0 on,
//! with every device reset before frame 0. It is the same however it is cut
//! into blocks, and since the arithmetic here and in `pathos-dsp` uses no
//! function of the platform's math library, the same bit for bit on every
//! platform.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::ops::Range;

use pathos_core::{
    CENTER_PAN, Event, MAX_PAN, MAX_TICK, PPQ, Project, TempoMap, Tick, UNITY_VOLUME,
};

pub use pathos_dsp::{FREQUENCIES, Frame};
use pathos_dsp::{Tone, Triangle};

use crate::track::{Note, Track, TrackState};

mod track;
pub mod wav;

/// The beats in a bar, as the window draws them, until a project has a meter.
const BEATS_PER_BAR: u64 = 4;

/// The last beat that can click: beats lie on the ticks a clip may reach.
const LAST_BEAT: u64 = MAX_TICK / PPQ;

/// The pitches of the metronome's click on the first beat of a bar and on the
/// other beats: A6 and A5.
const DOWNBEAT_PITCH: usize = 93;
const BEAT_PITCH: usize = 81;

/// The level of a click, below a note at full velocity.
const CLICK_LEVEL: f32 = 0.5;

/// The reference render: the first `frames` frames of the project at
/// `sample_rate`. Each track is weighted by its volume (ADR 20) and placed by
/// its pan (ADR 21), and every note by the master volume (ADR 24).
pub fn render(project: &Project, sample_rate: NonZeroU32, frames: usize) -> Vec<Frame> {
    let score = Score::new(project, sample_rate);
    let mut out = vec![[0.0; 2]; frames];
    score.render(&mut score.new_state(), 0, &mut out);
    out
}

/// The notes of a project at one sample rate and the devices that play them.
/// It does not change; what a render keeps from one frame to the next is a
/// [`State`]. Playback builds a score off the audio thread for each edit and
/// renders it block by block (ADR 18).
#[derive(Clone, Debug)]
pub struct Score {
    /// Each track of the project. They are added up in this order, which
    /// fixes the bits of each sample.
    tracks: Vec<Track>,
    /// The frames that playback repeats, if any (ADR 22).
    looped: Option<Range<u64>>,
    /// The project's tempo changes, which place the beats.
    tempo: TempoMap,
    rate: NonZeroU32,
    /// Whether a click sounds on every beat (ADR 23).
    metronome: bool,
}

/// What a render of a [`Score`] keeps from one frame to the next: for each
/// track, the state of its device and the notes that sound.
#[derive(Clone, Debug)]
pub struct State {
    tracks: Vec<TrackState>,
}

/// The gains of a track in the left and the right channel: its volume, and a
/// linear balance that is 1 in both channels at the center (ADR 21). At volume
/// 1000 and the center both are exactly 1, which leaves a level as it was
/// before tracks had a volume and a pan.
fn gains(track: pathos_core::Track) -> Frame {
    let volume = f32::from(track.volume) / f32::from(UNITY_VOLUME);
    let center = f32::from(CENTER_PAN);
    let left = (f32::from(MAX_PAN - track.pan) / center).min(1.0);
    let right = (f32::from(track.pan) / center).min(1.0);
    [volume * left, volume * right]
}

impl Score {
    pub fn new(project: &Project, sample_rate: NonZeroU32) -> Self {
        // Exactly 1 at volume 1000, which leaves every level as it was before
        // the project had a master volume (ADR 24).
        let master = f32::from(project.master_volume()) / f32::from(UNITY_VOLUME);
        let mut notes = vec![Vec::new(); project.track_count() as usize];
        let mut sounding = BTreeMap::new();
        for event in project.schedule(sample_rate.get().into()) {
            match event {
                Event::On {
                    sample,
                    track,
                    pitch,
                    velocity,
                } => {
                    let notes = &mut notes[track as usize];
                    sounding.insert((track, pitch), notes.len());
                    notes.push(Note {
                        on: sample,
                        off: sample,
                        pitch,
                        velocity,
                    });
                }
                Event::Off {
                    sample,
                    track,
                    pitch,
                } => {
                    // Notes of one pitch on one track never overlap, and a
                    // note-on comes before its note-off, so the note is
                    // sounding.
                    let index = sounding
                        .remove(&(track, pitch))
                        .expect("a note-off follows the note-on of its note");
                    notes[track as usize][index].off = sample;
                }
            }
        }
        let tracks = (0..)
            .zip(notes)
            .map(|(track, notes)| Track {
                instrument: Triangle {
                    rate: sample_rate,
                    gains: gains(project.track(track).unwrap_or_default()),
                    master,
                },
                notes,
            })
            .collect();
        Self {
            tracks,
            looped: None,
            tempo: project.tempo_map(),
            rate: sample_rate,
            metronome: false,
        }
    }

    /// The score, whose playback repeats `ticks` (ADR 22). The range is turned
    /// into frames as the schedule turns ticks into samples, so it stays on
    /// the beat at any tempo. An empty range does not loop.
    pub fn looped(self, ticks: Range<Tick>) -> Self {
        let frame = |tick| u64::try_from(self.frame_of(tick)).unwrap_or(u64::MAX);
        let frames = frame(ticks.start)..frame(ticks.end);
        Self {
            looped: (!frames.is_empty()).then_some(frames),
            ..self
        }
    }

    /// The score with a click on every beat, higher on the first beat of each
    /// bar (ADR 23).
    pub fn with_metronome(self) -> Self {
        Self {
            metronome: true,
            ..self
        }
    }

    fn frame_of(&self, tick: Tick) -> u128 {
        self.tempo.sample_of(self.rate.get().into(), tick)
    }

    /// Adds the click of `beat` to `out`, which holds the frames from `start`
    /// on. It starts on the frame of the beat and lasts 20 ms, or up to the
    /// next beat if that comes sooner.
    fn add_click(&self, beat: u64, start: u64, out: &mut [Frame]) {
        let on = self.frame_of(beat * PPQ);
        // The beat after the last one has a frame, though it does not click.
        let next = self.frame_of((beat + 1) * PPQ);
        let longest = u64::from((self.rate.get() / 50).max(1));
        let length = u64::try_from(next - on).map_or(longest, |length| length.min(longest));
        let pitch = if beat.is_multiple_of(BEATS_PER_BAR) {
            DOWNBEAT_PITCH
        } else {
            BEAT_PITCH
        };
        // One of the two is 0: the frames of `out` before the click, or those
        // of the click before `out`.
        let before = on.saturating_sub(start.into());
        let elapsed = u128::from(start).saturating_sub(on);
        if let (Ok(before), Ok(elapsed)) = (usize::try_from(before), u64::try_from(elapsed))
            && let Some(out) = out.get_mut(before..)
        {
            Tone::new(FREQUENCIES[pitch], self.rate, elapsed, length).add([CLICK_LEVEL; 2], out);
        }
    }

    /// The last beat on or before `frame`, found by bisection since beats are
    /// in the order of their frames. Beat 0 is on frame 0.
    fn beat_at(&self, frame: u128) -> u64 {
        let (mut beat, mut after) = (0, LAST_BEAT + 1);
        while after - beat > 1 {
            let middle = beat + (after - beat) / 2;
            if self.frame_of(middle * PPQ) <= frame {
                beat = middle;
            } else {
                after = middle;
            }
        }
        beat
    }

    /// The frames that playback repeats, if any.
    pub fn looped_frames(&self) -> Option<Range<u64>> {
        self.looped.clone()
    }

    /// A reset state for this score. It holds all the memory that rendering
    /// needs, so nothing below allocates, and the audio thread can call it.
    pub fn new_state(&self) -> State {
        State {
            tracks: self.tracks.iter().map(Track::new_state).collect(),
        }
    }

    /// Resets every device, as before frame 0 and at a seek. Nothing that
    /// sounds is heard any longer, not even its tail, and a note that started
    /// before the next frame to be rendered is not heard either.
    pub fn reset(&self, state: &mut State) {
        for (track, state) in self.tracks.iter().zip(&mut state.tracks) {
            track.reset(state);
        }
    }

    /// Releases the notes that sound, as at the end of a loop. Their tails
    /// ring on over the next frames, whichever those are.
    pub fn release(&self, state: &mut State) {
        for (track, state) in self.tracks.iter().zip(&mut state.tracks) {
            track.release(state);
        }
    }

    /// Writes the frames from `start` on to `out`, and leaves `state`, which
    /// [`new_state`](Self::new_state) of this score made, as it is after
    /// them. Blocks rendered one after another join into the render of the
    /// whole. Before a frame that does not follow the last one rendered,
    /// [`reset`](Self::reset) or [`release`](Self::release) the state.
    pub fn render(&self, state: &mut State, start: u64, out: &mut [Frame]) {
        self.render_song(state, start, out);
        self.add_clicks(start, out);
    }

    /// [`Score::render`] without the metronome: the notes alone.
    pub fn render_song(&self, state: &mut State, start: u64, out: &mut [Frame]) {
        out.fill([0.0; 2]);
        for (track, state) in self.tracks.iter().zip(&mut state.tracks) {
            track.add(state, start.into(), out);
        }
    }

    /// Adds the metronome's clicks that sound in `out`, which holds the frames
    /// from `start` on, if the metronome is on. A click depends only on its
    /// beat, so it needs no state. Each turn moves to a later frame, so a
    /// block takes at most as many turns as it has frames, however close the
    /// beats are.
    pub fn add_clicks(&self, start: u64, out: &mut [Frame]) {
        if !self.metronome {
            return;
        }
        let end = u128::from(start) + out.len() as u128;
        let mut frame = u128::from(start);
        while frame < end {
            let beat = self.beat_at(frame);
            self.add_click(beat, start, out);
            if beat == LAST_BEAT {
                break;
            }
            frame = self.frame_of((beat + 1) * PPQ);
        }
    }
}
