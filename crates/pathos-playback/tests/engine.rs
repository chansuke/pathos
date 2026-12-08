//! The engine plays the reference render from frame 0 on and follows the
//! transport (ADR 18, ADR 38).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]
#![cfg(not(loom))]

use std::num::NonZeroU32;
use std::sync::Arc;

use pathos_core::{Command, Edit, History, PPQ, Project};
use pathos_playback::engine::{Engine, Snapshot, Transport};
use pathos_playback::handoff::{Publisher, handoff};
use pathos_playback::state::States;
use pathos_render::{Assets, Frame, Score};
use proptest::prelude::*;

const RATE: NonZeroU32 = NonZeroU32::new(8000).unwrap();
const CHANNELS: usize = 2;

/// One clip of a bar with a note of `pitch` on each beat.
fn project(pitch: u64) -> Project {
    let mut history = History::default();
    let mut commands = vec![
        Command::AddTrack,
        Command::AddClip {
            track: 0,
            start: 0,
            length: 4 * PPQ,
        },
    ];
    commands.extend((0..4).map(|beat| Command::AddNote {
        id: 0,
        start: beat * PPQ,
        length: PPQ / 2,
        pitch,
        velocity: 100,
    }));
    for command in commands {
        history.edit(Edit::Apply(command)).unwrap();
    }
    history.present().clone()
}

fn engine() -> (Publisher<Snapshot>, Arc<Transport>, Engine) {
    let (publisher, player) = handoff();
    let transport = Arc::new(Transport::default());
    let engine = Engine::new(player, transport.clone());
    (publisher, transport, engine)
}

/// The score of a project without assets.
fn new_score(project: &Project, rate: NonZeroU32) -> Score {
    Score::new(project, rate, &Assets::new()).unwrap()
}

/// The frames of a project without assets.
fn render(project: &Project, rate: NonZeroU32, frames: usize) -> Vec<Frame> {
    new_score(project, rate).first(frames)
}

/// A snapshot of `score` with new states.
fn snapshot(score: Score) -> Snapshot {
    Snapshot::new(score, &mut States::default())
}

/// Fills `frames` frames of `channels` samples in blocks of `block` frames.
fn play_on(engine: &mut Engine, frames: usize, block: usize, channels: usize) -> Vec<f32> {
    let mut played = Vec::new();
    let mut out = vec![1.0; block * channels];
    while played.len() < frames * channels {
        let size = block.min(frames - played.len() / channels);
        let out = &mut out[..size * channels];
        engine.fill(out, channels);
        played.extend_from_slice(out);
    }
    played
}

/// Fills `frames` stereo frames in blocks of `block` frames.
fn play(engine: &mut Engine, frames: usize, block: usize) -> Vec<Frame> {
    play_on(engine, frames, block, CHANNELS)
        .chunks(CHANNELS)
        .map(|frame| [frame[0], frame[1]])
        .collect()
}

fn bits(frames: &[Frame]) -> Vec<u32> {
    frames
        .iter()
        .flatten()
        .map(|sample| sample.to_bits())
        .collect()
}

/// Checks that the frames of `tail` are those of `unreleased` faded out over
/// the 40 frames of 5 ms.
fn assert_fade(tail: &[Frame], unreleased: &[Frame]) {
    assert_eq!(tail.len(), 40);
    for (index, (frame, unreleased)) in tail.iter().zip(unreleased).enumerate() {
        let faded = unreleased[0] * (40 - index) as f32 / 40.0;
        assert!(
            (frame[0] - faded).abs() < 1e-6,
            "frame {index}: {} is not {faded}",
            frame[0]
        );
    }
}

#[test]
fn playback_from_the_start_is_the_reference_render() {
    let project = project(60);
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project, RATE)));
    transport.play();
    let frames = 2 * RATE.get() as usize;
    // 5000 frames is longer than the engine renders at once.
    for block in [1, 64, 441, 5000] {
        transport.seek(0);
        let played = play(&mut engine, frames, block);
        assert_eq!(
            bits(&played),
            bits(&render(&project, RATE, frames)),
            "block {block}"
        );
        assert_eq!(transport.position(), frames as u64);
    }
}

#[test]
fn nothing_sounds_before_a_score_or_while_stopped() {
    let (publisher, transport, mut engine) = engine();
    transport.play();
    assert!(
        play(&mut engine, 1000, 100)
            .iter()
            .flatten()
            .all(|&sample| sample == 0.0)
    );
    assert_eq!(transport.position(), 0);

    publisher.publish(snapshot(new_score(&project(60), RATE)));
    transport.stop();
    assert!(
        play(&mut engine, 1000, 100)
            .iter()
            .flatten()
            .all(|&sample| sample == 0.0)
    );
    assert_eq!(transport.position(), 0);
}

#[test]
fn playback_continues_from_a_seek() {
    let project = project(60);
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project, RATE)));
    transport.play();
    play(&mut engine, 300, 100);
    transport.seek(3000);
    let played = play(&mut engine, 2000, 100);
    let whole = render(&project, RATE, 5000);
    assert_eq!(bits(&played), bits(&whole[3000..]));
    assert_eq!(transport.position(), 5000);
}

/// An edit is heard from the next block (ADR 39): the note that sounds and
/// that the edit removed fades out over 5 ms, which is 40 frames, and the new
/// one at its place, which started before, does not sound until its next
/// note-on.
#[test]
fn an_edit_is_heard_from_the_next_block() {
    let (publisher, transport, mut engine) = engine();
    let mut states = States::default();
    publisher.publish(Snapshot::new(new_score(&project(60), RATE), &mut states));
    transport.play();
    let before = play(&mut engine, 1000, 100);
    publisher.publish(Snapshot::new(new_score(&project(72), RATE), &mut states));
    publisher.collect();
    let after = play(&mut engine, 5000, 100);
    let unreleased = render(&project(60), RATE, 1040);
    assert_eq!(bits(&before), bits(&unreleased[..1000]));
    assert_fade(&after[..40], &unreleased[1000..]);
    assert_eq!(after[40..3000], [[0.0; 2]; 2960]);
    assert_eq!(
        bits(&after[3000..]),
        bits(&render(&project(72), RATE, 6000)[4000..])
    );
}

/// A device with one channel gets the mean of both channels, and one with more
/// than two gets silence beyond the second (ADR 21).
#[test]
fn a_device_gets_both_channels_whatever_its_channels() {
    let project = project(60)
        .apply(0, Command::SetTrackPan { track: 0, pan: 150 })
        .unwrap()
        .0;
    let whole = render(&project, RATE, 6000);
    assert!(whole.iter().any(|[left, right]| left != right), "panned");
    // A block of 5000 frames is longer than the engine renders at once.
    for (channels, block) in [(1, 100), (1, 5000), (4, 100), (4, 5000)] {
        let (publisher, transport, mut engine) = engine();
        publisher.publish(snapshot(new_score(&project, RATE)));
        transport.play();
        let played = play_on(&mut engine, 6000, block, channels);
        let expected: Vec<f32> = whole
            .iter()
            .flat_map(|&[left, right]| match channels {
                1 => vec![(left + right) * 0.5],
                _ => vec![left, right, 0.0, 0.0],
            })
            .collect();
        let bits = |samples: &[f32]| samples.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
        assert_eq!(
            bits(&played),
            bits(&expected),
            "{channels} channels, block {block}"
        );
    }
}

/// Plays `score` from frame `from` for `frames` frames in blocks of `block`.
fn play_score(score: Score, from: u64, frames: usize, block: usize) -> Vec<Frame> {
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(score));
    transport.seek(from);
    transport.play();
    play(&mut engine, frames, block)
}

/// When no note crosses its start or its end, a looped playback is the render
/// of its frames over and over, exact to the frame wherever the blocks fall
/// (ADR 22, ADR 38).
#[test]
fn a_loop_repeats_its_frames() {
    let project = project(60);
    // Beats 1 and 2: at 120 BPM and 8000 Hz, frames 4000 up to 12000.
    let score = || new_score(&project, RATE).looped(PPQ..3 * PPQ);
    assert_eq!(score().looped_frames(), Some(4000..12_000));
    let whole = render(&project, RATE, 13_000);
    let mut expected = whole[..12_000].to_vec();
    while expected.len() < 40_000 {
        expected.extend_from_slice(&whole[4000..12_000]);
    }
    expected.truncate(40_000);
    for block in [1, 64, 441, 5000] {
        let played = play_score(score(), 0, 40_000, block);
        assert_eq!(bits(&played), bits(&expected), "block {block}");
    }
    // Inside the loop, playback starts where it is.
    let played = play_score(score(), 6000, 10_000, 441);
    let mut expected = whole[6000..12_000].to_vec();
    expected.extend_from_slice(&whole[4000..8000]);
    assert_eq!(bits(&played), bits(&expected));
}

/// Playback after the end of the loop runs on, and the playhead reports the
/// frame after the loop returns to its start.
#[test]
fn playback_after_a_loop_runs_on_and_the_playhead_returns_within_it() {
    let project = project(60);
    let whole = render(&project, RATE, 20_000);
    let played = play_score(
        new_score(&project, RATE).looped(PPQ..3 * PPQ),
        12_000,
        8000,
        100,
    );
    assert_eq!(bits(&played), bits(&whole[12_000..20_000]));

    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project, RATE).looped(PPQ..3 * PPQ)));
    transport.seek(11_000);
    transport.play();
    play(&mut engine, 1500, 1500);
    assert_eq!(transport.position(), 4500);
}

/// An empty range does not loop.
#[test]
fn an_empty_range_does_not_loop() {
    assert_eq!(
        new_score(&project(60), RATE)
            .looped(PPQ..PPQ)
            .looped_frames(),
        None
    );
    assert_eq!(new_score(&project(60), RATE).looped_frames(), None);
}

/// The loudest sample of each channel of `frames`.
fn peaks(frames: &[Frame]) -> Frame {
    frames.iter().fold([0.0; 2], |[left, right], frame| {
        [left.max(frame[0].abs()), right.max(frame[1].abs())]
    })
}

/// The meter reports the loudest sample of each channel played since it was
/// last read, and nothing once read (ADR 25).
#[test]
fn the_meter_reports_the_peak_of_each_channel_since_it_was_read() {
    let project = project(60)
        .apply(0, Command::SetTrackPan { track: 0, pan: 150 })
        .unwrap()
        .0;
    let whole = render(&project, RATE, 6000);
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project, RATE)));
    assert_eq!(transport.take_peaks(), [0.0; 2], "before playback");
    transport.play();
    play(&mut engine, 3000, 100);
    let first = transport.take_peaks();
    assert_eq!(first, peaks(&whole[..3000]));
    assert!(first[0] < first[1], "panned right");
    assert_eq!(transport.take_peaks(), [0.0; 2], "once read");
    // The first beat's note ends at frame 2000, so these blocks are silent.
    play(&mut engine, 1000, 100);
    let silence = transport.take_peaks();
    assert_eq!(silence, peaks(&whole[3000..4000]));
    play(&mut engine, 2000, 5000);
    assert_eq!(transport.take_peaks(), peaks(&whole[4000..6000]));
}

/// The meter shows the song: the metronome's clicks do not move it.
#[test]
fn the_meter_leaves_out_the_metronome() {
    let project = History::default().present().clone();
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project, RATE).with_metronome()));
    transport.play();
    let played = play(&mut engine, 1000, 100);
    assert!(peaks(&played)[0] > 0.0, "a click sounds");
    assert_eq!(transport.take_peaks(), [0.0; 2]);
}

/// Zero channels fills silence without panicking or advancing the playhead.
#[test]
fn zero_channels_is_silent_and_does_not_advance() {
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project(60), RATE)));
    transport.play();
    play(&mut engine, 100, 100);
    let _ = transport.take_peaks();
    assert_eq!(transport.position(), 100);

    let mut out = vec![1.0; 16];
    engine.fill(&mut out, 0);
    assert!(out.iter().all(|&sample| sample == 0.0));
    assert_eq!(transport.position(), 100);
    assert_eq!(transport.take_peaks(), [0.0; 2]);

    engine.fill(&mut [], 0);
    assert_eq!(transport.position(), 100);
}

/// A loop of a few frames wraps many times within a single block and equals
/// the render of those frames repeated, since its note does not cross its
/// start or its end.
#[test]
fn a_very_short_loop_wraps_many_times_within_one_block() {
    // At 120 BPM and 8000 Hz, 1 tick is about 4 frames.
    let mut history = History::default();
    for command in [
        Command::AddTrack,
        Command::AddClip {
            track: 0,
            start: 0,
            length: PPQ,
        },
        Command::AddNote {
            id: 0,
            start: 10,
            length: 1,
            pitch: 60,
            velocity: 100,
        },
    ] {
        history.edit(Edit::Apply(command)).unwrap();
    }
    let project = history.present().clone();
    let score = new_score(&project, RATE).looped(10..11);
    let looped = score.looped_frames().unwrap();
    let length = (looped.end - looped.start) as usize;
    assert!(
        (2..=8).contains(&length),
        "expected a few frames, got {looped:?}"
    );
    let whole = render(&project, RATE, looped.end as usize);
    let start = looped.start as usize;
    let end = looped.end as usize;
    assert!(
        whole[start..end].iter().all(|frame| *frame != [0.0; 2]),
        "the note sounds on every frame of the loop"
    );

    let frames = 200;
    let mut expected = Vec::with_capacity(frames);
    let prefix = 2usize;
    expected.extend_from_slice(&whole[start - prefix..end]);
    while expected.len() < frames {
        expected.extend_from_slice(&whole[start..end]);
    }
    expected.truncate(frames);

    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(score));
    transport.seek(looped.start - prefix as u64);
    transport.play();
    let played = play(&mut engine, frames, frames);
    assert_eq!(bits(&played), bits(&expected));
    let into_loop = (frames - prefix) % length;
    assert_eq!(transport.position(), looped.start + into_loop as u64);
}

/// At the end of a loop the note that sounds is released: it fades out over
/// the start of the loop without a jump, and the note that started before the
/// loop is not heard in it again (ADR 38).
#[test]
fn a_note_across_the_end_of_a_loop_rings_on_over_its_start() {
    // The notes sound on frames 0 to 2000 and 4000 to 6000.
    let project = project(60);
    let score = || new_score(&project, RATE).looped(PPQ / 4..PPQ + PPQ / 4);
    assert_eq!(score().looped_frames(), Some(1000..5000));
    let whole = render(&project, RATE, 6000);
    for block in [1, 64, 441, 5000] {
        let played = play_score(score(), 0, 9500, block);
        assert_eq!(bits(&played[..5000]), bits(&whole[..5000]), "block {block}");
        // The fade lasts 5 ms, which is 40 frames.
        for tail in [5000, 9000] {
            let (tail, rest) = played[tail..].split_at(40);
            assert_fade(tail, &whole[5000..]);
            assert_eq!(rest[..460], [[0.0; 2]; 460], "block {block}");
        }
        assert_eq!(bits(&played[8000..9000]), bits(&whole[4000..5000]));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A seek during playback plays the render that starts at its frame from
    /// reset devices, whatever sounded before (ADR 38).
    #[test]
    fn a_seek_plays_from_reset_devices(
        before in 0usize..10_000,
        target in 0u64..10_000,
        block in 1usize..5000,
        stopped in any::<bool>(),
    ) {
        let project = project(60);
        let score = new_score(&project, RATE);
        let (publisher, transport, mut engine) = engine();
        publisher.publish(snapshot(score.clone()));
        transport.play();
        play(&mut engine, before, block);
        if stopped {
            // The engine follows the seek while it is stopped.
            transport.stop();
            transport.seek(target);
            play(&mut engine, 100, block);
            transport.play();
        } else {
            transport.seek(target);
        }
        let played = play(&mut engine, 8000, block);
        let mut expected = vec![[0.0; 2]; 8000];
        score.render(&mut score.new_state(), target, &mut expected);
        prop_assert_eq!(bits(&played), bits(&expected));
        prop_assert_eq!(transport.position(), target + 8000);
    }
}

/// Samples at the end of a buffer that do not make a whole frame are zeroed,
/// and the playhead advances only by whole frames.
#[test]
fn trailing_samples_short_of_a_frame_are_zeroed() {
    let project = project(60);
    let whole = render(&project, RATE, 20);
    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(new_score(&project, RATE)));
    transport.play();

    // 5 stereo frames + 1 trailing sample.
    let mut out = vec![1.0; 11];
    engine.fill(&mut out, 2);
    let expected: Vec<f32> = whole[..5].iter().flatten().copied().collect();
    assert_eq!(
        out[..10].iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        expected.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
    );
    assert_eq!(out[10], 0.0);
    assert_eq!(transport.position(), 5);

    // 3 four-channel frames + 3 trailing samples.
    let mut out = vec![1.0; 15];
    engine.fill(&mut out, 4);
    assert_eq!(out[12..], [0.0, 0.0, 0.0]);
    assert_eq!(transport.position(), 8);

    // Shorter than a single frame: everything zeroed, playhead unchanged.
    let mut out = vec![1.0; 3];
    engine.fill(&mut out, 4);
    assert_eq!(out, [0.0, 0.0, 0.0]);
    assert_eq!(transport.position(), 8);
}

/// The meter across a loop boundary equals the peaks of the frames actually
/// played on both sides of the wrap.
#[test]
fn the_meter_measures_peaks_across_a_loop_boundary() {
    let mut history = History::default();
    for command in [
        Command::AddTrack,
        Command::AddTrack,
        Command::SetTrackPan { track: 0, pan: 0 },
        Command::SetTrackPan { track: 1, pan: 200 },
        Command::AddClip {
            track: 0,
            start: 0,
            length: 4 * PPQ,
        },
        Command::AddClip {
            track: 1,
            start: 0,
            length: 4 * PPQ,
        },
        // Track 0 (hard left) sounds just before the loop end (frames 10000..12000).
        Command::AddNote {
            id: 0,
            start: 2 * PPQ + PPQ / 2,
            length: PPQ / 2,
            pitch: 60,
            velocity: 100,
        },
        // Track 1 (hard right) sounds right at the loop start (frames 4000..6000).
        Command::AddNote {
            id: 1,
            start: PPQ,
            length: PPQ / 2,
            pitch: 67,
            velocity: 80,
        },
    ] {
        history.edit(Edit::Apply(command)).unwrap();
    }
    let project = history.present().clone();
    let score = new_score(&project, RATE).looped(PPQ..3 * PPQ);
    assert_eq!(score.looped_frames(), Some(4000..12_000));

    let (publisher, transport, mut engine) = engine();
    publisher.publish(snapshot(score));
    transport.seek(10_000);
    transport.play();
    // Single block crossing the loop end (10000..12000 then 4000..5000).
    let played = play(&mut engine, 3000, 3000);
    let expected_peaks = peaks(&played);
    assert!(
        expected_peaks[0] > 0.0 && expected_peaks[1] > 0.0,
        "both sides of the loop boundary contribute: {expected_peaks:?}"
    );
    assert_eq!(transport.take_peaks(), expected_peaks);
}
