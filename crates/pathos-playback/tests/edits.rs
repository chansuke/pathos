//! What an edit during playback does to the notes that sound (ADR 39) and to
//! frozen audio (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]
#![cfg(not(loom))]

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use pathos_core::{
    AssetRef, Command, ContentHash, Edit, Event, History, PPQ, PluginFormat, PluginIdentifier,
    Project, Tick,
};
use pathos_playback::engine::{Engine, Snapshot, Transport};
use pathos_playback::handoff::{Publisher, handoff};
use pathos_playback::state::States;
use pathos_render::{
    Assets, Audio, AudioCache, AudioError, FREQUENCIES, Frame, Samples, Score, Track, TrackState,
    find,
};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

/// At 120 BPM a beat lasts 4000 frames.
const RATE: NonZeroU32 = NonZeroU32::new(8000).unwrap();

/// The frames over which a released note fades out: 5 ms.
const FADE: usize = 40;

/// Blocks of these sizes cut the edits and the events in different ways. The
/// last is longer than the engine renders at once.
const BLOCKS: [usize; 4] = [1, 64, 441, 5000];

/// How often the generated steps must reach each rule.
const MIN_HITS: usize = 30;

/// The audio that the tests freeze tracks to: noise of different lengths, the
/// first and the third stereo, at the rate of playback.
static ASSETS: LazyLock<Assets> = LazyLock::new(|| {
    let mut value = 1u32;
    let mut noise = |count| -> Vec<f32> {
        let next = || {
            value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (value >> 8) as f32 / 8_388_608.0 - 1.0
        };
        std::iter::repeat_with(next).take(count).collect()
    };
    let samples = [
        Samples::Stereo(noise(2 * 20_000).as_chunks().0.to_vec()),
        Samples::Mono(noise(3_000).as_chunks().0.to_vec()),
        Samples::Stereo(noise(2 * 500).as_chunks().0.to_vec()),
    ];
    let audio = samples.map(|samples| {
        Arc::new(Audio {
            rate: RATE,
            samples,
        })
    });
    (0..).map(hash).zip(audio).collect()
});

/// The hash of the asset `index`. The render takes a hash as a name.
fn hash(index: u8) -> ContentHash {
    ContentHash::from_bytes([index; 32])
}

/// The frames that a track frozen to the asset `index` plays.
fn stored(hash: ContentHash) -> Vec<Frame> {
    match &ASSETS[&hash].samples {
        Samples::Mono(frames) => frames.iter().map(|&[sample]| [sample; 2]).collect(),
        Samples::Stereo(frames) => frames.clone(),
    }
}

fn set_plugin(track: u64) -> Command {
    Command::SetPlugin {
        track,
        format: PluginFormat::Vst3,
        identifier: PluginIdentifier::new("synth").unwrap(),
    }
}

/// Freezes `track` to the asset `index`.
fn freeze(track: u64, index: u8) -> Command {
    Command::FreezeTrack {
        track,
        hash: hash(index),
        frames: stored(hash(index)).len() as u64,
        rate: RATE.get().into(),
        channels: if index == 1 { 1 } else { 2 },
    }
}

/// A project with its playback, as the window holds them.
struct Window {
    audio: AudioCache,
    /// How often an asset was loaded.
    loads: usize,
    history: History,
    looped: Option<Range<Tick>>,
    metronome: bool,
    states: States<TrackState>,
    publisher: Publisher<Snapshot>,
    transport: Arc<Transport>,
    engine: Engine,
}

impl Window {
    /// Plays the project that `commands` make.
    fn new(commands: &[Command]) -> Self {
        let (publisher, player) = handoff();
        let transport = Arc::new(Transport::default());
        let mut window = Self {
            audio: AudioCache::default(),
            loads: 0,
            history: History::default(),
            looped: None,
            metronome: false,
            states: States::default(),
            publisher,
            transport: transport.clone(),
            engine: Engine::new(player, transport),
        };
        window.apply(commands);
        window.publish();
        window.transport.play();
        window
    }

    fn apply(&mut self, commands: &[Command]) {
        for &command in commands {
            assert!(self.edit(Edit::Apply(command)), "{command:?}");
        }
    }

    fn undo(&mut self, times: usize) {
        assert!((0..times).all(|_| self.edit(Edit::Undo)));
    }

    fn redo(&mut self, times: usize) {
        assert!((0..times).all(|_| self.edit(Edit::Redo)));
    }

    /// Edits the project as the window does, and returns whether the edit was
    /// accepted.
    fn edit(&mut self, edit: Edit) -> bool {
        let accepted = self.history.edit(edit).is_ok();
        self.states.keep(self.project().track_count() as usize);
        accepted
    }

    fn project(&self) -> &Project {
        self.history.present()
    }

    fn score(&self) -> Score {
        self.with_settings(Score::new(self.project(), RATE, &ASSETS).unwrap())
    }

    /// `score` with the loop and the metronome of the window.
    fn with_settings(&self, mut score: Score) -> Score {
        if let Some(ticks) = &self.looped {
            score = score.looped(ticks.clone());
        }
        if self.metronome {
            score = score.with_metronome();
        }
        score
    }

    fn snapshot(&mut self) -> Snapshot {
        let load = |asset: &AssetRef| {
            self.loads += 1;
            find(&ASSETS, asset)
        };
        let project = self.history.present();
        let score = Score::cached::<AudioError>(project, RATE, &mut self.audio, load).unwrap();
        Snapshot::new(self.with_settings(score), &mut self.states)
    }

    fn publish(&mut self) {
        let snapshot = self.snapshot();
        self.publisher.publish(snapshot);
        self.publisher.collect();
    }

    /// Plays `frames` frames in blocks of `block`.
    fn play(&mut self, frames: usize, block: usize) -> Vec<Frame> {
        let mut out = vec![1.0; 2 * frames];
        for block in out.chunks_mut(2 * block) {
            self.engine.fill(block, 2);
        }
        out.chunks(2).map(|frame| [frame[0], frame[1]]).collect()
    }
}

fn add_clip(track: u64, start: Tick) -> Command {
    Command::AddClip {
        track,
        start,
        length: 4 * PPQ,
    }
}

fn add_note(id: u64, start: Tick, length: u64, pitch: u64, velocity: u64) -> Command {
    Command::AddNote {
        id,
        start,
        length,
        pitch,
        velocity,
    }
}

fn remove_note(id: u64, start: Tick, pitch: u64) -> Command {
    Command::RemoveNote { id, start, pitch }
}

/// Two tracks. On the first, a clip with a note on frames 0 up to 4000 and
/// another on 8000 up to 12000. On the second, a clip without notes.
fn two_tracks() -> Vec<Command> {
    vec![
        Command::AddTrack,
        Command::AddTrack,
        add_clip(0, 0),
        add_clip(1, 8 * PPQ),
        add_note(0, 0, PPQ, 60, 100),
        add_note(0, 2 * PPQ, PPQ, 64, 100),
    ]
}

/// `two_tracks`, `commands` and the render of their project.
fn after(commands: &[Command], frames: usize) -> Vec<Frame> {
    let window = Window::new(&[&two_tracks(), commands].concat());
    render(window.project(), RATE, frames)
}

/// The reference render of a project.
fn render(project: &Project, rate: NonZeroU32, frames: usize) -> Vec<Frame> {
    Score::new(project, rate, &ASSETS).unwrap().first(frames)
}

/// The render of `score` that starts at frame `start` from reset devices.
fn from_reset(score: &Score, start: u64, frames: usize) -> Vec<Frame> {
    let mut out = vec![[0.0; 2]; frames];
    score.render(&mut score.new_state(), start, &mut out);
    out
}

fn bits(frames: &[Frame]) -> Vec<[u32; 2]> {
    frames.iter().map(|frame| frame.map(f32::to_bits)).collect()
}

fn channel(frames: &[Frame], channel: usize) -> Vec<u32> {
    frames
        .iter()
        .map(|frame| frame[channel].to_bits())
        .collect()
}

/// Checks that `played` starts with `unreleased` faded out and is `rest`
/// after that, bit for bit.
fn assert_fades_into(played: &[Frame], unreleased: &[Frame], rest: &[Frame], what: &str) {
    for index in 0..FADE {
        let gain = (FADE - index) as f32 / FADE as f32;
        let (frame, faded) = (played[index], unreleased[index].map(|x| x * gain));
        assert!(
            (frame[0] - faded[0]).abs() < 1e-6 && (frame[1] - faded[1]).abs() < 1e-6,
            "{what}, frame {index}: {frame:?} is not {faded:?}"
        );
    }
    assert_eq!(bits(&rest[..FADE]), [[0; 2]; FADE], "{what}");
    assert!(
        bits(&played[FADE..]) == bits(&rest[FADE..]),
        "{what}: what follows the fade differs"
    );
}

/// The first track is heard on the left only and the second on the right
/// only, so the right channel shows the second alone.
#[test]
fn an_edit_of_one_track_leaves_the_sound_of_another() {
    let mut setup = two_tracks();
    setup.extend([
        Command::SetTrackPan { track: 0, pan: 0 },
        Command::SetTrackPan { track: 1, pan: 200 },
        Command::MoveClip {
            id: 1,
            track: 1,
            start: 0,
        },
        add_note(1, 0, 4 * PPQ, 67, 90),
        add_note(1, 100, PPQ, 71, 90),
    ]);
    for block in BLOCKS {
        let mut window = Window::new(&setup);
        let unedited = render(window.project(), RATE, 17_000);
        let mut played = window.play(1000, block);
        window.apply(&[remove_note(0, 0, 60)]);
        window.publish();
        played.extend(window.play(500, block));
        window.apply(&[add_note(0, 360, 480, 62, 127)]);
        window.publish();
        played.extend(window.play(1500, block));
        // Another track, with a note on frames 4000 up to 8000.
        window.apply(&[
            Command::AddTrack,
            Command::SetTrackPan { track: 2, pan: 0 },
            add_clip(2, 0),
            add_note(2, PPQ, PPQ, 50, 100),
        ]);
        window.publish();
        played.extend(window.play(2000, block));
        window.undo(4);
        window.publish();
        played.extend(window.play(1000, block));
        window.redo(4);
        window.publish();
        played.extend(window.play(11_000, block));
        assert!(
            channel(&played, 1) == channel(&unedited, 1),
            "block {block}: the second track changed"
        );
        assert!(channel(&played, 0) != channel(&unedited, 0));
        assert!(played[4500..5000].iter().any(|frame| frame[0] != 0.0));
        assert!(played[5000..8000].iter().all(|frame| frame[0] == 0.0));
    }
}

/// Each of these edits changes the pitch, the first or the last frame of the
/// note that sounds, or takes it from its track. It fades out, and what
/// follows is the render of the new project from reset devices: a version of
/// the note that started before the edit does not sound.
#[test]
fn a_note_that_an_edit_changes_fades_out() {
    let replace = |start, length, pitch| {
        let (remove, add) = (
            remove_note(0, 0, 60),
            add_note(0, start, length, pitch, 100),
        );
        vec![remove, add]
    };
    let edits = [
        ("delete", vec![remove_note(0, 0, 60)]),
        ("shorten", replace(0, PPQ / 2, 60)),
        ("shorten to before the edit", replace(0, 200, 60)),
        ("lengthen", replace(0, 2 * PPQ, 60)),
        ("move to before the edit", replace(100, PPQ - 100, 60)),
        ("move to after the edit", replace(PPQ / 2, PPQ / 2, 60)),
        ("repitch", replace(0, PPQ, 61)),
        ("delete the clip", vec![Command::DeleteClip { id: 0 }]),
        (
            "move the clip",
            vec![Command::MoveClip {
                id: 0,
                track: 0,
                start: PPQ,
            }],
        ),
        (
            "move the clip to another track",
            vec![Command::MoveClip {
                id: 0,
                track: 1,
                start: 0,
            }],
        ),
        (
            "split within the note",
            vec![Command::SplitClip {
                id: 0,
                tick: PPQ / 2,
            }],
        ),
        (
            "speed up",
            vec![Command::SetTempo {
                tick: 0,
                us_per_quarter: 250_000,
            }],
        ),
        (
            "slow down after the edit",
            vec![Command::SetTempo {
                tick: PPQ / 2,
                us_per_quarter: 1_000_000,
            }],
        ),
        (
            "mute",
            vec![Command::SetTrackMute {
                track: 0,
                muted: true,
            }],
        ),
        (
            "solo another track",
            vec![Command::SetTrackSolo {
                track: 1,
                solo: true,
            }],
        ),
        ("add a plugin", vec![set_plugin(0)]),
    ];
    let before = after(&[], 1000 + FADE);
    for (what, commands) in edits {
        for block in BLOCKS {
            let mut window = Window::new(&two_tracks());
            let start = window.play(1000, block);
            assert_eq!(bits(&start), bits(&before[..1000]));
            window.apply(&commands);
            window.publish();
            let played = window.play(30_000, block);
            let rest = from_reset(&window.score(), 1000, 30_000);
            let what = format!("{what}, block {block}");
            assert_fades_into(&played, &before[1000..], &rest, &what);
        }
    }
}

/// A note that keeps its track, its pitch and its frames goes on. The gains
/// are read while it sounds, so a change of them is heard at once, bit for
/// bit as in the render of the new project.
#[test]
fn a_note_that_an_edit_leaves_goes_on_with_the_new_gains() {
    let edits = [
        vec![],
        vec![Command::SetTrackVolume {
            track: 0,
            volume: 300,
        }],
        vec![Command::SetTrackPan { track: 0, pan: 30 }],
        vec![Command::SetMasterVolume { volume: 1700 }],
        vec![remove_note(0, 2 * PPQ, 64)],
        vec![add_note(0, PPQ, PPQ, 60, 80)],
        vec![add_note(0, PPQ / 2, PPQ, 59, 80)],
        vec![Command::SetTempo {
            tick: PPQ,
            us_per_quarter: 250_000,
        }],
        vec![Command::SplitClip { id: 0, tick: PPQ }],
        vec![remove_note(0, 0, 60), add_note(0, 0, PPQ, 60, 100)],
    ];
    let before = after(&[], 1000);
    for commands in edits {
        let expected = after(&commands, 20_000);
        for block in BLOCKS {
            let mut window = Window::new(&two_tracks());
            assert_eq!(bits(&window.play(1000, block)), bits(&before));
            window.apply(&commands);
            window.publish();
            assert!(
                bits(&window.play(19_000, block)) == bits(&expected[1000..]),
                "{commands:?}, block {block}"
            );
        }
    }
}

/// The velocity is read at the note-on: the note that sounds keeps its own,
/// and the new one is heard when the note starts again.
#[test]
fn a_new_velocity_is_heard_from_the_next_note_on() {
    let commands = [remove_note(0, 0, 60), add_note(0, 0, PPQ, 60, 10)];
    let (loud, quiet) = (after(&[], 4000), after(&commands, 4000));
    assert_ne!(bits(&loud), bits(&quiet));
    let mut window = Window::new(&two_tracks());
    window.looped = Some(0..2 * PPQ);
    window.publish();
    window.play(1000, 441);
    window.apply(&commands);
    window.publish();
    assert_eq!(bits(&window.play(3000, 441)), bits(&loud[1000..]));
    window.play(4000, 441);
    assert_eq!(bits(&window.play(4000, 441)), bits(&quiet));
}

#[test]
fn the_loop_and_the_metronome_leave_the_notes_that_sound() {
    let whole = after(&[], 4000);
    for block in BLOCKS {
        let mut window = Window::new(&two_tracks());
        let mut played = window.play(1000, block);
        // The clicks fall on the beats, so none sounds from here to the end.
        for (looped, metronome) in [
            (Some(0..2 * PPQ), false),
            (None, false),
            (None, true),
            (None, false),
            (Some(PPQ / 2..PPQ), true),
        ] {
            (window.looped, window.metronome) = (looped, metronome);
            window.publish();
            played.extend(window.play(600, block));
        }
        assert_eq!(bits(&played), bits(&whole), "block {block}");
    }
}

/// A note that an edit adds around the playhead does not sound, and one that
/// sounds next to it goes on.
#[test]
fn a_note_added_around_the_playhead_waits_for_its_next_note_on() {
    let whole = after(&[], 4000);
    let added = add_note(0, 0, PPQ, 72, 100);
    let mut window = Window::new(&two_tracks());
    window.play(1000, 64);
    window.apply(&[added]);
    window.publish();
    assert_eq!(bits(&window.play(3000, 64)), bits(&whole[1000..]));
    window.transport.seek(0);
    let both = after(&[added], 4000);
    assert_eq!(bits(&window.play(4000, 64)), bits(&both));
}

/// A new snapshot and a seek in one block: nothing of the old one is heard,
/// whether the engine can take the new snapshot in that block or only later.
#[test]
fn a_seek_resets_the_states_whichever_snapshot_is_played() {
    let commands = [
        remove_note(0, 2 * PPQ, 64),
        add_note(0, 3 * PPQ, PPQ / 2, 72, 100),
        Command::AddTrack,
    ];
    for block in BLOCKS {
        for seek_first in [false, true] {
            let mut window = Window::new(&two_tracks());
            window.play(1000, block);
            window.apply(&commands);
            if seek_first {
                window.transport.seek(2000);
            }
            window.publish();
            if !seek_first {
                window.transport.seek(2000);
            }
            let expected = from_reset(&window.score(), 2000, 20_000);
            assert_eq!(bits(&expected[..2000]), [[0; 2]; 2000]);
            assert!(bits(&window.play(20_000, block)) == bits(&expected));
        }

        // Without `collect`, the engine plays the snapshot it has for the
        // block that follows the seek, and the third one after that.
        let mut window = Window::new(&two_tracks());
        window.play(1, 1);
        window.publish();
        window.play(999, block);
        window.apply(&commands);
        let snapshot = window.snapshot();
        window.publisher.publish(snapshot);
        window.transport.seek(2000);
        let mut played = window.play(100, 100);
        window.publisher.collect();
        played.extend(window.play(19_900, block));
        let expected = from_reset(&window.score(), 2000, 20_000);
        assert!(bits(&played) == bits(&expected));
    }
}

/// While playback is stopped, the engine takes new snapshots but checks the
/// notes that sound only against the one that it plays next. So an edit that
/// was undone in the meantime leaves them.
#[test]
fn an_edit_while_stopped_is_heard_when_playback_goes_on() {
    let whole = after(&[], 4000);
    for undone in [false, true] {
        for block in BLOCKS {
            let mut window = Window::new(&two_tracks());
            window.play(1000, block);
            window.transport.stop();
            window.apply(&[remove_note(0, 0, 60)]);
            window.publish();
            assert_eq!(window.play(100, block), [[0.0; 2]; 100]);
            if undone {
                window.undo(1);
                window.publish();
                assert_eq!(window.play(100, block), [[0.0; 2]; 100]);
            }
            window.transport.play();
            let played = window.play(3000, block);
            if undone {
                assert_eq!(bits(&played), bits(&whole[1000..]));
            } else {
                assert_fades_into(&played, &whole[1000..], &[[0.0; 2]; 3000], "stopped");
            }

            // A seek while stopped leaves nothing to fade out.
            window.transport.seek(0);
            window.play(1000, block);
            window.transport.stop();
            window.apply(&[add_note(0, PPQ / 2, 10, 72, 100)]);
            window.publish();
            window.transport.seek(1000);
            window.play(100, block);
            window.transport.play();
            let expected = from_reset(&window.score(), 1000, 3000);
            assert_eq!(bits(&window.play(3000, block)), bits(&expected));
        }
    }
}

/// Undo removes a track while its note sounds, and redo brings both back. The
/// note is cut off, and does not sound again before its next note-on, whether
/// or not the engine played a snapshot without the track. The old state is
/// freed once no snapshot refers to it.
#[test]
fn a_track_that_comes_back_does_not_bring_its_old_sound() {
    let track = [
        Command::AddTrack,
        add_clip(1, 0),
        add_note(1, 0, 4 * PPQ, 67, 90),
    ];
    let first = [
        Command::AddTrack,
        add_clip(0, 0),
        add_note(0, 2 * PPQ, PPQ, 60, 100),
    ];
    for frames_without in [0, 500] {
        let mut window = Window::new(&first);
        window.apply(&track);
        window.publish();
        let played = window.play(1000, 64);
        assert!(played.iter().any(|frame| frame[0] != 0.0));
        let shared = |window: &mut Window| {
            let score = window.score();
            let states = window.states.of(score.tracks(), Track::new_state);
            states.iter().map(Arc::downgrade).collect::<Vec<_>>()
        };
        let old = shared(&mut window);
        assert!(old.iter().all(|state| state.upgrade().is_some()));

        window.undo(3);
        window.publish();
        assert_eq!(
            window.play(frames_without, 64),
            vec![[0.0; 2]; frames_without]
        );
        window.redo(3);
        window.publish();
        let start = 1000 + frames_without as u64;
        let expected = from_reset(&window.score(), start, 18_000);
        assert_eq!(bits(&expected[..5000]), [[0; 2]; 5000]);
        assert!(bits(&window.play(18_000, 64)) == bits(&expected));

        window.publisher.collect();
        let new = shared(&mut window);
        assert!(old[0].ptr_eq(&new[0]), "the first track stays");
        assert!(!old[1].ptr_eq(&new[1]), "the second track has a new state");
        assert!(old[0].upgrade().is_some());
        assert!(old[1].upgrade().is_none(), "the old state is freed");
        assert!(new[1].upgrade().is_some());
    }
}

/// The frames of the asset `index` from `start` on at unity gain, with
/// silence after its end.
fn frozen(index: u8, start: usize, frames: usize) -> Vec<Frame> {
    let stored = stored(hash(index));
    let frame = |frame| stored.get(frame).copied().unwrap_or_default();
    (start..start + frames).map(frame).collect()
}

/// A note that sounds when its track gets a plugin is released, also when the
/// track is frozen at once: the frozen frames play from the next one on, with
/// the fading note below them. Nothing of it is left after the fade. Without
/// its freeze, the track is silent at once. Without its plugin, it plays the
/// notes that start from then on, and not the one that started before. An
/// undo is an edit like the others.
#[test]
fn plugins_and_freezes_come_and_go_while_a_note_sounds() {
    let silence = |frames| vec![[0; 2]; frames];
    for block in BLOCKS {
        // The fade alone, from a plugin that is not frozen.
        let mut window = Window::new(&two_tracks());
        window.play(1000, block);
        window.apply(&[set_plugin(0)]);
        window.publish();
        let fade = window.play(500, block);
        assert!(fade[..FADE - 1].iter().all(|frame| frame[0] != 0.0));
        assert_eq!(bits(&fade[FADE..]), silence(500 - FADE));

        let mut window = Window::new(&two_tracks());
        window.play(1000, block);
        window.apply(&[set_plugin(0), freeze(0, 0)]);
        window.publish();
        let both = frozen(0, 1000, 500).into_iter().zip(&fade);
        let both: Vec<_> = both
            .map(|(frozen, fade)| [fade[0] + frozen[0], fade[1] + frozen[1]])
            .collect();
        assert_eq!(bits(&both[FADE..]), bits(&frozen(0, 1000, 500)[FADE..]));
        assert_eq!(bits(&window.play(500, block)), bits(&both));

        // The frames go on with another freeze, and stop without one.
        window.apply(&[freeze(0, 1)]);
        window.publish();
        assert_eq!(bits(&window.play(500, block)), bits(&frozen(1, 1500, 500)));
        window.apply(&[Command::SetPluginParameter {
            track: 0,
            id: 1,
            value: 2,
        }]);
        window.publish();
        assert_eq!(bits(&window.play(500, block)), silence(500));
        window.undo(1);
        window.publish();
        assert_eq!(bits(&window.play(500, block)), bits(&frozen(1, 2500, 500)));

        // The first note lasts up to frame 4000, and the second one starts on
        // frame 8000.
        window.apply(&[Command::RemovePlugin { track: 0 }]);
        window.publish();
        let played = window.play(17_000, block);
        assert_eq!(bits(&played[..5000]), silence(5000));
        assert_eq!(
            bits(&played),
            bits(&from_reset(&window.score(), 3000, 17_000))
        );
        assert!(played[5001..8000].iter().any(|frame| frame[0] != 0.0));
        window.undo(1);
        window.publish();
        assert_eq!(bits(&window.play(500, block)), silence(500));
        window.transport.seek(2900);
        assert_eq!(bits(&window.play(500, block)), bits(&frozen(1, 2900, 500)));
    }
}

/// The frozen track is heard on the right only and the others on the left
/// only. Edits of the other tracks, also ones that freeze them, leave every
/// sample of it as it was, and so do a muted and soloed one, a seek to the
/// playhead, and a loop.
#[test]
fn edits_of_other_tracks_leave_frozen_audio_as_it_was() {
    let right = Command::SetTrackPan { track: 1, pan: 200 };
    let mut setup = two_tracks();
    setup.extend([
        Command::SetTrackPan { track: 0, pan: 0 },
        right,
        Command::SetTrackVolume {
            track: 1,
            volume: 650,
        },
        set_plugin(1),
        freeze(1, 0),
    ]);
    let edits = [
        vec![remove_note(0, 2 * PPQ, 64)],
        vec![Command::AddTrack, Command::SetTrackPan { track: 2, pan: 0 }],
        vec![set_plugin(2), freeze(2, 0)],
        vec![set_plugin(0)],
        vec![freeze(0, 2)],
        vec![Command::RemovePlugin { track: 0 }],
        vec![Command::SetTrackMute {
            track: 2,
            muted: true,
        }],
    ];
    let expected: Vec<f32> = stored(hash(0))
        .iter()
        .map(|frame| 0.65 * frame[1])
        .collect();
    let check = |played: &[Frame], start: usize| {
        for (index, frame) in played.iter().enumerate() {
            let expected = expected.get(start + index).copied().unwrap_or(0.0);
            assert_eq!(frame[1].to_bits(), expected.to_bits(), "frame {index}");
        }
    };
    for block in BLOCKS {
        let mut window = Window::new(&setup);
        let mut played = window.play(1000, block);
        for commands in &edits {
            window.apply(commands);
            window.publish();
            played.extend(window.play(600, block));
        }
        window.undo(4);
        window.publish();
        window.transport.seek(played.len() as u64);
        played.extend(window.play(20_000, block));
        check(&played, 0);
        assert_eq!(window.loads, 2, "each piece of audio once");

        // Each pass of the loop starts with its first frame.
        window.looped = Some(PPQ / 2..PPQ);
        window.publish();
        window.transport.seek(1500);
        let played = window.play(2500 + 3 * 2000, block);
        check(&played[..2500], 1500);
        for pass in played[2500..].chunks(2000) {
            check(pass, 2000);
        }
    }
}

/// Many edits, mutes and solos of a frozen track and the others load its
/// audio once. Nothing keeps it when the last snapshot that plays it is
/// freed, which only the UI thread does: the engine keeps the one that it
/// retired until `collect`.
#[test]
fn audio_is_loaded_once_and_freed_by_the_ui_thread() {
    let samples = || Samples::Mono(vec![[0.5]; 100_000]);
    let half = NonZeroU32::new(RATE.get() / 2).unwrap();
    for rate in [RATE, half] {
        let mut window = Window::new(&two_tracks());
        window.apply(&[set_plugin(1), freeze(1, 1)]);
        let mut last = None;
        let mut loads = 0;
        let mut snapshot = |window: &mut Window| {
            let load = |_: &AssetRef| {
                loads += 1;
                let audio = Arc::new(Audio {
                    rate,
                    samples: samples(),
                });
                last = Some(Arc::downgrade(&audio));
                Ok::<_, AudioError>(audio)
            };
            let project = window.history.present();
            let score = Score::cached(project, RATE, &mut window.audio, load).unwrap();
            let snapshot = Snapshot::new(score, &mut window.states);
            window.publisher.publish(snapshot);
            (loads, last.clone().unwrap())
        };
        let (_, audio) = snapshot(&mut window);
        // Converted audio replaces what was loaded.
        assert_eq!(audio.upgrade().is_some(), rate == RATE);
        for volume in 0..50 {
            window.publisher.collect();
            window.apply(&[
                Command::SetTrackVolume { track: 1, volume },
                Command::SetTrackMute {
                    track: 1,
                    muted: volume % 2 == 0,
                },
                Command::SetTrackSolo {
                    track: 0,
                    solo: volume % 3 == 0,
                },
            ]);
            assert_eq!(snapshot(&mut window).0, 1);
            window.play(volume as usize * 3, 16);
        }

        window.publisher.collect();
        window.play(1, 1);
        window.apply(&[Command::RemovePlugin { track: 1 }]);
        window.publisher.collect();
        assert_eq!(snapshot(&mut window).0, 1);
        // The engine takes the snapshot without the audio and retires the
        // other one, so the audio is still there for a score.
        window.play(100, 16);
        assert_eq!(audio.upgrade().is_some(), rate == RATE);
        window.publisher.collect();
        assert!(audio.upgrade().is_none());
        window.undo(1);
        assert_eq!(snapshot(&mut window).0, 2);
    }
}

#[derive(Clone, Debug)]
enum Step {
    Edit(Edit),
    /// Edits with each command that is accepted.
    Plugin(Vec<Command>),
    Loop(Option<Range<Tick>>),
    /// Makes a snapshot and publishes it.
    Publish,
    /// Makes a snapshot and drops it.
    Discard,
    Collect,
    Seek(u64),
    Play(bool),
    /// Fills `frames` frames in blocks of `block`.
    Fill {
        frames: usize,
        block: usize,
    },
}

/// Commands on a small song, so that many are accepted and many change a note
/// that sounds.
fn command() -> impl Strategy<Value = Command> {
    let track = 0u64..4;
    let id = 0u64..4;
    let note = (id.clone(), 0u64..8, 1u64..8, 60u64..63, 1u64..128);
    let note = note.prop_map(|(id, start, length, pitch, velocity)| {
        add_note(id, start * 120, length * 120, pitch, velocity)
    });
    prop_oneof![
        3 => Just(Command::AddTrack),
        2 => (track.clone(), 0u64..4, 1u64..5).prop_map(|(track, start, length)| {
            Command::AddClip {
                track,
                start: start * 480,
                length: length * 480,
            }
        }),
        2 => (id.clone(), track.clone(), 0u64..8).prop_map(|(id, track, start)| {
            Command::MoveClip {
                id,
                track,
                start: start * 240,
            }
        }),
        1 => (id.clone(), 1u64..1900).prop_map(|(id, tick)| Command::SplitClip { id, tick }),
        1 => id.clone().prop_map(|id| Command::DeleteClip { id }),
        10 => note,
        6 => (id, 0u64..8, 60u64..63)
            .prop_map(|(id, start, pitch)| remove_note(id, start * 120, pitch)),
        4 => (0u64..4, 1u64..5).prop_map(|(tick, tempo)| Command::SetTempo {
            tick: tick * 500,
            us_per_quarter: tempo * 250_000,
        }),
        1 => (1u64..4).prop_map(|tick| Command::RemoveTempo { tick: tick * 500 }),
        1 => (track.clone(), 0u64..=2000)
            .prop_map(|(track, volume)| Command::SetTrackVolume { track, volume }),
        1 => (track.clone(), 0u64..=200)
            .prop_map(|(track, pan)| Command::SetTrackPan { track, pan }),
        1 => (track.clone(), any::<bool>())
            .prop_map(|(track, muted)| Command::SetTrackMute { track, muted }),
        1 => (track, any::<bool>())
            .prop_map(|(track, solo)| Command::SetTrackSolo { track, solo }),
        1 => (0u64..=2000).prop_map(|volume| Command::SetMasterVolume { volume }),
    ]
}

/// Commands that give a track a plugin, freeze it, or both at once, or that
/// remove its plugin.
fn plugin() -> impl Strategy<Value = Vec<Command>> {
    prop_oneof![
        2 => (0u64..2).prop_map(|track| vec![set_plugin(track)]),
        2 => (0u64..3).prop_map(|track| vec![Command::RemovePlugin { track }]),
        2 => (0u64..3, 0u8..3).prop_map(|(track, index)| vec![freeze(track, index)]),
        3 => (0u64..3, 0u8..3)
            .prop_map(|(track, index)| vec![set_plugin(track), freeze(track, index)]),
    ]
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let looped = prop::option::of((0u64..1000, 0u64..600));
    let step = prop_oneof![
        12 => command().prop_map(|command| Step::Edit(Edit::Apply(command))),
        2 => plugin().prop_map(Step::Plugin),
        4 => Just(Step::Edit(Edit::Undo)),
        2 => Just(Step::Edit(Edit::Redo)),
        3 => looped.prop_map(|looped| {
            Step::Loop(looped.map(|(start, length)| start..start + length))
        }),
        8 => Just(Step::Publish),
        1 => Just(Step::Discard),
        7 => Just(Step::Collect),
        1 => (0u64..4000).prop_map(Step::Seek),
        1 => any::<bool>().prop_map(Step::Play),
        4 => Just(Step::Play(true)),
        10 => (1usize..1000, 1usize..500)
            .prop_map(|(frames, block)| Step::Fill { frames, block }),
    ];
    prop::collection::vec(step, 1..200)
}

/// A song that sounds from the start, for the steps to change.
fn song() -> Vec<Command> {
    vec![
        Command::AddTrack,
        add_clip(0, 0),
        add_note(0, 0, 8 * 120, 60, 100),
        add_note(0, 120, 7 * 120, 61, 50),
        add_note(0, 8 * 120, 8 * 120, 60, 100),
        Command::AddTrack,
        add_clip(1, 0),
        add_note(1, 0, 4 * PPQ, 62, 70),
    ]
}

/// The frames on which a note starts and stops, its pitch and its velocity.
type Note = (u64, u64, u8, u8);

/// A voice as the rules say it is heard.
#[derive(Debug)]
struct Voice {
    /// The note that started it, until its note-off.
    note: Option<Note>,
    pitch: u8,
    velocity: u8,
    /// How many frames it has sounded for, and how many it lasts.
    elapsed: usize,
    length: usize,
}

impl Voice {
    fn release(&mut self) {
        if self.note.take().is_some() {
            self.length = self.length.min(self.elapsed + FADE);
        }
    }

    /// Adds its next frame to `out`.
    fn add(&mut self, track: &Part, out: &mut Frame) {
        let envelope = ((self.elapsed + 1) as f32 / FADE as f32)
            .min((self.length - self.elapsed) as f32 / FADE as f32)
            .min(1.0);
        let cycles = f64::from(FREQUENCIES[usize::from(self.pitch)]) / f64::from(RATE.get());
        let turns = self.elapsed as f64 * cycles.fract();
        let wave = 4.0 * (turns.fract() as f32 - 0.5).abs() - 1.0;
        for (sample, gain) in out.iter_mut().zip(track.gains) {
            let level = f32::from(self.velocity) / 127.0 * gain * track.master;
            *sample += level * envelope * wave;
        }
        self.elapsed += 1;
    }
}

/// A track of a snapshot as the rules know it.
#[derive(Debug)]
struct Part {
    /// No other track ever has this number.
    number: usize,
    gains: Frame,
    master: f32,
    /// None with a plugin.
    notes: Vec<Note>,
    plugin: bool,
    /// The frames that it plays if it is frozen and heard.
    frozen: Option<Vec<Frame>>,
}

/// A snapshot as the rules know it.
#[derive(Debug)]
struct Plan {
    looped: Option<Range<u64>>,
    tracks: Vec<Part>,
    /// Whether it has played a frame.
    played: bool,
}

/// What the rules say is heard, worked out frame by frame from a list of
/// every note.
#[derive(Debug, Default)]
struct Oracle {
    /// The number of each track of the project, and of the next new track.
    tracks: Vec<usize>,
    next: usize,
    /// The snapshot in the slot, the one that plays, and whether the one
    /// before it waits to be collected (ADR 18).
    slot: Option<Plan>,
    current: Option<Plan>,
    retired: bool,
    playing: bool,
    seek: Option<u64>,
    position: u64,
    /// The voices of each track by its number, in the order in which they
    /// started.
    voices: BTreeMap<usize, Vec<Voice>>,
    reached: Reached,
}

/// How often each rule decided what becomes of a note that sounds or of
/// frozen audio.
#[derive(Debug, Default)]
struct Reached {
    kept: usize,
    changed: usize,
    looped: usize,
    reset: usize,
    removed: usize,
    /// Notes that a plugin released.
    plugged: usize,
    /// Frozen frames that were played, those of them over a fading note, and
    /// frames after the end of frozen audio.
    frozen: usize,
    over_fade: usize,
    ended: usize,
}

impl Oracle {
    /// Follows an edit that left `count` tracks.
    fn edited(&mut self, count: usize) {
        self.tracks.truncate(count);
        while self.tracks.len() < count {
            self.tracks.push(self.next);
            self.next += 1;
        }
    }

    fn plan(&self, project: &Project, looped: Option<Range<u64>>) -> Plan {
        let master = project.master_volume() as f32 / 1000.0;
        let settings = (0..project.track_count()).filter_map(|track| project.track(track));
        let any_solo = settings.into_iter().any(|track| track.solo);
        let numbers = self.tracks.iter().enumerate();
        let mut tracks: Vec<_> = numbers
            .map(|(track, &number)| {
                let plugin = project.plugin(track as u64);
                let track = project.track(track as u64).unwrap();
                let heard = !track.muted && (track.solo || !any_solo);
                let frozen = plugin.and_then(|plugin| plugin.freeze);
                let volume = track.volume as f32 / 1000.0;
                let gains = [
                    volume * ((200.0 - track.pan as f32) / 100.0).min(1.0),
                    volume * (track.pan as f32 / 100.0).min(1.0),
                ];
                Part {
                    number,
                    gains,
                    master,
                    notes: Vec::new(),
                    plugin: plugin.is_some(),
                    frozen: frozen.filter(|_| heard).map(|asset| stored(asset.hash)),
                }
            })
            .collect();
        for event in project.schedule(RATE.get().into()) {
            match event {
                Event::On {
                    sample,
                    track,
                    pitch,
                    velocity,
                } => tracks[track as usize]
                    .notes
                    .push((sample as u64, u64::MAX, pitch, velocity)),
                Event::Off {
                    sample,
                    track,
                    pitch,
                } => {
                    let mut notes = tracks[track as usize].notes.iter_mut();
                    let note = notes.find(|note| note.1 == u64::MAX && note.2 == pitch);
                    note.unwrap().1 = sample as u64;
                }
            }
        }
        for track in tracks.iter_mut().filter(|track| track.plugin) {
            track.notes.clear();
        }
        Plan {
            looped,
            tracks,
            played: false,
        }
    }

    fn fill(&mut self, frames: usize) -> Vec<Frame> {
        let mut out = vec![[0.0; 2]; frames];
        if !self.retired
            && let Some(plan) = self.slot.take()
        {
            self.retired = self.current.replace(plan).is_some();
        }
        if let Some(frame) = self.seek.take() {
            self.position = frame;
            let sounding = self.voices.values().flatten();
            self.reached.reset += sounding.filter(|voice| voice.note.is_some()).count();
            self.voices.clear();
        }
        if let Some(plan) = &mut self.current
            && self.playing
        {
            if !plan.played {
                plan.played = true;
                let numbers: Vec<_> = plan.tracks.iter().map(|track| track.number).collect();
                let before = self.voices.len();
                self.voices.retain(|number, _| numbers.contains(number));
                self.reached.removed += before - self.voices.len();
                for Part {
                    number,
                    notes,
                    plugin,
                    ..
                } in &plan.tracks
                {
                    for voice in self.voices.entry(*number).or_default() {
                        let Some((on, off, pitch, _)) = voice.note else {
                            continue;
                        };
                        // The velocity may differ.
                        if notes.iter().any(|n| (n.0, n.1, n.2) == (on, off, pitch)) {
                            self.reached.kept += 1;
                        } else {
                            voice.release();
                            self.reached.changed += 1;
                            self.reached.plugged += usize::from(*plugin);
                        }
                    }
                }
            }
            for out in &mut out {
                for part in &plan.tracks {
                    let voices = self.voices.entry(part.number).or_default();
                    for voice in voices.iter_mut() {
                        if voice.note.is_some_and(|note| note.1 == self.position) {
                            voice.release();
                        }
                    }
                    for note in part.notes.iter().filter(|note| note.0 == self.position) {
                        voices.push(Voice {
                            note: Some(*note),
                            pitch: note.2,
                            velocity: note.3,
                            elapsed: 0,
                            length: (note.1 - note.0) as usize,
                        });
                    }
                    voices.retain(|voice| voice.elapsed < voice.length);
                    let fades = !voices.is_empty();
                    for voice in voices {
                        voice.add(part, out);
                    }
                    if let Some(frozen) = &part.frozen {
                        if let Some(frame) = frozen.get(self.position as usize) {
                            out[0] += (part.gains[0] * part.master) * frame[0];
                            out[1] += (part.gains[1] * part.master) * frame[1];
                            self.reached.frozen += 1;
                            self.reached.over_fade += usize::from(fades);
                        } else {
                            self.reached.ended += 1;
                        }
                    }
                }
                self.position += 1;
                if let Some(looped) = &plan.looped
                    && self.position == looped.end
                {
                    self.position = looped.start;
                    for voice in self.voices.values_mut().flatten() {
                        self.reached.looped += usize::from(voice.note.is_some());
                        voice.release();
                    }
                }
            }
        }
        out
    }
}

/// Runs `steps` on a window and on the oracle, and checks that they play the
/// same frames, bit for bit. Returns how often the rules were reached.
fn run(steps: &[Step]) -> Result<Reached, TestCaseError> {
    let mut window = Window::new(&[]);
    let mut oracle = Oracle {
        playing: true,
        ..Oracle::default()
    };
    for command in song() {
        window.apply(&[command]);
        oracle.edited(window.project().track_count() as usize);
    }
    let first = [Step::Publish, Step::Collect];
    for (index, step) in first.iter().chain(steps).enumerate() {
        match step {
            Step::Edit(edit) => {
                window.edit(*edit);
                oracle.edited(window.project().track_count() as usize);
            }
            Step::Plugin(commands) => {
                for &command in commands {
                    window.edit(Edit::Apply(command));
                }
            }
            Step::Loop(looped) => window.looped = looped.clone(),
            Step::Publish => {
                let snapshot = window.snapshot();
                window.publisher.publish(snapshot);
                let looped = window.score().looped_frames();
                oracle.slot = Some(oracle.plan(window.project(), looped));
            }
            Step::Discard => drop(window.snapshot()),
            Step::Collect => {
                window.publisher.collect();
                oracle.retired = false;
            }
            Step::Seek(frame) => {
                window.transport.seek(*frame);
                oracle.seek = Some(*frame);
            }
            Step::Play(playing) => {
                if *playing {
                    window.transport.play();
                } else {
                    window.transport.stop();
                }
                oracle.playing = *playing;
            }
            &Step::Fill { frames, block } => {
                let played = window.play(frames, block);
                let mut expected = Vec::new();
                while expected.len() < frames {
                    expected.extend(oracle.fill(block.min(frames - expected.len())));
                }
                let differs = (0..frames).find(|&frame| {
                    played[frame].map(f32::to_bits) != expected[frame].map(f32::to_bits)
                });
                prop_assert!(
                    differs.is_none(),
                    "step {index}, frame {differs:?} of {frames}: played {:?}, expected {:?}",
                    differs.map(|frame| played[frame]),
                    differs.map(|frame| expected[frame])
                );
                prop_assert_eq!(window.transport.position(), oracle.position);
            }
        }
    }
    Ok(oracle.reached)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// Whatever the edits, seeks, loops and blocks, and whenever snapshots
    /// are made, published, taken and collected, playback is what the rules
    /// of ADR 38, ADR 39 and ADR 41 say, bit for bit. So no note sounds longer than
    /// they allow.
    #[test]
    fn playback_follows_the_rules_for_any_edits(steps in steps()) {
        run(&steps)?;
    }
}

/// The steps that the property test generates reach each rule often.
#[test]
fn the_steps_reach_each_rule() {
    let mut runner = TestRunner::deterministic();
    let mut total = Reached::default();
    for _ in 0..192 {
        let steps = steps().new_tree(&mut runner).unwrap().current();
        let reached = run(&steps).unwrap();
        total.kept += reached.kept;
        total.changed += reached.changed;
        total.looped += reached.looped;
        total.reset += reached.reset;
        total.removed += reached.removed;
        total.plugged += reached.plugged;
        total.frozen += reached.frozen;
        total.over_fade += reached.over_fade;
        total.ended += reached.ended;
    }
    let Reached {
        kept,
        changed,
        looped,
        reset,
        removed,
        plugged,
        frozen,
        over_fade,
        ended,
    } = total;
    for hits in [
        kept, changed, looped, reset, removed, plugged, frozen, over_fade, ended,
    ] {
        assert!(hits >= MIN_HITS, "{total:?}");
    }
}
