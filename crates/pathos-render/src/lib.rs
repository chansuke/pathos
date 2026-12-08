//! The deterministic render of pathos (ADR 15): the note schedule of a
//! project, played by the devices of its tracks (ADR 38), and the stored
//! audio of its frozen tracks (ADR 41).
//!
//! The reference render of a project is the render of its frames from 0 on,
//! with every device reset before frame 0. It is the same however it is cut
//! into blocks, and since the arithmetic here and in `pathos-dsp` uses no
//! function of the platform's math library, the same bit for bit on every
//! platform.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use pathos_core::{
    AssetRef, CENTER_PAN, Event, MAX_PAN, MAX_TICK, PPQ, Project, TempoMap, Tick, UNITY_VOLUME,
};

pub use pathos_dsp::{DeviceEvent, FREQUENCIES, Frame};
use pathos_dsp::{Tone, Triangle};

pub use crate::audio::{
    Assets, Audio, AudioCache, AudioError, AudioProblem, Samples, at_rate, find,
};
use crate::live::every_track_heard;
pub use crate::live::{EventList, LISTED_EVENTS, Listed, Live, plugin_notes};
pub use crate::song::{Song, SongClock};
use crate::track::Frozen;
pub use crate::track::{Note, Track, TrackState};

mod audio;
mod live;
mod song;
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

/// The frames of a project, and what is missing from them.
#[derive(Clone, Debug, PartialEq)]
pub struct Render {
    pub frames: Vec<Frame>,
    /// The tracks of [`unfrozen_tracks`], which are silent in the frames.
    pub unfrozen: Vec<u64>,
}

/// The reference render: the first `frames` frames of the project at
/// `sample_rate`, with `assets` for its frozen tracks. Each track is weighted
/// by its volume (ADR 20) and placed by its pan (ADR 21), and all by the
/// master volume (ADR 24). An asset that is missing or cannot be converted to
/// the rate is an error, also one of a track that is not heard.
pub fn render(
    project: &Project,
    sample_rate: NonZeroU32,
    frames: usize,
    assets: &Assets,
) -> Result<Render, AudioError> {
    let score = Score::new(project, sample_rate, assets)?;
    Ok(Render {
        frames: score.first(frames),
        unfrozen: score.unfrozen,
    })
}

/// The tracks that would be heard but are silent, since they have a plugin
/// and are not frozen (ADR 41). One without notes counts too, since a plugin
/// can sound without them.
pub fn unfrozen_tracks(project: &Project) -> Vec<u64> {
    (0..project.track_count())
        .filter(|&track| {
            let plugin = project.plugin(track);
            plugin.is_some_and(|plugin| plugin.freeze.is_none()) && project.heard(track)
        })
        .collect()
}

/// The notes of a project at one sample rate, the devices that play them, and
/// the audio of its frozen tracks. It does not change; what a render keeps
/// from one frame to the next is a [`State`]. Playback builds a score off the
/// audio thread for each edit and renders its [tracks](Self::tracks) block by
/// block, each with a state that the scores share (ADR 39).
#[derive(Clone, Debug)]
pub struct Score {
    /// Each track of the project. They are added up in this order, which
    /// fixes the bits of each sample.
    tracks: Vec<Track>,
    /// The plugin of each track that has one and is not frozen.
    live: Vec<Option<Live>>,
    /// The frames that playback repeats, if any (ADR 22).
    looped: Option<Range<u64>>,
    /// The project's tempo changes, which place the beats.
    tempo: TempoMap,
    /// Where the song is at each frame, as a plugin hears it.
    clock: SongClock,
    rate: NonZeroU32,
    /// Whether a click sounds on every beat (ADR 23).
    metronome: bool,
    unfrozen: Vec<u64>,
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

/// The notes of each of `count` tracks in `events`, a schedule of the model,
/// for the tracks that `plays` picks. The others have none.
pub(crate) fn notes_of(
    events: Vec<Event>,
    count: u64,
    plays: impl Fn(u64) -> bool,
) -> Vec<Vec<Note>> {
    let mut notes = vec![Vec::new(); count as usize];
    let mut sounding = BTreeMap::new();
    let picked = |event: &Event| {
        let (Event::On { track, .. } | Event::Off { track, .. }) = event;
        plays(*track)
    };
    for event in events.into_iter().filter(picked) {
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
                // note-on comes before its note-off, so the note is sounding.
                let index = sounding
                    .remove(&(track, pitch))
                    .expect("a note-off follows the note-on of its note");
                notes[track as usize][index].off = sample;
            }
        }
    }
    notes
}

impl Score {
    /// A score with the audio of its frozen tracks from `assets`, converted
    /// to `sample_rate`.
    pub fn new(
        project: &Project,
        sample_rate: NonZeroU32,
        assets: &Assets,
    ) -> Result<Self, AudioError> {
        Self::cached(project, sample_rate, &mut AudioCache::default(), |asset| {
            find(assets, asset)
        })
    }

    /// A score like that of [`new`](Self::new). It takes the audio of its
    /// frozen tracks from the living scores made with the same `cache`, and
    /// asks `load` only for an asset that none of them has at this rate.
    pub fn cached<E: From<AudioError>>(
        project: &Project,
        sample_rate: NonZeroU32,
        cache: &mut AudioCache,
        mut load: impl FnMut(&AssetRef) -> Result<Arc<Audio>, E>,
    ) -> Result<Self, E> {
        cache.clean();
        // Exactly 1 at volume 1000, which leaves every level as it was before
        // the project had a master volume (ADR 24).
        let master = f32::from(project.master_volume()) / f32::from(UNITY_VOLUME);
        let count = project.track_count();
        let rate = sample_rate.get().into();
        // A plugin takes the place of the instrument, also while the track is
        // not frozen.
        let notes = notes_of(project.schedule(rate), count, |track| {
            project.plugin(track).is_none()
        });
        let is_live = |track| {
            let plugin = project.plugin(track);
            plugin.is_some_and(|plugin| plugin.freeze.is_none())
        };
        let live_notes = notes_of(every_track_heard(project).schedule(rate), count, is_live);
        let (tracks, live) = (0..)
            .zip(notes.into_iter().zip(live_notes))
            .map(|(track, (notes, live_notes))| {
                let gains = gains(project.track(track).unwrap_or_default());
                let levels = gains.map(|gain| gain * master);
                let heard = project.heard(track);
                let freeze = project.plugin(track).and_then(|plugin| plugin.freeze);
                let audio = freeze.map(|asset| cache.get(&asset, sample_rate, &mut load));
                let frozen = audio.transpose()?.map(|audio| Frozen {
                    audio,
                    levels,
                    heard,
                });
                let live = is_live(track).then_some(Live {
                    track: Track {
                        instrument: EventList,
                        notes: live_notes,
                        frozen: None,
                    },
                    levels,
                    heard,
                });
                let track = Track {
                    instrument: Triangle {
                        rate: sample_rate,
                        gains,
                        master,
                    },
                    notes,
                    frozen,
                };
                Ok((track, live))
            })
            .collect::<Result<_, E>>()?;
        Ok(Self {
            tracks,
            live,
            looped: None,
            tempo: project.tempo_map(),
            clock: SongClock::new(project, sample_rate),
            rate: sample_rate,
            metronome: false,
            unfrozen: unfrozen_tracks(project),
        })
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

    /// The song at `frame`, as a plugin hears it.
    pub fn song_at(&self, frame: u64) -> Song {
        self.clock.song_at(frame)
    }

    /// The first frame after `after` at which the tempo changes.
    pub fn next_tempo(&self, after: u64) -> Option<u64> {
        self.clock.next_change(after)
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

    /// The tracks, in the order in which they are added up. Playback renders
    /// each with a state that outlives the score (ADR 39).
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// The plugin of `track` and what it plays, if the track has a plugin
    /// that is not frozen. The score does not play it.
    pub fn live(&self, track: usize) -> Option<&Live> {
        self.live.get(track)?.as_ref()
    }

    /// The tracks of [`unfrozen_tracks`], which are silent in the score.
    pub fn unfrozen(&self) -> &[u64] {
        &self.unfrozen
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

    /// The first `frames` frames, from reset devices.
    pub fn first(&self, frames: usize) -> Vec<Frame> {
        let mut out = vec![[0.0; 2]; frames];
        self.render(&mut self.new_state(), 0, &mut out);
        out
    }

    /// Writes the frames from `start` on to `out`, and leaves `state`, which
    /// [`new_state`](Self::new_state) of this score made, as it is after
    /// them. Blocks rendered one after another join into the render of the
    /// whole. At a frame that does not follow the last one rendered, as at
    /// the end of a loop, the notes that sound are released and their tails
    /// ring on, unless the state was [`reset`](Self::reset).
    pub fn render(&self, state: &mut State, start: u64, out: &mut [Frame]) {
        out.fill([0.0; 2]);
        for (track, state) in self.tracks.iter().zip(&mut state.tracks) {
            track.add(state, start, out);
        }
        self.add_clicks(start, out);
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
