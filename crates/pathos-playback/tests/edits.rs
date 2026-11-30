//! What an edit during playback does to the notes that sound (ADR 39).

#![cfg(not(loom))]

use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use pathos_core::{Command, Edit, History, PPQ, Project, Tick};
use pathos_playback::engine::{Engine, Snapshot, Transport};
use pathos_playback::handoff::{Publisher, handoff};
use pathos_playback::state::States;
use pathos_render::{Frame, Score, Track, TrackState, render};

/// At 120 BPM a beat lasts 4000 frames.
const RATE: NonZeroU32 = NonZeroU32::new(8000).unwrap();

/// The frames over which a released note fades out: 5 ms.
const FADE: usize = 40;

/// Blocks of these sizes cut the edits and the events in different ways. The
/// last is longer than the engine renders at once.
const BLOCKS: [usize; 4] = [1, 64, 441, 5000];

/// A project with its playback, as the window holds them.
struct Window {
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
        let mut score = Score::new(self.project(), RATE);
        if let Some(ticks) = &self.looped {
            score = score.looped(ticks.clone());
        }
        if self.metronome {
            score = score.with_metronome();
        }
        score
    }

    fn snapshot(&mut self) -> Snapshot {
        Snapshot::new(self.score(), &mut self.states)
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
