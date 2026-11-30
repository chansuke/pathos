//! The conversion of audio to another sample rate (ADR 40).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::f64::consts::TAU;
use std::num::NonZeroU32;

use pathos_dsp::{MAX_RATIO, ResampleError, resample};
use proptest::prelude::*;

fn rate(rate: u32) -> NonZeroU32 {
    NonZeroU32::new(rate).unwrap()
}

fn convert<const CHANNELS: usize>(
    frames: &[[f32; CHANNELS]],
    from: u32,
    to: u32,
) -> Vec<[f32; CHANNELS]> {
    resample(frames, rate(from), rate(to)).unwrap()
}

fn bits<const CHANNELS: usize>(frames: &[[f32; CHANNELS]]) -> Vec<[u32; CHANNELS]> {
    frames.iter().map(|frame| frame.map(f32::to_bits)).collect()
}

/// Rates that a sound card uses, and some that share no factor with them.
fn any_rate() -> impl Strategy<Value = u32> {
    prop_oneof![
        prop::sample::select(vec![
            8_000u32, 11_025, 44_100, 48_000, 47_999, 88_200, 96_000, 192_000
        ]),
        8_000u32..200_000,
    ]
}

fn mono(length: std::ops::Range<usize>) -> impl Strategy<Value = Vec<[f32; 1]>> {
    prop::collection::vec([-1.0f32..1.0], length)
}

fn stereo(length: std::ops::Range<usize>) -> impl Strategy<Value = Vec<[f32; 2]>> {
    prop::collection::vec([-1.0f32..1.0, -1.0f32..1.0], length)
}

proptest! {
    // Each case computes the weights of its rates, which is slow in a debug
    // build.
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The result holds the frames whose time is before the end of the input:
    /// one frame less would end before it, and one more would not start
    /// before it.
    #[test]
    fn the_length_covers_the_input(
        frames in 0usize..200,
        from in any_rate(),
        to in any_rate(),
    ) {
        let length = convert(&vec![[0.0]; frames], from, to).len() as u64;
        let end = frames as u64 * u64::from(to);
        prop_assert!(length * u64::from(from) >= end);
        prop_assert!(length == 0 || (length - 1) * u64::from(from) < end);
    }

    /// Equal rates return every bit, also of values that are not numbers.
    #[test]
    fn equal_rates_return_the_same_bits(
        frames in prop::collection::vec(any::<[u32; 2]>(), 0..200),
        at in 1u32..,
    ) {
        let frames: Vec<[f32; 2]> =
            frames.iter().map(|frame| frame.map(f32::from_bits)).collect();
        prop_assert_eq!(bits(&convert(&frames, at, at)), bits(&frames));
    }

    /// Each channel of a stereo conversion is the mono conversion of it.
    #[test]
    fn the_channels_are_kept_apart(
        frames in stereo(1..300),
        from in any_rate(),
        to in any_rate(),
    ) {
        let both = convert(&frames, from, to);
        for channel in 0..2 {
            let alone: Vec<[f32; 1]> = frames.iter().map(|frame| [frame[channel]]).collect();
            let taken: Vec<[f32; 1]> = both.iter().map(|frame| [frame[channel]]).collect();
            prop_assert_eq!(bits(&taken), bits(&convert(&alone, from, to)));
        }
    }

    /// The sum of two sounds converts to the sum of their conversions, and a
    /// scaled sound to the scaled conversion.
    #[test]
    fn a_conversion_is_linear(
        frames in stereo(1..300),
        scale in -2.0f32..2.0,
        from in any_rate(),
        to in any_rate(),
    ) {
        let mixed: Vec<[f32; 1]> =
            frames.iter().map(|[a, b]| [a + scale * b]).collect();
        let mixed = convert(&mixed, from, to);
        for ([mixed], [a, b]) in mixed.iter().zip(convert(&frames, from, to)) {
            prop_assert!((mixed - (a + scale * b)).abs() < 1e-6);
        }
    }

    /// The same input gives the same bits each time.
    #[test]
    fn a_conversion_is_the_same_every_time(
        frames in mono(1..300),
        from in any_rate(),
        to in any_rate(),
    ) {
        prop_assert_eq!(
            bits(&convert(&frames, from, to)),
            bits(&convert(&frames, from, to))
        );
    }

    /// Silence stays silent, also in a long input of rates that share no
    /// factor.
    #[test]
    fn silence_stays_silent(from in any_rate(), to in any_rate()) {
        for [sample] in convert(&[[0.0]; 500], from, to) {
            prop_assert_eq!(sample, 0.0);
        }
    }

    /// An impulse has its peak on the output frame nearest to its time, so
    /// nothing is delayed. Going down in rate, the two frames around the
    /// impulse can be the same distance from it.
    #[test]
    fn an_impulse_stays_at_its_time(
        before in 0usize..3000,
        after in 1usize..500,
        from in any_rate(),
        to in any_rate(),
    ) {
        let mut frames = vec![[0.0]; before + after];
        frames[before] = [1.0];
        let out = convert(&frames, from, to);
        let peak = out
            .iter()
            .map(|[sample]| *sample)
            .fold(f32::NEG_INFINITY, f32::max);
        // The distance of an output frame from the impulse, in units of
        // 1 / (from * to) seconds.
        let distance = |frame: usize| {
            (frame as u64 * u64::from(from)).abs_diff(before as u64 * u64::from(to))
        };
        let nearest = (0..out.len()).map(distance).min().unwrap();
        prop_assert!(
            out.iter().enumerate().any(|(frame, [sample])| *sample == peak && distance(frame) == nearest),
            "peak {peak}"
        );
    }

    /// A constant keeps its value farther from the edges than the filter
    /// reaches.
    #[test]
    fn a_constant_is_kept(
        value in -1.0f32..1.0,
        from in any_rate(),
        to in any_rate(),
    ) {
        // The filter reaches 96 frames of the lower rate, rounded up.
        let low = from.min(to);
        let reach = |at: u32| (96 * u64::from(at)).div_ceil(u64::from(low)) as usize + 1;
        let out = convert(&vec![[value]; 2 * reach(from) + 100], from, to);
        let inner = &out[reach(to)..out.len() - reach(to)];
        prop_assert!(!inner.is_empty());
        for [sample] in inner {
            prop_assert!((sample - value).abs() <= 1e-7, "{sample} for {value}");
        }
    }
}

/// A tone of amplitude 0.5 at `frequency`, converted, without the frames that
/// the edges reach.
fn tone(frequency: f64, from: u32, to: u32) -> Vec<f64> {
    let frames: Vec<[f32; 1]> = (0..6000)
        .map(|frame| {
            let cycles = frequency * f64::from(frame) / f64::from(from);
            [(0.5 * (TAU * cycles).sin()) as f32]
        })
        .collect();
    let out = convert(&frames, from, to);
    out[500..out.len() - 500]
        .iter()
        .map(|[sample]| f64::from(*sample))
        .collect()
}

fn decibels(amplitude: f64) -> f64 {
    20.0 * amplitude.log10()
}

/// The level of a tone that would have the same power, relative to a tone of
/// amplitude 0.5.
fn level(samples: impl ExactSizeIterator<Item = f64>) -> f64 {
    let count = samples.len() as f64;
    let power: f64 = samples.map(|sample| sample * sample).sum::<f64>() / count;
    decibels((2.0 * power).sqrt() / 0.5)
}

/// The gain at `frequency`, and the level of everything else: the images of
/// the tone, their aliases and the rounding.
fn gain_and_rest(frequency: f64, from: u32, to: u32) -> (f64, f64) {
    let out = tone(frequency, from, to);
    let step = TAU * frequency / f64::from(to);
    // The least squares fit of a sine and a cosine of the same frequency.
    let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (frame, y) in out.iter().enumerate() {
        let (sin, cos) = (step * frame as f64).sin_cos();
        ss += sin * sin;
        cc += cos * cos;
        sc += sin * cos;
        ys += y * sin;
        yc += y * cos;
    }
    let determinant = ss * cc - sc * sc;
    let a = (ys * cc - yc * sc) / determinant;
    let b = (yc * ss - ys * sc) / determinant;
    let rest = out.iter().enumerate().map(|(frame, y)| {
        let (sin, cos) = (step * frame as f64).sin_cos();
        y - a * sin - b * cos
    });
    (decibels(a.hypot(b) / 0.5), level(rest))
}

/// The quality of the conversions between common rates and of one whose rates
/// share no factor. Up to 20 kHz the gain is within 0.00001 dB of 0 dB, and
/// everything that is not the tone is below -125 dB. From half the lower rate
/// on, a tone and its aliases are below -120 dB. Between the two the gain
/// falls, and the images stay below -120 dB.
#[test]
fn tones_pass_up_to_20_khz_and_nothing_else_does() {
    for (from, to) in [
        (44_100, 48_000),
        (48_000, 44_100),
        (96_000, 48_000),
        (44_100, 47_999),
    ] {
        let (mut lowest, mut highest) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut rest, mut images) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for frequency in [50.0, 997.0, 5003.0, 10_007.0, 15_013.0, 19_001.0, 20_000.0] {
            let (gain, other) = gain_and_rest(frequency, from, to);
            lowest = lowest.min(gain);
            highest = highest.max(gain);
            rest = rest.max(other);
        }
        for frequency in [20_500.0, 21_000.0, 21_500.0, 22_000.0] {
            images = images.max(gain_and_rest(frequency, from, to).1);
        }
        let mut aliases = f64::NEG_INFINITY;
        let (low, half) = (f64::from(from.min(to)) / 2.0, f64::from(from) / 2.0);
        for part in [0.001, 0.02, 0.05, 0.1, 0.3, 0.6, 0.99] {
            if from > to {
                let frequency = low + part * (half - low);
                aliases = aliases.max(level(tone(frequency, from, to).into_iter()));
            }
        }
        println!(
            "{from} to {to}: gain {lowest:.7} to {highest:.7} dB, rest {rest:.1} dB, \
             images near the edge {images:.1} dB, aliases {aliases:.1} dB"
        );
        assert!(lowest > -0.00001 && highest < 0.00001, "{from} to {to}");
        assert!(rest < -125.0, "{from} to {to}: {rest}");
        assert!(images < -120.0, "{from} to {to}: {images}");
        assert!(aliases < -120.0, "{from} to {to}: {aliases}");
    }
}

/// A conversion, hashed bit for bit. CI runs this on each platform it builds,
/// so a resampler that depends on the platform fails here. The rates cover
/// more and less than 1024 phases, up and down. A deliberate change to the
/// resampler changes the hashes, and the new values are written here with the
/// reason in the commit.
#[test]
fn a_conversion_is_the_same_everywhere() {
    // Noise from a linear congruential generator.
    let mut state = 1u32;
    let frames: Vec<[f32; 2]> = (0..3000)
        .map(|_| {
            [(); 2].map(|()| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 8) as f32 / 8_388_608.0 - 1.0
            })
        })
        .collect();
    let hashes = [
        (44_100, 48_000),
        (48_000, 44_100),
        (96_000, 48_000),
        (44_100, 47_999),
        (47_999, 22_050),
    ]
    .map(|(from, to)| {
        let hash = fnv1a(convert(&frames, from, to).as_flattened());
        format!("{from} to {to}: {hash:#018x}")
    });
    assert_eq!(
        hashes,
        [
            "44100 to 48000: 0x63894d5d20c220b9",
            "48000 to 44100: 0xf56d10d01186c986",
            "96000 to 48000: 0x3599ecd720366f8e",
            "44100 to 47999: 0xedadbed4557b050d",
            "47999 to 22050: 0xcc96a41b2472329b",
        ]
    );
}

/// FNV-1a over the bits of every sample.
fn fnv1a(samples: &[f32]) -> u64 {
    samples
        .iter()
        .flat_map(|sample| sample.to_bits().to_le_bytes())
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        })
}

/// A step at the largest values would ring past them, and stays finite.
#[test]
fn a_sample_past_the_range_becomes_the_largest_value() {
    for value in [f32::MAX, f32::MIN] {
        let out = convert(&[[value]; 500], 44_100, 48_000);
        assert!(out.iter().all(|[sample]| sample.is_finite()));
        let farthest = out.iter().filter(|[sample]| *sample == value).count();
        assert!(farthest > 0);
    }
}

/// Rates that share no factor, also the highest ones there are, take as much
/// work as others. Rates too far apart are an error in both directions.
#[test]
fn extreme_rates_are_converted_or_refused() {
    let frames = [[0.25f32]; 10];
    assert_eq!(convert(&frames, u32::MAX, u32::MAX - 1).len(), 10);
    assert_eq!(convert(&frames, u32::MAX - 1, u32::MAX).len(), 11);
    assert_eq!(convert(&frames, 1, MAX_RATIO).len(), 320);
    assert_eq!(convert(&frames, MAX_RATIO, 1).len(), 1);
    let high = 8000 * MAX_RATIO + 1;
    for (from, to) in [(8000, high), (high, 8000), (1, u32::MAX), (u32::MAX, 1)] {
        assert_eq!(
            resample(&frames, rate(from), rate(to)),
            Err(ResampleError::RatioTooLarge),
            "{from} to {to}"
        );
    }
    assert_eq!(
        ResampleError::RatioTooLarge.to_string(),
        "one sample rate is more than 32 times the other"
    );
}

/// A length past the memory is an error. Frames without channels take no
/// memory, so there can be as many as `usize` counts.
#[test]
fn a_result_that_does_not_fit_in_memory_is_refused() {
    let frames = vec![[0.0f32; 0]; usize::MAX];
    let error = resample(&frames, rate(1), rate(2)).unwrap_err();
    assert_eq!(error, ResampleError::TooLong);
    assert_eq!(
        error.to_string(),
        "the audio at the new rate does not fit in memory"
    );
}
