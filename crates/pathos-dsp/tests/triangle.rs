//! The triangle instrument against its formula (ADR 15, ADR 38): for each
//! voice, a triangle wave of a length in frames, added up in the order of the
//! note-ons.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::num::NonZeroU32;

use pathos_dsp::DeviceEvent::{NoteOff, NoteOn};
use pathos_dsp::{Device, DeviceEvent, FREQUENCIES, Frame, MAX_VOICES, Tone, Triangle, Voices};
use proptest::prelude::*;

const RATE: u32 = 48_000;

/// The frames of a fade at [`RATE`].
const FADE: u64 = 240;

/// A voice as it is heard: from frame `on` of the render, for `length` frames.
#[derive(Clone, Copy, Debug)]
struct Heard {
    pitch: u8,
    velocity: u8,
    on: usize,
    length: u64,
}

fn rate(rate: u32) -> NonZeroU32 {
    NonZeroU32::new(rate).unwrap()
}

fn triangle(hz: u32) -> Triangle {
    Triangle {
        rate: rate(hz),
        gains: [1.0, 1.0],
        master: 1.0,
    }
}

/// The formula of one sample of a voice, `since` frames after its note-on.
fn formula(device: &Triangle, voice: Heard, since: usize) -> Frame {
    let hz = device.rate.get();
    let ramp = (hz / 200).max(1) as f32;
    let cycles = f64::from(FREQUENCIES[usize::from(voice.pitch)]) / f64::from(hz);
    let step = cycles - cycles.trunc();
    let envelope = ((since + 1) as f32 / ramp)
        .min((voice.length - since as u64) as f32 / ramp)
        .min(1.0);
    let turns = since as f64 * step;
    let phase = (turns - turns.trunc()) as f32;
    let wave = 4.0 * (phase - 0.5).abs() - 1.0;
    device
        .gains
        .map(|gain| f32::from(voice.velocity) / 127.0 * gain * device.master * envelope * wave)
}

/// The first `frames` frames of `voices`, added up in their order.
fn expected(device: &Triangle, voices: &[Heard], frames: usize) -> Vec<Frame> {
    let mut out = vec![[0.0; 2]; frames];
    for &voice in voices {
        for (since, frame) in out.iter_mut().skip(voice.on).enumerate() {
            if since as u64 >= voice.length {
                break;
            }
            let [left, right] = formula(device, voice, since);
            frame[0] += left;
            frame[1] += right;
        }
    }
    out
}

/// Sends `events` and returns the next `frames` frames.
fn run(device: &Triangle, state: &mut Voices, events: &[DeviceEvent], frames: usize) -> Vec<Frame> {
    let mut out = vec![[0.0; 2]; frames];
    device.process(state, events.iter().copied(), &mut out);
    out
}

fn bits(frames: &[Frame]) -> Vec<[u32; 2]> {
    frames.iter().map(|frame| frame.map(f32::to_bits)).collect()
}

const fn on(pitch: u8, length: u64) -> DeviceEvent {
    NoteOn {
        pitch,
        velocity: 127,
        length,
    }
}

const fn heard(pitch: u8, on: usize, length: u64) -> Heard {
    Heard {
        pitch,
        velocity: 127,
        on,
        length,
    }
}

fn rates() -> impl Strategy<Value = u32> {
    prop_oneof![Just(44_100u32), Just(RATE), 100u32..8000, Just(1)]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A note is its formula, bit for bit, however it is cut into runs, and
    /// it ends by itself. What `out` held before stays in the sum.
    #[test]
    fn a_note_is_its_formula_in_runs_of_any_size(
        pitch in 0u8..128,
        velocity in 1u8..128,
        length in 1u64..4000,
        hz in rates(),
        gains in prop::array::uniform2(0.0f32..2.0),
        master in 0.0f32..2.0,
        sizes in prop::collection::vec(0usize..900, 1..20),
    ) {
        let device = Triangle { rate: rate(hz), gains, master };
        let note = Heard { pitch, velocity, on: 0, length };
        let frames: usize = sizes.iter().sum();
        let mut played = vec![[0.25, -0.5]; frames];
        let mut state = device.new_state();
        let mut note_on = Some(NoteOn { pitch, velocity, length });
        let mut rest = &mut played[..];
        for size in sizes {
            let (run, later) = rest.split_at_mut(size);
            rest = later;
            device.process(&mut state, note_on.take().into_iter(), run);
        }
        let mut sum = expected(&device, &[note], frames);
        for frame in &mut sum {
            *frame = [0.25 + frame[0], -0.5 + frame[1]];
        }
        prop_assert_eq!(bits(&played), bits(&sum));
    }

    /// A note-off before the end of a note leaves one fade of it, by the same
    /// formula, and one within the last fade changes nothing.
    #[test]
    fn a_note_off_leaves_at_most_one_fade(
        pitch in 0u8..128,
        length in 1u64..3000,
        off in 0usize..3000,
        hz in rates(),
    ) {
        let device = triangle(hz);
        let fade = u64::from((hz / 200).max(1));
        let mut state = device.new_state();
        let mut played = run(&device, &mut state, &[on(pitch, length)], off);
        played.extend(run(&device, &mut state, &[NoteOff { pitch }], 3000));
        let released = expected(&device, &[heard(pitch, 0, length.min(off as u64 + fade))], off + 3000);
        // The end of the fade is known only from the note-off on.
        let whole = expected(&device, &[heard(pitch, 0, length)], off);
        prop_assert_eq!(bits(&played[..off]), bits(&whole));
        prop_assert_eq!(bits(&played[off..]), bits(&released[off..]));
    }

    /// Between two frames a released note moves no more than the wave at full
    /// level and the fade move it, also when the note-off comes while it
    /// fades in.
    #[test]
    fn an_early_release_does_not_jump(pitch in 0u8..100, off in 1usize..1000) {
        let device = triangle(RATE);
        let mut state = device.new_state();
        let mut played = run(&device, &mut state, &[on(pitch, 100_000)], off);
        played.extend(run(&device, &mut state, &[NoteOff { pitch }], 300));
        let step = FREQUENCIES[usize::from(pitch)] / RATE as f32;
        let largest = 4.0 * step + 1.0 / FADE as f32 + 1e-5;
        for (frame, pair) in played.windows(2).enumerate() {
            let jump = (pair[1][0] - pair[0][0]).abs();
            prop_assert!(jump <= largest, "frame {}: {} over {}", frame, jump, largest);
        }
        prop_assert_eq!(played[played.len() - 1], [0.0; 2], "the fade ends in silence");
    }
}

/// A note-off releases the voice of its pitch that still sounds, not the tail
/// of an earlier one, nor a voice of another pitch.
#[test]
fn a_note_off_releases_only_the_unreleased_voice_of_its_pitch() {
    let device = triangle(RATE);
    let mut state = device.new_state();
    let mut played = run(&device, &mut state, &[on(60, 5000), on(64, 600)], 1000);
    let off = NoteOff { pitch: 60 };
    played.extend(run(&device, &mut state, &[off, on(60, 5000)], 100));
    // The first voice of pitch 60 still fades out.
    played.extend(run(&device, &mut state, &[off], 50));
    // Every voice is released, so this changes nothing.
    played.extend(run(&device, &mut state, &[off], 1000));
    let voices = [
        heard(60, 0, 1000 + FADE),
        heard(64, 0, 600),
        heard(60, 1000, 100 + FADE),
    ];
    let whole = expected(
        &device,
        &[heard(60, 0, 5000), heard(64, 0, 600)],
        played.len(),
    );
    assert_eq!(bits(&played[..1000]), bits(&whole[..1000]));
    let released = expected(&device, &voices, played.len());
    assert_eq!(bits(&played[1100..]), bits(&released[1100..]));
}

/// A full store drops its oldest released voice for a new one, keeps the
/// order of the others, and never drops one that is not released before it.
#[test]
fn a_full_store_drops_the_oldest_released_voice() {
    let device = triangle(RATE);
    let mut state = device.new_state();
    let mut voices = vec![heard(60, 0, 10_000)];
    let mut events = vec![on(60, 10_000)];
    for index in 1..MAX_VOICES {
        // Different velocities tell the voices apart.
        let velocity = (index % 127 + 1) as u8;
        events.extend([
            NoteOn {
                pitch: 72,
                velocity,
                length: 10_000,
            },
            NoteOff { pitch: 72 },
        ]);
        voices.push(Heard {
            pitch: 72,
            velocity,
            on: 0,
            length: FADE,
        });
    }
    let mut full = state.clone();
    assert_eq!(
        bits(&run(&device, &mut full, &events, 100)),
        bits(&expected(&device, &voices, 100)),
        "{MAX_VOICES} voices fit"
    );
    events.extend([on(65, 10_000), on(67, 10_000)]);
    voices.drain(1..3);
    voices.extend([heard(65, 0, 10_000), heard(67, 0, 10_000)]);
    assert_eq!(
        bits(&run(&device, &mut state, &events, 1000)),
        bits(&expected(&device, &voices, 1000))
    );
}

/// Note-ons without their note-offs fill the store with voices that are not
/// released. The oldest then makes room, and nothing panics.
#[test]
fn a_store_full_of_unreleased_voices_drops_the_oldest() {
    let device = triangle(RATE);
    let mut state = device.new_state();
    let voices: Vec<_> = (0..MAX_VOICES + 3)
        .map(|index| heard((index % 128) as u8, 0, 1000 + index as u64))
        .collect();
    let events: Vec<_> = voices
        .iter()
        .map(|voice| on(voice.pitch, voice.length))
        .collect();
    assert_eq!(
        bits(&run(&device, &mut state, &events, 2000)),
        bits(&expected(&device, &voices[3..], 2000))
    );
}

/// Voices that ended leave room in the store: it fills only with those that
/// sound.
#[test]
fn an_ended_voice_leaves_the_store() {
    let device = triangle(RATE);
    let mut state = device.new_state();
    let long = heard(60, 0, 5000);
    run(&device, &mut state, &[on(60, 5000)], 0);
    for _ in 0..2 {
        let short = [on(72, 1); MAX_VOICES - 1];
        run(&device, &mut state, &short, 1);
    }
    assert_eq!(
        bits(&run(&device, &mut state, &[], 100)),
        bits(&expected(&device, &[long], 102)[2..])
    );
}

/// A reset silences every voice, and what follows is the sound of a new
/// state.
#[test]
fn a_reset_makes_the_state_new() {
    let device = triangle(RATE);
    let mut state = device.new_state();
    run(&device, &mut state, &[on(60, 5000), on(64, 5000)], 100);
    run(&device, &mut state, &[NoteOff { pitch: 64 }], 10);
    device.reset(&mut state);
    assert_eq!(run(&device, &mut state, &[], 300), vec![[0.0; 2]; 300]);
    assert_eq!(
        bits(&run(&device, &mut state, &[on(60, 400)], 500)),
        bits(&expected(&device, &[heard(60, 0, 400)], 500))
    );
}

/// A change of the gains is heard on a note that sounds.
#[test]
fn the_gains_are_read_while_a_note_sounds() {
    let loud = triangle(RATE);
    let quiet = Triangle {
        gains: [0.5, 0.0],
        master: 0.7,
        ..loud.clone()
    };
    let mut state = loud.new_state();
    let note = heard(60, 0, 1000);
    let before = run(&loud, &mut state, &[on(60, 1000)], 500);
    let after = run(&quiet, &mut state, &[], 500);
    assert_eq!(bits(&before), bits(&expected(&loud, &[note], 1000)[..500]));
    assert_eq!(bits(&after), bits(&expected(&quiet, &[note], 1000)[500..]));
}

/// No event makes the device panic: pitches above 127 do not sound, a note of
/// no frames is silent, and the longest note sounds and can be released.
#[test]
fn events_at_their_limits_do_not_panic() {
    let device = triangle(RATE);
    let mut state = device.new_state();
    let silent = [
        on(128, 100),
        on(255, 100),
        on(60, 0),
        NoteOff { pitch: 200 },
    ];
    assert_eq!(run(&device, &mut state, &silent, 10), vec![[0.0; 2]; 10]);
    let played = run(&device, &mut state, &[on(127, u64::MAX)], 1000);
    assert_eq!(
        bits(&played),
        bits(&expected(&device, &[heard(127, 0, u64::MAX)], 1000))
    );
    run(&device, &mut state, &[NoteOff { pitch: 127 }], 240);
    assert_eq!(run(&device, &mut state, &[], 10), vec![[0.0; 2]; 10]);
}

/// A tone that starts in its middle is the rest of the whole tone, and one
/// that starts past its end is silent.
#[test]
fn a_tone_can_start_in_its_middle() {
    let device = triangle(RATE);
    let whole = expected(&device, &[heard(69, 0, 960)], 1000);
    for elapsed in [0, 100, 900, 960, 999] {
        let mut out = vec![[0.0; 2]; 1000 - elapsed];
        Tone::new(FREQUENCIES[69], device.rate, elapsed as u64, 960).add([1.0; 2], &mut out);
        assert_eq!(bits(&out), bits(&whole[elapsed..]), "from frame {elapsed}");
    }
}

/// The frequencies are those of equal temperament, with A4 at exactly 440 Hz.
#[test]
fn the_frequencies_are_in_equal_temperament() {
    assert_eq!(FREQUENCIES[69], 440.0);
    for (pitch, &frequency) in FREQUENCIES.iter().enumerate() {
        let exact = 440.0 * ((pitch as f64 - 69.0) / 12.0).exp2();
        let error = (f64::from(frequency) / exact - 1.0).abs();
        assert!(error < 1e-5, "pitch {pitch}: {frequency} Hz, not {exact}");
    }
}
