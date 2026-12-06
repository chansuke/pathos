//! The blocks that a live plugin gets and the sound that it gives back,
//! against a model that takes one frame at a time (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]
#![cfg(not(loom))]

mod fake;

use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pathos_core::{Command, PPQ, PluginFormat, PluginIdentifier, Project};
use pathos_playback::engine::{self, Engine, Snapshot};
use pathos_playback::handoff::handoff;
use pathos_playback::live::{Format, LiveEnds, LiveReport, LiveState};
use pathos_playback::path::{advance, same_path};
use pathos_playback::state::States;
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
/// plugin's input. `lead_in` frames come first, in which the song stands
/// still at `start`. Then the song goes from `start` through the loop of
/// `score`. At a jump, the notes that sound stop; a note sounds from its
/// note-on to its note-off.
fn expected(
    score: &Score,
    notes: &[Note],
    lead_in: usize,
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
            let transport = Transport {
                playing: index >= lead_in,
                ..playing(score, frame)
            };
            got.push((transport, Vec::new()));
        }
        if index < lead_in {
            sounds.push(sound(None, [].into_iter()));
            continue;
        }
        let events = &mut got.last_mut().unwrap().1;
        let jumps = before.is_some_and(|before| before + 1 != frame);
        let changes = frame > 0 && score.next_tempo(frame - 1) == Some(frame);
        if at > 0 && (index == lead_in || jumps || changes) {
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

/// A live state that pulls from a host in memory whose plugin has
/// `latency`, its report and its log.
fn live(block: usize, latency: usize) -> (LiveState, Arc<LiveReport>, fake::Log) {
    let log = fake::Log::default();
    let report = Arc::new(LiveReport::default());
    let latency = Arc::new(AtomicUsize::new(latency));
    let link = Fake::new(RATE.get(), block, latency, Some(log.clone()));
    let format = Format { rate: RATE, block };
    let state = LiveState::new(Box::new(link), format, report.clone());
    (state, report, log)
}

/// Pulls `frames` frames in callbacks of the given lengths in turn, as the
/// engine does: the hearing head stays at `start` for `hold` frames, and
/// then goes on through the loop of `score`.
fn pull(
    state: &mut LiveState,
    score: &Score,
    latency: u32,
    (start, hold): (u64, u64),
    frames: usize,
    callbacks: &[usize],
) -> Vec<Frame> {
    let live = score.live(0).unwrap();
    let (mut position, mut hold) = (start, hold);
    let mut out = Vec::new();
    for &length in callbacks.iter().cycle() {
        if out.len() == frames {
            break;
        }
        let mut length = length.min(frames - out.len());
        if hold > 0 {
            length = length.min(hold as usize);
        }
        let mut part = vec![[9.0; 2]; length];
        state.pull(live, score, latency, position, hold, &mut part);
        out.extend_from_slice(&part);
        if hold > 0 {
            hold -= length as u64;
        } else {
            position = advance(position, score.looped_frames().as_ref(), length as u64);
        }
    }
    out
}

fn notes() -> impl Strategy<Value = Vec<(u64, u64, u64, u64)>> {
    prop::collection::vec((0..8 * PPQ, 1..PPQ, 60..64u64, 1..=127u64), 0..12)
}

/// Block lengths, and the latencies that matter for each: none, a frame,
/// about a block, and the most, a second.
fn blocks() -> impl Strategy<Value = (usize, u32)> {
    prop_oneof![Just(1usize), 2..700usize].prop_flat_map(|block| {
        let block_u32 = block as u32;
        let latency = prop_oneof![
            Just(0),
            Just(1),
            Just(block_u32 - 1),
            Just(block_u32),
            Just(block_u32 + 1),
            Just(RATE.get()),
        ];
        (Just(block), latency)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Each block has every note and song event of its frames, in order,
    /// in callbacks of any length. Blocks go early by one block and the
    /// latency, so after the hold each frame of the song sounds when the
    /// hearing head reaches it. If the hold is shorter, the plugin is
    /// silent until then, and the notes that started before are not heard.
    #[test]
    fn each_frame_of_the_song_sounds_when_it_is_heard(
        notes in notes(),
        tempo in prop::collection::vec((1..8 * PPQ, 200_000..1_000_000u64), 0..3),
        looped in prop::option::of((0..8 * PPQ, 1..4 * PPQ)),
        start in 0..20_000u64,
        (block, latency) in blocks(),
        hold in prop_oneof![Just(0u64), 0..3000u64],
        callbacks in prop::collection::vec(1..2000usize, 1..4),
    ) {
        let project = project(&notes, &tempo);
        let mut score = Score::new(&project, RATE, &Assets::new()).unwrap();
        if let Some((start, length)) = looped {
            score = score.looped(start..start + length);
        }
        let lead = block + latency as usize;
        let (mut state, report, log) = live(block, latency as usize);
        let frames = hold as usize + lead + 2000;
        let played = pull(&mut state, &score, latency, (start, hold), frames, &callbacks);
        let log = log.lock().unwrap();
        let given = notes.len();
        let notes = plugin_notes(&project, 0, RATE).unwrap();
        prop_assert!(notes.len() <= given && (given == 0) == notes.is_empty());
        let looped = score.looped_frames();
        let lead_in = (hold as usize).saturating_sub(lead);
        let first = advance(start, looped.as_ref(), (lead as u64).saturating_sub(hold));
        let (expected, sounds) = expected(&score, &notes, lead_in, first, log.len(), block);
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
        let silence = vec![[0.0; 2]; lead];
        prop_assert_eq!(&played[..lead], &silence[..]);
        prop_assert_eq!(&played[lead..], &sounds[..frames - lead]);
        let heard_from = lead.max(hold as usize);
        for (index, frame) in played.iter().enumerate().skip(heard_from) {
            let position = advance(start, looped.as_ref(), index as u64 - hold);
            prop_assert_eq!(frame[0], (position + 1) as f32, "frame {}", index);
        }
        prop_assert_eq!((report.late(), report.failed(), report.unsent()), (0, 0, 0));
    }
}

/// What happens to playback.
#[derive(Clone, Debug)]
enum Step {
    Play(usize),
    /// The plugin has this latency from its next reset on.
    Latency(u32),
    /// The ticks of a loop, from its start and with its length.
    Loop(Option<(u64, u64)>),
    /// A stop, a seek, and a start with this hold.
    Seek(u64, u64),
}

fn steps() -> impl Strategy<Value = (usize, Vec<Step>)> {
    let step = |block: usize| {
        let latency = block as u32;
        prop_oneof![
            4 => (1..3000usize).prop_map(Step::Play),
            1 => prop_oneof![
                Just(0),
                Just(1),
                Just(latency),
                Just(latency + 1),
                Just(RATE.get()),
                Just(RATE.get() + 1),
            ]
            .prop_map(Step::Latency),
            2 => prop::option::of((0..3 * PPQ, 1..PPQ)).prop_map(Step::Loop),
            1 => (0..16_000u64, prop_oneof![Just(0u64), 0..10_000u64])
                .prop_map(|(position, hold)| Step::Seek(position, hold)),
        ]
    };
    prop_oneof![Just(1usize), Just(7), Just(512), 2..600usize]
        .prop_flat_map(move |block| (Just(block), prop::collection::vec(step(block), 1..14)))
}

/// Plays `steps` with blocks of `block` frames, and checks that blocks
/// start again at a seek, at a new latency and at a new path of the loop
/// through the frames that went early, and only then. After that, the
/// plugin is silent for the lead or the hold, whichever is longer, and then
/// gives each frame of the song as it is heard. A latency of more than a
/// second is silent. Returns how often a new loop started the blocks again
/// and how often it did not.
fn play_steps(block: usize, steps: &[Step]) -> Result<(usize, usize), TestCaseError> {
    let base = Score::new(&project(&[], &[]), RATE, &Assets::new()).unwrap();
    let mut score = base.clone();
    let latency_of_plugin = Arc::new(AtomicUsize::new(0));
    let link = Fake::new(RATE.get(), block, latency_of_plugin.clone(), None);
    let format = Format { rate: RATE, block };
    let mut state = LiveState::new(Box::new(link), format, Arc::default());
    let (mut position, mut hold, mut latency) = (0u64, 0u64, 0u32);
    // The latency and the loop of the blocks that run, if they do.
    let mut run: Option<(u32, Option<Range<u64>>)> = None;
    // The frames to pull before the plugin sounds.
    let mut quiet = 0u64;
    let mut new_loops = (0, 0);
    for step in steps {
        match *step {
            Step::Latency(new) => {
                latency = new;
                latency_of_plugin.store(new as usize, Ordering::Relaxed);
            }
            Step::Loop(None) => score = base.clone(),
            Step::Loop(Some((start, length))) => {
                score = base.clone().looped(start..start + length);
            }
            Step::Seek(new, new_hold) => {
                state.stop();
                run = None;
                (position, hold) = (new, new_hold);
            }
            Step::Play(frames) => {
                let mut left = frames;
                while left > 0 {
                    let count = if hold > 0 {
                        left.min(hold as usize)
                    } else {
                        left
                    };
                    let looped = score.looped_frames();
                    let lead = (latency <= RATE.get()).then_some(block as u64 + u64::from(latency));
                    if let Some(lead) = lead {
                        let window = lead + block as u64;
                        let again = match &run {
                            None => true,
                            Some((run_latency, _)) if *run_latency != latency => true,
                            Some((_, run_loop)) if *run_loop == looped => false,
                            Some((_, run_loop)) => {
                                let same =
                                    same_path(run_loop.as_ref(), looped.as_ref(), position, window);
                                if same {
                                    new_loops.1 += 1;
                                } else {
                                    new_loops.0 += 1;
                                }
                                !same
                            }
                        };
                        if again {
                            quiet = lead.max(hold);
                        }
                        run = Some((latency, looped.clone()));
                    } else {
                        run = None;
                    }
                    let mut out = vec![[9.0; 2]; count];
                    let live = score.live(0).unwrap();
                    state.pull(live, &score, latency, position, hold, &mut out);
                    for (index, frame) in out.iter().enumerate() {
                        let heard = advance(position, looped.as_ref(), index as u64);
                        let expected = if lead.is_none() || quiet > 0 {
                            [0.0; 2]
                        } else {
                            [(heard + 1) as f32, 0.0]
                        };
                        if hold == 0 {
                            prop_assert_eq!(
                                *frame,
                                expected,
                                "{} into the pull at {}",
                                index,
                                position
                            );
                        }
                        quiet = quiet.saturating_sub(1);
                    }
                    if hold > 0 {
                        hold -= count as u64;
                    } else {
                        position = advance(position, looped.as_ref(), count as u64);
                    }
                    left -= count;
                }
            }
        }
    }
    Ok(new_loops)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Blocks start again only when they must, whatever happens to
    /// playback.
    #[test]
    fn blocks_start_again_only_when_they_must((block, steps) in steps()) {
        play_steps(block, &steps)?;
    }
}

/// A new loop that jumps in the frames that went early starts the blocks
/// again, and one that does not leaves them. At 8000 Hz and 120 BPM a beat
/// has 4000 frames.
#[test]
fn a_new_loop_starts_the_blocks_again_only_if_they_went_another_way() {
    let steps = [
        Step::Play(3000),
        // It ends at frame 3600, which the lead of 1024 frames reaches.
        Step::Loop(Some((0, 864))),
        Step::Play(2000),
        // Frame 1400 is heard, and neither loop jumps by frame 2424.
        Step::Loop(Some((0, 1200))),
        Step::Play(2000),
        // From the end of the loop on, the song runs on.
        Step::Seek(5000, 2000),
        Step::Play(3000),
    ];
    assert_eq!(play_steps(512, &steps).unwrap(), (1, 1));
}

/// 128 keys that each play four notes in the first block, and the last
/// note of key 0 stops in the next one: 1023 events, and one for each
/// change of the tempo in the first block.
fn dense(changes: usize) -> Project {
    let length = |pitch, note| if (pitch, note) == (0, 3) { 200 } else { 1 };
    let notes: Vec<_> = (0..128)
        .flat_map(|pitch| (0..4).map(move |note| (2 * note, length(pitch, note), pitch, 90)))
        .collect();
    let tempo = [(100, 400_000), (110, 300_000)];
    project(&notes, &tempo[..changes])
}

/// A block of 1024 events is sent. One of 1025 is not sent, and the next
/// one stops every note first, so it has no note-off of a note before.
#[test]
fn a_block_with_too_many_events_is_not_sent() {
    for changes in [1, 2] {
        let project = dense(changes);
        let score = Score::new(&project, RATE, &Assets::new()).unwrap();
        let (mut state, report, log) = live(512, 0);
        pull(&mut state, &score, 0, (0, 512), 1536, &[1536]);
        let log = log.lock().unwrap();
        let counts: Vec<_> = log.iter().map(|got| got.events.len()).collect();
        let stops: Vec<_> = log.iter().map(|got| got.before.stop_notes).collect();
        if changes == 2 {
            assert_eq!(report.unsent(), 1);
            assert_eq!(counts, [0, 0]);
            assert_eq!(stops, [true, false]);
        } else {
            assert_eq!(report.unsent(), 0);
            assert_eq!(counts, [1024, 1, 0]);
            assert_eq!(stops, [false, false, false]);
        }
    }
}

/// The report counts late and failed results and blocks that were not
/// sent, and says when the host has ended. Each result is played in turn,
/// whatever the lengths of the calls, and only the first call is a seek.
/// Once the host has ended, the plugin is silent and gets no blocks.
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
    let played = pull(&mut state, &score, 0, (0, 0), 18, &[2, 5]);
    let values: Vec<f32> = played.iter().map(|frame| frame[0]).collect();
    let expected: Vec<f32> = (1..=6).flat_map(|value| [value as f32; 3]).collect();
    assert_eq!(values, expected);
    let counts = (report.late(), report.failed(), report.unsent());
    assert_eq!(counts, (2, 2, 2));
    assert!(!report.has_ended());
    let seeks: Vec<bool> = calls.lock().unwrap().iter().map(|call| call.0).collect();
    assert_eq!(seeks, [true, false, false, false, false, false]);
    pull(&mut state, &score, 0, (18, 0), 3, &[3]);
    assert!(report.has_ended());
    let played = pull(&mut state, &score, 0, (21, 0), 7, &[2, 5]);
    assert_eq!(played, [[0.0; 2]; 7]);
    assert_eq!(calls.lock().unwrap().len(), 7);
}

/// The project of `project` after `commands`, whose clips are new.
fn with(project: Project, commands: &[Command]) -> Project {
    let next = project.clips().len() as u64;
    let start = (project, next);
    commands
        .iter()
        .fold(start, |(project, next), &command| {
            project.apply(next, command).unwrap()
        })
        .0
}

/// A note that the plugin plays from tick 0 for 8 beats, which an edit
/// removes, stops at the next block that is made. Nothing else stops.
#[test]
fn a_note_that_an_edit_removes_stops_at_the_next_block() {
    let before = project(&[(0, 8 * PPQ, 60, 90), (0, 8 * PPQ, 62, 90)], &[]);
    let after = with(
        before.clone(),
        &[Command::RemoveNote {
            id: 0,
            start: 0,
            pitch: 60,
        }],
    );
    let scores =
        [&before, &after].map(|project| Score::new(project, RATE, &Assets::new()).unwrap());
    let (mut state, _, log) = live(64, 0);
    pull(&mut state, &scores[0], 0, (0, 64), 100, &[100]);
    pull(&mut state, &scores[1], 0, (36, 0), 100, &[100]);
    let log = log.lock().unwrap();
    let events: Vec<_> = log.iter().map(|got| got.events.clone()).collect();
    assert_eq!(events.len(), 4);
    let ons = &events[0];
    assert_eq!(ons.len(), 2, "{ons:?}");
    assert!(events[1].is_empty() && events[3].is_empty(), "{events:?}");
    let off = |note, key| pathos_plugin_ipc::block::Event {
        frame: 0,
        kind: EventKind::NoteOff { note, key },
    };
    assert_eq!(events[2], [off(0, 60)]);
}

/// The states of live plugins live as long as the snapshots that have
/// them, and the latency of a plugin changes only for its own run.
#[test]
fn a_live_state_lives_as_long_as_the_snapshots_that_have_it() {
    let mut ends = LiveEnds::<u8>::default();
    assert!(ends.of(2).iter().all(Option::is_none));
    ends.put(1, 7, 10, 5);
    let first = ends.of(3);
    assert!(first[0].is_none() && first[2].is_none());
    let (state, latency) = first[1].clone().unwrap();
    assert_eq!((*state.take().unwrap(), latency), (5, 10));
    ends.set_latency(1, 6, 20);
    ends.set_latency(0, 7, 20);
    let second = ends.of(3);
    let (same, latency) = second[1].clone().unwrap();
    assert!(Arc::ptr_eq(&state, &same));
    assert_eq!(latency, 10);
    ends.set_latency(1, 7, 20);
    assert_eq!(ends.of(2)[1].as_ref().unwrap().1, 20);
    drop((first, second, state, same));
    assert!(ends.of(3)[1].is_none(), "the snapshots freed it");

    ends.put(3, 8, 0, 6);
    let third = ends.of(4);
    assert_eq!(*third[3].as_ref().unwrap().0.take().unwrap(), 6);
    ends.remove(3);
    ends.remove(9);
    assert!(ends.of(4)[3].is_none());
    ends.put(3, 9, 0, 7);
    ends.keep(3);
    assert!(ends.of(4)[3].is_none());
}

/// Track 0 plays notes on its instrument, and tracks 1 and 2 have plugins.
fn band(commands: &[Command]) -> Project {
    let identifier = PluginIdentifier::new("synth").unwrap();
    let mut setup = vec![Command::AddTrack, Command::AddTrack, Command::AddTrack];
    setup.push(Command::AddClip {
        track: 0,
        start: 0,
        length: 8 * PPQ,
    });
    setup.extend((0..8).map(|beat| Command::AddNote {
        id: 0,
        start: beat * PPQ,
        length: PPQ / 2,
        pitch: 60 + beat,
        velocity: 100,
    }));
    setup.extend((1..3).map(|track| Command::SetPlugin {
        track,
        format: PluginFormat::Clap,
        identifier,
    }));
    setup.extend_from_slice(commands);
    with(Project::default(), &setup)
}

/// The live ends of tracks 1 and 2, whose plugins have these latencies and
/// take blocks of `block` frames.
fn ends(block: usize, latencies: [u32; 2]) -> LiveEnds {
    let mut ends = LiveEnds::default();
    for (track, latency) in (1..).zip(latencies) {
        let latency_of_plugin = Arc::new(AtomicUsize::new(latency as usize));
        let link = Fake::new(RATE.get(), block, latency_of_plugin, None);
        let format = Format { rate: RATE, block };
        let state = LiveState::new(Box::new(link), format, Arc::default());
        ends.put(track, 1, latency, state);
    }
    ends
}

/// The frames of the instrument of track 0 from `start` on, after a seek.
fn instrument_from(project: &Project, start: u64, frames: usize) -> Vec<Frame> {
    let score = Score::new(project, RATE, &Assets::new()).unwrap();
    let mut out = vec![[0.0; 2]; frames];
    score.render(&mut score.new_state(), start, &mut out);
    out
}

/// Fills `frames` stereo frames in callbacks of `callback` frames.
fn fill(engine: &mut Engine, frames: usize, callback: usize) -> Vec<Frame> {
    let mut played = Vec::new();
    let mut out = vec![1.0; 2 * callback];
    while played.len() < frames {
        let length = callback.min(frames - played.len());
        engine.fill(&mut out[..2 * length], 2);
        played.extend(
            out[..2 * length]
                .chunks(2)
                .map(|frame| [frame[0], frame[1]]),
        );
    }
    played
}

/// The frames of `instrument` from `start` on, with each plugin that sounds
/// from a frame on at a level, in the order of the tracks, as the engine
/// adds them.
fn mixed(instrument: &[Frame], start: u64, plugins: &[(u64, f32)]) -> Vec<Frame> {
    (start..)
        .zip(instrument)
        .map(|(frame, &[mut left, right])| {
            for (_, level) in plugins.iter().filter(|(from, _)| *from <= frame) {
                left += (frame + 1) as f32 * level;
            }
            [left, right]
        })
        .collect()
}

fn bits(frames: &[Frame]) -> Vec<[u32; 2]> {
    frames.iter().map(|frame| frame.map(f32::to_bits)).collect()
}

/// After a seek, the song waits in silence for the longest lead of the
/// heard plugins, and then each sounds at its frame together with the
/// instrument, in callbacks of any length.
#[test]
fn the_song_waits_for_the_live_plugins_and_each_sounds_at_its_frame() {
    let block = 512;
    for (latencies, callback) in [
        ([0, 700], 100),
        ([1, 511], 1),
        ([512, 513], 1000),
        ([RATE.get(), 0], 5000),
    ] {
        // Track 2 is half as loud.
        let project = band(&[Command::SetTrackVolume {
            track: 2,
            volume: 500,
        }]);
        let score = Score::new(&project, RATE, &Assets::new()).unwrap();
        let mut ends = ends(block, latencies);
        let (publisher, player) = handoff();
        let transport = Arc::new(engine::Transport::default());
        let mut engine = Engine::new(player, transport.clone());
        publisher.publish(Snapshot::with_live(
            score,
            &mut States::default(),
            &mut ends,
        ));
        let start = 1000;
        transport.seek(start);
        transport.play();
        let hold = block + latencies.into_iter().max().unwrap() as usize;
        let played = fill(&mut engine, hold + 3000, callback);
        assert!(played[..hold].iter().all(|frame| *frame == [0.0; 2]));
        let expected = mixed(
            &instrument_from(&project, start, 3000),
            start,
            &[(0, 1.0), (0, 0.5)],
        );
        assert_eq!(bits(&played[hold..]), bits(&expected), "{latencies:?}");
        assert_eq!(transport.position(), start + 3000);
    }
}

/// A plugin that starts while the song plays is silent for its lead and
/// then sounds at its frame, and leaves every bit of the rest. A muted one
/// stops at once, and starts again when it is heard. After a stop or a
/// seek, the song waits again for the plugins that are heard, and goes on.
#[test]
fn a_plugin_that_starts_while_playing_leaves_the_rest() {
    let (block, latencies) = (256, [0, 300]);
    let mute = |track, muted| Command::SetTrackMute { track, muted };
    let projects = [band(&[mute(2, true)]), band(&[]), band(&[mute(1, true)])];
    let mut ends = ends(block, latencies);
    let mut states = States::default();
    let (publisher, player) = handoff();
    let transport = Arc::new(engine::Transport::default());
    let mut engine = Engine::new(player, transport.clone());
    let mut publish = |project: &Project| {
        let score = Score::new(project, RATE, &Assets::new()).unwrap();
        publisher.publish(Snapshot::with_live(score, &mut states, &mut ends));
        publisher.collect();
    };
    let instrument = instrument_from(&projects[1], 0, 9000);
    transport.play();

    // Only track 1 is heard, so the song waits for its lead.
    publish(&projects[0]);
    let played = fill(&mut engine, 256 + 2000, 128);
    assert!(played[..256].iter().all(|frame| *frame == [0.0; 2]));
    assert_eq!(
        bits(&played[256..]),
        bits(&mixed(&instrument[..2000], 0, &[(0, 1.0)]))
    );

    // Track 2 starts at frame 2000 and sounds from 2000 + 556 on.
    publish(&projects[1]);
    let played = fill(&mut engine, 2000, 100);
    let expected = mixed(&instrument[2000..4000], 2000, &[(0, 1.0), (2556, 1.0)]);
    assert_eq!(bits(&played), bits(&expected));

    // Track 1 stops at once.
    publish(&projects[2]);
    let played = fill(&mut engine, 1000, 100);
    let expected = mixed(&instrument[4000..5000], 4000, &[(0, 1.0)]);
    assert_eq!(bits(&played), bits(&expected));

    // Heard again, track 1 starts again, from 5000 + 256 on.
    publish(&projects[1]);
    let played = fill(&mut engine, 1000, 100);
    let expected = mixed(&instrument[5000..6000], 5000, &[(5256, 1.0), (0, 1.0)]);
    assert_eq!(bits(&played), bits(&expected));

    // A stop is silent. Playback waits for the lead of track 2 and goes on.
    transport.stop();
    assert_eq!(fill(&mut engine, 300, 100), [[0.0; 2]; 300]);
    transport.play();
    let played = fill(&mut engine, 556 + 1000, 100);
    assert!(played[..556].iter().all(|frame| *frame == [0.0; 2]));
    let expected = mixed(&instrument[6000..7000], 6000, &[(0, 1.0), (0, 1.0)]);
    assert_eq!(bits(&played[556..]), bits(&expected));

    // A seek while playing waits again, and the instrument starts again.
    transport.seek(1000);
    let played = fill(&mut engine, 556 + 1000, 100);
    assert!(played[..556].iter().all(|frame| *frame == [0.0; 2]));
    let instrument = instrument_from(&projects[1], 1000, 1000);
    let expected = mixed(&instrument, 1000, &[(0, 1.0), (0, 1.0)]);
    assert_eq!(bits(&played[556..]), bits(&expected));
}
