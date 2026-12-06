//! The blocks that a live plugin gets and the sound that it gives back,
//! against a model that takes one frame at a time (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]
#![cfg(not(loom))]

mod fake;

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use pathos_core::{Command, PPQ, PluginFormat, PluginIdentifier, Project};
use pathos_playback::live::{Format, LiveReport, LiveState};
use pathos_playback::path::advance;
use pathos_plugin_ipc::block::{EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::{Exchanged, NotSent, Played, Taken};
use pathos_render::{Assets, Note, Score, plugin_notes};
use proptest::prelude::*;

use fake::{Fake, Got, Scripted, sound};

const RATE: NonZeroU32 = NonZeroU32::new(8000).unwrap();

/// A project with one track whose plugin plays `notes` of `(start, length,
/// pitch, velocity)` in ticks, at the tempo changes `(tick, microseconds
/// per quarter)`. Notes that the model refuses are left out.
fn project(notes: &[(u64, u64, u64, u64)], tempo: &[(u64, u64)]) -> Project {
    let mut commands = vec![
        Command::AddTrack,
        Command::AddClip {
            track: 0,
            start: 0,
            length: 64 * PPQ,
        },
        Command::SetPlugin {
            track: 0,
            format: PluginFormat::Clap,
            identifier: PluginIdentifier::new("synth").unwrap(),
        },
    ];
    commands.extend(
        notes
            .iter()
            .map(|&(start, length, pitch, velocity)| Command::AddNote {
                id: 0,
                start,
                length,
                pitch,
                velocity,
            }),
    );
    commands.extend(
        tempo
            .iter()
            .map(|&(tick, us_per_quarter)| Command::SetTempo {
                tick,
                us_per_quarter,
            }),
    );
    commands
        .into_iter()
        .fold((Project::default(), 0), |(project, next), command| {
            project.apply(next, command).unwrap_or((project, next))
        })
        .0
}

fn playing(score: &Score, frame: u64) -> Transport {
    let song = score.song_at(frame);
    Transport {
        beats: song.beats,
        seconds: song.seconds,
        tempo: song.tempo,
        playing: true,
    }
}

/// An event without the identifier of its note.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Heard {
    Song(Transport),
    Off(u8),
    On(u8, f64),
}

impl Heard {
    fn order(&self) -> (u8, u8) {
        match *self {
            Self::Song(_) => (0, 0),
            Self::Off(key) => (1, key),
            Self::On(key, _) => (2, key),
        }
    }
}

/// The song at the first frame of a block and its events with their frames.
type Expected = (Transport, Vec<(usize, Heard)>);

/// What the model expects: for each block, the song at its first frame and
/// the events with their frames, and for each frame the sound of the
/// plugin's input. The song goes from `start` through the loop of `score`.
/// At a jump, the notes that sound stop; a note sounds from its note-on to
/// its note-off.
fn expected(
    score: &Score,
    notes: &[Note],
    start: u64,
    blocks: usize,
    block: usize,
) -> (Vec<Expected>, Vec<Frame>) {
    let looped = score.looped_frames();
    let mut sounding: Vec<Note> = Vec::new();
    let mut frame = start;
    let mut before: Option<u64> = None;
    let mut got = Vec::new();
    let mut sounds = Vec::new();
    for index in 0..blocks * block {
        let at = index % block;
        if at == 0 {
            got.push((playing(score, frame), Vec::new()));
        }
        let events = &mut got.last_mut().unwrap().1;
        let jumps = before.is_some_and(|before| before + 1 != frame);
        let changes = frame > 0 && score.next_tempo(frame - 1) == Some(frame);
        if at > 0 && (jumps || changes) {
            events.push((at, Heard::Song(playing(score, frame))));
        }
        let frame_u128 = u128::from(frame);
        let stops = |note: &Note| jumps || note.off <= frame_u128;
        events.extend(
            sounding
                .iter()
                .filter(|note| stops(note))
                .map(|note| (at, Heard::Off(note.pitch))),
        );
        sounding.retain(|note| !stops(note));
        for note in notes.iter().filter(|note| note.on == frame_u128) {
            events.push((at, Heard::On(note.pitch, f64::from(note.velocity) / 127.0)));
            sounding.push(*note);
        }
        sounds.push(sound(Some(frame), sounding.iter().map(|note| note.pitch)));
        before = Some(frame);
        frame = advance(frame, looped.as_ref(), 1);
    }
    (got, sounds)
}

/// The events of a block as the model has them, in the order that the
/// block must have: the song first at a frame, then the note-offs, then
/// the note-ons. A note-off has the identifier of the last note-on of its
/// key, and the note-ons count up from `*next`.
fn heard(got: &Got, keys: &mut [u32; 128], next: &mut u32) -> Vec<(usize, Heard)> {
    let heard: Vec<(usize, Heard)> = got
        .events
        .iter()
        .map(|event| {
            let heard = match event.kind {
                EventKind::Song(song) => Heard::Song(song),
                EventKind::NoteOff { note, key } => {
                    assert_eq!(note, keys[usize::from(key)], "the note-off of key {key}");
                    Heard::Off(key)
                }
                EventKind::NoteOn {
                    note,
                    key,
                    velocity,
                } => {
                    assert_eq!(note, *next, "the identifier of a note-on");
                    *next += 1;
                    keys[usize::from(key)] = note;
                    Heard::On(key, velocity)
                }
                EventKind::Parameter { .. } => panic!("a parameter in a block"),
            };
            (event.frame as usize, heard)
        })
        .collect();
    let order = |(frame, heard): &(usize, Heard)| (*frame, heard.order().0);
    assert!(heard.is_sorted_by_key(order), "{heard:?}");
    heard
}

fn sorted(mut events: Vec<(usize, Heard)>) -> Vec<(usize, Heard)> {
    events.sort_by_key(|(frame, heard)| (*frame, heard.order()));
    events
}

/// A live state that pulls from a host in memory, and its log.
fn live(block: usize, latency: usize) -> (LiveState, Arc<LiveReport>, fake::Log) {
    let log = fake::Log::default();
    let report = Arc::new(LiveReport::default());
    let link = Fake::new(RATE.get(), block, latency, Some(log.clone()));
    let format = Format { rate: RATE, block };
    let state = LiveState::new(Box::new(link), format, report.clone());
    (state, report, log)
}

/// Pulls `frames` frames from `start` in callbacks of the given lengths in
/// turn.
fn pull(
    state: &mut LiveState,
    score: &Score,
    start: u64,
    frames: usize,
    callbacks: &[usize],
) -> Vec<Frame> {
    let live = score.live(0).unwrap();
    let mut out = Vec::new();
    for &length in callbacks.iter().cycle() {
        if out.len() == frames {
            break;
        }
        let mut part = vec![[9.0; 2]; length.min(frames - out.len())];
        state.pull(live, score, start, &mut part);
        out.extend_from_slice(&part);
    }
    out
}

fn notes() -> impl Strategy<Value = Vec<(u64, u64, u64, u64)>> {
    prop::collection::vec((0..8 * PPQ, 1..PPQ, 60..64u64, 1..=127u64), 0..12)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Each block has every note and song event of its frames, in order,
    /// in callbacks of any length, and its result is heard one block later.
    #[test]
    fn blocks_carry_the_notes_and_the_song_of_their_frames(
        notes in notes(),
        tempo in prop::collection::vec((1..8 * PPQ, 200_000..1_000_000u64), 0..3),
        looped in prop::option::of((0..8 * PPQ, 1..4 * PPQ)),
        start in 0..20_000u64,
        block in prop_oneof![Just(1usize), 2..700usize],
        callbacks in prop::collection::vec(1..2000usize, 1..4),
    ) {
        let project = project(&notes, &tempo);
        let mut score = Score::new(&project, RATE, &Assets::new()).unwrap();
        if let Some((start, length)) = looped {
            score = score.looped(start..start + length);
        }
        let (mut state, report, log) = live(block, 0);
        let frames = 3000;
        let played = pull(&mut state, &score, start, frames, &callbacks);
        let log = log.lock().unwrap();
        let given = notes.len();
        let notes = plugin_notes(&project, 0, RATE).unwrap();
        prop_assert!(notes.len() <= given && (given == 0) == notes.is_empty());
        let (expected, sounds) = expected(&score, &notes, start, log.len(), block);
        prop_assert_eq!(log.len(), frames.div_ceil(block));
        let (mut keys, mut next) = ([0; 128], 0);
        for (index, (got, (transport, events))) in log.iter().zip(expected).enumerate() {
            prop_assert_eq!(got.frames, block);
            prop_assert_eq!(got.before.reset, index == 0, "block {}", index);
            prop_assert!(!got.before.stop_notes);
            prop_assert_eq!(got.transport, Some(transport), "block {}", index);
            let heard = heard(got, &mut keys, &mut next);
            prop_assert_eq!(sorted(heard), sorted(events), "block {}", index);
        }
        let silence = vec![[0.0; 2]; block.min(frames)];
        prop_assert_eq!(&played[..silence.len()], &silence[..]);
        prop_assert_eq!(&played[silence.len()..], &sounds[..frames - silence.len()]);
        prop_assert_eq!((report.late(), report.failed(), report.unsent()), (0, 0, 0));
    }
}

/// 128 keys that each play four notes in the first block: 1024 events.
/// With a tempo change in that block, it has one too many.
fn dense(tempo: bool) -> Project {
    let notes: Vec<_> = (0..128)
        .flat_map(|pitch| (0..4).map(move |note| (2 * note, 1, pitch, 90)))
        .collect();
    let changes = if tempo { &[(100, 400_000)][..] } else { &[] };
    project(&notes, changes)
}

/// A block of 1024 events is sent. One of 1025 is not sent, and the next
/// one stops every note first. Neither has a part of the other's notes.
#[test]
fn a_block_with_too_many_events_is_not_sent() {
    for tempo in [false, true] {
        let project = dense(tempo);
        let score = Score::new(&project, RATE, &Assets::new()).unwrap();
        let (mut state, report, log) = live(512, 0);
        pull(&mut state, &score, 0, 1024, &[1024]);
        let log = log.lock().unwrap();
        let counts: Vec<_> = log.iter().map(|got| got.events.len()).collect();
        let stops: Vec<_> = log.iter().map(|got| got.before.stop_notes).collect();
        if tempo {
            assert_eq!(report.unsent(), 1);
            assert_eq!(counts, [0]);
            assert_eq!(stops, [true]);
            assert!(log[0].before.reset);
        } else {
            assert_eq!(report.unsent(), 0);
            assert_eq!(counts, [1024, 0]);
            assert_eq!(stops, [false, false]);
        }
    }
}

/// The report counts late and failed results and blocks that were not
/// sent, and says when the host has ended. Each result is played in turn,
/// whatever the lengths of the calls, and only the first call is a seek.
#[test]
fn the_report_counts_what_went_wrong() {
    let exchanged = |taken, sent| Played::Exchanged(Exchanged { taken, sent });
    let results = vec![
        exchanged(Taken::Nothing, Ok(())),
        exchanged(Taken::Sound, Ok(())),
        exchanged(Taken::Late, Ok(())),
        exchanged(Taken::Failed, Err(NotSent::Full)),
        exchanged(Taken::NotFinite, Err(NotSent::Invalid)),
        exchanged(Taken::Late, Ok(())),
    ];
    let calls = Arc::new(Mutex::new(Vec::new()));
    let link = Scripted {
        results,
        calls: calls.clone(),
    };
    let report = Arc::new(LiveReport::default());
    let format = Format {
        rate: RATE,
        block: 3,
    };
    let mut state = LiveState::new(Box::new(link), format, report.clone());
    let score = Score::new(&project(&[], &[]), RATE, &Assets::new()).unwrap();
    let played = pull(&mut state, &score, 0, 18, &[2, 5]);
    let values: Vec<f32> = played.iter().map(|frame| frame[0]).collect();
    let expected: Vec<f32> = (1..=6).flat_map(|value| [value as f32; 3]).collect();
    assert_eq!(values, expected);
    let counts = (report.late(), report.failed(), report.unsent());
    assert_eq!(counts, (2, 2, 2));
    assert!(!report.has_ended());
    let seeks: Vec<bool> = calls.lock().unwrap().iter().map(|call| call.0).collect();
    assert_eq!(seeks, [true, false, false, false, false, false]);
    pull(&mut state, &score, 0, 1, &[1]);
    assert!(report.has_ended());
}
