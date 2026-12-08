//! What the audio thread does each block, apart from the device: take the
//! newest snapshot, follow the transport and render the frames (ADR 18,
//! ADR 39).

#[cfg(loom)]
use loom::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
#[cfg(not(loom))]
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use pathos_render::{Frame, Score, Track, TrackState};

use crate::handoff::Player;
use crate::live::{LiveEnds, LiveState};
use crate::state::{StateCell, States};

/// The most frames rendered at once. A longer block is rendered in parts, so
/// the buffer is allocated once, before playback starts.
const CHUNK: usize = 4096;

const NO_SEEK: u64 = u64::MAX;

/// Play, stop and seek, set by the UI thread and followed by the audio thread
/// at the start of each block, and what the audio thread reports back: the
/// frame it has reached and the meter.
#[derive(Debug)]
pub struct Transport {
    playing: AtomicBool,
    /// The frame to continue from, or `NO_SEEK`. A later seek replaces an
    /// earlier one the audio thread has not yet followed.
    seek: AtomicU64,
    position: AtomicU64,
    /// The bits of the loudest sample of each channel of the song since the
    /// UI thread last took them (ADR 25). The bits of non-negative floats are
    /// in the order of their values, so the larger bits are the louder peak.
    peaks: [AtomicU32; 2],
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            playing: AtomicBool::new(false),
            seek: AtomicU64::new(NO_SEEK),
            position: AtomicU64::new(0),
            peaks: [AtomicU32::new(0), AtomicU32::new(0)],
        }
    }
}

impl Transport {
    /// Starts playback. The `Release` store pairs with the `Acquire` load in
    /// [`begin_block`](Self::begin_block), so any [`seek`](Self::seek) written
    /// before `play` is visible once playback is observed.
    pub fn play(&self) {
        self.playing.store(true, Ordering::Release);
    }

    pub fn stop(&self) {
        self.playing.store(false, Ordering::Relaxed);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn seek(&self, frame: u64) {
        // A store would do, but loom lets a later swap in `begin_block` miss a
        // plain store (https://github.com/tokio-rs/loom/issues/254).
        self.seek.swap(frame.min(NO_SEEK - 1), Ordering::Relaxed);
    }

    /// Reads whether playback is running and consumes any pending seek for the
    /// audio thread's next block.
    ///
    /// Loads `playing` with `Acquire` before swapping `seek`, pairing with
    /// [`play`](Self::play)'s `Release` store so a seek made before `play` is
    /// always followed when `playing` is observed as `true`.
    pub fn begin_block(&self) -> (bool, Option<u64>) {
        let playing = self.playing.load(Ordering::Acquire);
        let seek = if self.seek.load(Ordering::Relaxed) != NO_SEEK {
            self.seek.swap(NO_SEEK, Ordering::Relaxed)
        } else {
            NO_SEEK
        };
        (playing, (seek != NO_SEEK).then_some(seek))
    }

    /// The frame that plays next, as of the last block.
    pub fn position(&self) -> u64 {
        self.position.load(Ordering::Relaxed)
    }

    /// The loudest sample of each channel of the song played since the last
    /// call, leaving silence for the next one (ADR 25).
    pub fn take_peaks(&self) -> Frame {
        self.peaks
            .each_ref()
            .map(|peak| f32::from_bits(peak.swap(0, Ordering::Relaxed)))
    }

    /// Raises the peaks to the loudest sample of each channel of `frames`.
    /// Called by the audio thread after rendering each block of the song
    /// (ADR 25).
    pub fn meter(&self, frames: &[Frame]) {
        let mut loudest = [0.0f32; 2];
        for frame in frames {
            for (loudest, sample) in loudest.iter_mut().zip(frame) {
                *loudest = loudest.max(sample.abs());
            }
        }
        for (peak, loudest) in self.peaks.iter().zip(loudest) {
            peak.fetch_max(loudest.to_bits(), Ordering::Relaxed);
        }
    }
}

/// What the UI thread hands to the audio thread: a score, and for each of its
/// tracks a state that it shares with the other snapshots that contain the
/// track (ADR 39).
///
/// The scores share the audio of frozen tracks too (ADR 41). The audio thread
/// only reads it through the snapshot it plays, and never clones or drops a
/// reference to it. The UI thread frees every snapshot (ADR 18), and with the
/// last one that refers to some audio, the audio. The same holds for the
/// state of the plugin of a track that is not frozen (ADR 41).
pub struct Snapshot {
    score: Score,
    tracks: Vec<SharedState>,
    /// For each track, the state of its plugin and its latency, if it plays
    /// live.
    live: Vec<Option<(std::sync::Arc<StateCell<LiveState>>, u32)>>,
}

struct SharedState {
    // Not a loom `Arc`, as in `States`: the audio thread only reads through it.
    state: std::sync::Arc<StateCell<TrackState>>,
    /// Whether the notes that sounded when the snapshot was first played were
    /// checked against its score.
    checked: bool,
}

impl Snapshot {
    /// A snapshot that plays `score` on with the states of the last snapshots
    /// made with the same `states`. These must all be of one sample rate, and
    /// be published to one [`Engine`] in the order in which they are made.
    pub fn new(score: Score, states: &mut States<TrackState>) -> Self {
        Self::with_live(score, states, &mut LiveEnds::default())
    }

    /// A snapshot like that of [`new`](Self::new), which also plays the
    /// live plugins of `live`, made with the same states, at their
    /// latencies.
    pub fn with_live(score: Score, states: &mut States<TrackState>, live: &mut LiveEnds) -> Self {
        let tracks = states
            .of(score.tracks(), Track::new_state)
            .into_iter()
            .map(|state| SharedState {
                state,
                checked: false,
            })
            .collect();
        let live = live.of(score.tracks().len());
        Self {
            score,
            tracks,
            live,
        }
    }

    /// Resets the state of every track and stops the blocks of every live
    /// plugin.
    fn reset(&self) {
        for (track, shared) in self.score.tracks().iter().zip(&self.tracks) {
            if let Some(mut state) = shared.state.take() {
                track.reset(&mut state);
            }
        }
        self.stop_live();
    }

    fn stop_live(&self) {
        for (state, _) in self.live.iter().flatten() {
            if let Some(mut state) = state.take() {
                state.stop();
            }
        }
    }

    /// The frames to wait at a start for the live plugins that are heard:
    /// the longest of their leads.
    fn hold(&self) -> u64 {
        let leads = self.live.iter().enumerate().filter_map(|(track, live)| {
            let (state, latency) = live.as_ref()?;
            self.score.live(track).filter(|plugin| plugin.heard)?;
            state.take()?.lead(*latency)
        });
        leads.max().unwrap_or(0)
    }

    /// Pulls the next frames of each live plugin that is heard into `live`,
    /// while the hearing head is at `start` and stays there for `hold` more
    /// frames, and adds them to `mix` at their levels. Stops the blocks of
    /// the others.
    fn pull_live(&self, start: u64, hold: u64, live: &mut [Frame], mut mix: Option<&mut [Frame]>) {
        for (track, shared) in self.live.iter().enumerate() {
            let Some((state, latency)) = shared else {
                continue;
            };
            let Some(mut state) = state.take() else {
                continue;
            };
            let Some(plugin) = self.score.live(track).filter(|plugin| plugin.heard) else {
                state.stop();
                continue;
            };
            state.pull(plugin, &self.score, *latency, start, hold, live);
            for (out, sound) in mix.iter_mut().flat_map(|mix| mix.iter_mut()).zip(&*live) {
                for ((out, sound), level) in out.iter_mut().zip(sound).zip(plugin.levels) {
                    *out += sound * level;
                }
            }
        }
    }

    /// Writes the frames of the song from `start` on to `out`, as
    /// [`Score::render`] does. A track whose state is taken is silent. Before
    /// this snapshot first plays a track, it releases the notes that sound
    /// and that its score does not have. Those that its score added before
    /// `start` do not sound, as after a seek.
    fn render_song(&mut self, start: u64, out: &mut [Frame]) {
        out.fill([0.0; 2]);
        for (track, shared) in self.score.tracks().iter().zip(&mut self.tracks) {
            if let Some(mut state) = shared.state.take() {
                if !shared.checked {
                    track.release_missing(&mut state);
                    shared.checked = true;
                }
                track.add(&mut state, start, out);
            }
        }
    }
}

/// The audio thread's state.
pub struct Engine {
    player: Player<Snapshot>,
    transport: Arc<Transport>,
    position: u64,
    frames: Box<[Frame]>,
    /// The frames of one live plugin, before they are added.
    live: Box<[Frame]>,
    /// The frames of silence before the song goes on, while the live
    /// plugins get their first blocks.
    hold: u64,
    /// Whether the song played in the last block. If not, it starts with a
    /// hold.
    playing: bool,
}

impl Engine {
    pub fn new(player: Player<Snapshot>, transport: Arc<Transport>) -> Self {
        let silence = || vec![[0.0; 2]; CHUNK].into_boxed_slice();
        Self {
            player,
            transport,
            position: 0,
            frames: silence(),
            live: silence(),
            hold: 0,
            playing: false,
        }
    }

    /// Fills `out`, whose frames each have `channels` samples, with the next
    /// frames of the newest snapshot: the left and the right channel in the
    /// first two, silence in any further one, and the mean of both on a
    /// device with one channel (ADR 21). A note that sounds goes on with a new
    /// snapshot that has it on the same frames, and is released with any
    /// other (ADR 39). A seek resets every device. When the playhead reaches
    /// the end of the score's loop, it continues from the loop's start within
    /// the same block: the notes that sound are released, and their tails ring
    /// on (ADR 22, ADR 38). It fills `out` with silence without advancing the
    /// playhead while stopped, before a snapshot is published, or when
    /// `channels` is zero. It does not wait, allocate or free.
    ///
    /// The live plugins that are heard add what they give for the same
    /// frames (ADR 41). When the song starts, also after a seek, it waits
    /// in silence for the longest of their leads, while they get their
    /// first blocks. A plugin that is not heard gets no blocks.
    pub fn fill(&mut self, out: &mut [f32], channels: usize) {
        let (playing, seek) = self.transport.begin_block();
        let snapshot = self.player.current();
        if let Some(frame) = seek {
            self.position = frame;
            if let Some(snapshot) = &snapshot {
                snapshot.reset();
            }
            self.playing = false;
        }
        match snapshot {
            Some(snapshot) if playing && channels > 0 => {
                if !self.playing {
                    self.hold = snapshot.hold();
                    self.playing = true;
                }
                let looped = snapshot.score.looped_frames();
                let mut out = out;
                while out.len() >= channels {
                    let mut count = (out.len() / channels).min(CHUNK);
                    let held = self.hold > 0;
                    if held {
                        count = count.min(self.hold.min(CHUNK as u64) as usize);
                    } else if let Some(looped) = &looped
                        && self.position < looped.end
                    {
                        // Stop at the end of the loop if the playhead is
                        // before it.
                        count = count.min((looped.end - self.position) as usize);
                    }
                    debug_assert!(count > 0, "each turn takes a frame, so the loop ends");
                    let (block, rest) = out.split_at_mut(count * channels);
                    out = rest;
                    let frames = &mut self.frames[..count];
                    let live = &mut self.live[..count];
                    if held {
                        // Everything is silent, and the live plugins get
                        // their blocks ready.
                        frames.fill([0.0; 2]);
                        snapshot.pull_live(self.position, self.hold, live, None);
                    } else {
                        snapshot.render_song(self.position, frames);
                        snapshot.pull_live(self.position, 0, live, Some(frames));
                        // The meter shows the song, not the metronome (ADR 25).
                        self.transport.meter(frames);
                        snapshot.score.add_clicks(self.position, frames);
                    }
                    for (out, &[left, right]) in block.chunks_mut(channels).zip(frames.iter()) {
                        match out {
                            [mono] => *mono = (left + right) * 0.5,
                            [out_left, out_right, rest @ ..] => {
                                *out_left = left;
                                *out_right = right;
                                rest.fill(0.0);
                            }
                            [] => {}
                        }
                    }
                    if held {
                        self.hold -= count as u64;
                        continue;
                    }
                    self.position += count as u64;
                    if let Some(looped) = &looped
                        && self.position == looped.end
                    {
                        self.position = looped.start;
                    }
                }
                // Samples short of a whole frame, which a device never asks for.
                out.fill(0.0);
            }
            snapshot => {
                if let Some(snapshot) = snapshot {
                    snapshot.stop_live();
                }
                self.playing = false;
                out.fill(0.0);
            }
        }
        self.transport
            .position
            .store(self.position, Ordering::Relaxed);
    }
}
