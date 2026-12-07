//! Conversion of audio to another sample rate (ADR 40). It runs off the audio
//! thread, so it allocates.
//!
//! Each output frame is a sum of input frames, weighted by a sinc with a
//! Kaiser window. The weights depend only on where the output frame falls
//! between two input frames, its phase. Positions are kept as whole numbers
//! of frames and of fractions of a frame, so they are exact however long the
//! audio is.

use std::f64::consts::PI;
use std::fmt;
use std::num::NonZeroU32;

/// The largest factor between the two rates. It bounds the input frames that
/// one output frame is made from to 6144.
pub const MAX_RATIO: u32 = 32;

/// The zero crossings of an uncut sinc on each side of the filter's center,
/// which is the reach of the filter in frames of the lower rate.
const REACH: u32 = 96;

/// The middle of the filter's slope, as a fraction of half the lower rate.
/// The slope ends at half the lower rate.
const CUTOFF: f64 = 0.955;

/// The shape of the Kaiser window: a higher value rejects more and makes the
/// slope wider.
const BETA: f64 = 12.5;

/// The most phases that weights are computed for, divided by the input frames
/// in one frame of the lower rate, so that all weights take at most 2 MB. 44.1
/// to 48 kHz has 160 phases and 44.1 to 192 kHz has 640. When two rates have
/// more than this, a frame between two phases is interpolated from both.
const MAX_PHASES: u64 = 1024;

/// Why audio cannot be converted to another rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResampleError {
    /// One rate is more than [`MAX_RATIO`] times the other.
    RatioTooLarge,
    /// The result does not fit in memory.
    TooLong,
}

impl fmt::Display for ResampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RatioTooLarge => write!(
                f,
                "one sample rate is more than {MAX_RATIO} times the other"
            ),
            Self::TooLong => f.write_str("the audio at the new rate does not fit in memory"),
        }
    }
}

impl std::error::Error for ResampleError {}

/// Converts `frames` from the rate `from` to the rate `to`. Every sample must
/// be finite. Equal rates return the same bits.
///
/// - Output frame `n` is at the time `n / to`, so nothing is delayed: an
///   impulse has its peak on the output frame nearest to its time.
/// - The result has every frame whose time is before the end of the input:
///   `frames.len() * to / from`, rounded up.
/// - The input is silent before its first frame and after its last one, so
///   its edges ring within the 96 frames of the lower rate around them, and
///   the part of the ringing outside the result is cut off.
/// - A constant keeps its value farther than that from the edges.
/// - Each channel is converted on its own.
/// - A sample past the range of `f32` becomes its largest finite value.
///
/// The filter passes up to 0.9 of half the lower rate and removes everything
/// from half the lower rate on. `tests/resample.rs` measures it from 44.1 to
/// 48 kHz, from 48 to 44.1 kHz, from 96 to 48 kHz and from 44.1 to 47.999
/// kHz: the gain up to 20 kHz is within 0.00001 dB of 0 dB, and images and
/// aliases are below -120 dB.
pub fn resample<const CHANNELS: usize>(
    frames: &[[f32; CHANNELS]],
    from: NonZeroU32,
    to: NonZeroU32,
) -> Result<Vec<[f32; CHANNELS]>, ResampleError> {
    if from == to {
        return Ok(frames.to_vec());
    }
    let (low, high) = (from.min(to).get(), from.max(to).get());
    if high.div_ceil(low) > MAX_RATIO {
        return Err(ResampleError::RatioTooLarge);
    }
    let divisor = gcd(from.get(), to.get());
    // Each output frame is `down / up` input frames after the one before.
    let down = u64::from(from.get() / divisor);
    let up = u64::from(to.get() / divisor);

    let length = output_length(frames.len(), up, down)?;
    let mut out = Vec::new();
    out.try_reserve_exact(length)
        .map_err(|_| ResampleError::TooLong)?;

    let filter = Filter::new(from.get(), to.get(), up);
    // The position of the output frame is `index + rest / up`.
    let mut index = 0;
    let mut rest = 0;
    for _ in 0..length {
        let phase = (rest * filter.phases / up) as usize;
        let between = rest * filter.phases % up;
        let mut sum = filter.apply(phase, frames, index);
        if between != 0 {
            let blend = between as f64 / up as f64;
            let next = filter.apply(phase + 1, frames, index);
            for (sum, next) in sum.iter_mut().zip(next) {
                *sum += blend * (next - *sum);
            }
        }
        out.push(sum.map(|sample| sample.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32));
        rest += down;
        index += (rest / up) as usize;
        rest %= up;
    }
    Ok(out)
}

/// `frames * up / down`, rounded up.
fn output_length(frames: usize, up: u64, down: u64) -> Result<usize, ResampleError> {
    let length = (frames as u128 * u128::from(up)).div_ceil(u128::from(down));
    usize::try_from(length).map_err(|_| ResampleError::TooLong)
}

/// The weights of the input frames for each phase.
struct Filter {
    /// The input frames on each side of a position that count.
    half: usize,
    /// The phases that one input frame is divided into.
    phases: u64,
    /// `2 * half` weights for each phase from 0 to `phases`, both included.
    weights: Vec<f64>,
}

impl Filter {
    /// The filter for `up` phases, or as many as [`MAX_PHASES`] allows.
    fn new(from: u32, to: u32, up: u64) -> Self {
        let high = from.max(to);
        let half = (u64::from(REACH) * u64::from(high)).div_ceil(u64::from(to));
        let phases = up.min(MAX_PHASES * u64::from(to) / u64::from(high));
        // Input frames to frames of the lower rate.
        let scale = f64::from(to) / f64::from(high);
        let mut weights = Vec::with_capacity((2 * half * (phases + 1)) as usize);
        for phase in 0..=phases {
            let start = weights.len();
            let fraction = phase as f64 / phases as f64;
            for tap in 1..=2 * half {
                let distance = tap as f64 - half as f64 - fraction;
                weights.push(kernel(distance * scale));
            }
            // The weights of a phase add up to 1, so a constant is kept.
            let total: f64 = weights[start..].iter().sum();
            for weight in &mut weights[start..] {
                *weight /= total;
            }
        }
        Self {
            half: half as usize,
            phases,
            weights,
        }
    }

    /// The weighted sum around `phase` after the input frame `index`. The sum
    /// is kept in four lanes in a fixed order, so that it is fast and the
    /// same everywhere.
    fn apply<const CHANNELS: usize>(
        &self,
        phase: usize,
        frames: &[[f32; CHANNELS]],
        index: usize,
    ) -> [f64; CHANNELS] {
        let taps = 2 * self.half;
        let weights = &self.weights[phase * taps..][..taps];
        // The first weight is for the frame `half - 1` before `index`. Those
        // before the first frame and after the last one are for silence.
        let silent = (self.half - 1).saturating_sub(index);
        let first = index + 1 + silent - self.half;
        let mut lanes = [[0.0; CHANNELS]; 4];
        for (frames, weights) in frames[first..].chunks(4).zip(weights[silent..].chunks(4)) {
            for ((lane, frame), weight) in lanes.iter_mut().zip(frames).zip(weights) {
                for (sum, sample) in lane.iter_mut().zip(frame) {
                    *sum += weight * f64::from(*sample);
                }
            }
        }
        let [a, b, c, d] = lanes;
        std::array::from_fn(|channel| (a[channel] + b[channel]) + (c[channel] + d[channel]))
    }
}

/// The filter at `time`, in frames of the lower rate from its center, up to a
/// constant factor.
fn kernel(time: f64) -> f64 {
    let time = time.abs();
    let edge = time / f64::from(REACH);
    let inside = 1.0 - edge * edge;
    if inside < 0.0 {
        return 0.0;
    }
    let sinc = if time == 0.0 {
        CUTOFF
    } else {
        sin_pi(CUTOFF * time) / (PI * time)
    };
    sinc * bessel_i0(BETA * BETA / 4.0 * inside)
}

/// The modified Bessel function I0 of `x`, given `x * x / 4` from 0 to 40.
/// The Kaiser window is a function of this square, so it needs no square root.
fn bessel_i0(quarter_square: f64) -> f64 {
    polynomial(&BESSEL_I0, quarter_square)
}

/// The sine of `PI * x`, for an `x` that is not negative.
fn sin_pi(x: f64) -> f64 {
    // The sine repeats with its sign flipped at each whole number, so the
    // rest lies between -0.5 and 0.5. The cast rounds down.
    let whole = (x + 0.5) as u64;
    let rest = x - whole as f64;
    let sine = rest * polynomial(&SINE, rest * rest);
    if whole.is_multiple_of(2) { sine } else { -sine }
}

/// The sum of each factor times a power of `x`, which starts at 1.
fn polynomial(factors: &[f64], x: f64) -> f64 {
    factors
        .iter()
        .rev()
        .fold(0.0, |sum, factor| sum * x + factor)
}

/// The power series of I0: one over the square of each factorial. The first
/// term left out is below 1e-20 for `x` up to 12.5.
const BESSEL_I0: [f64; 36] = {
    let mut table = [1.0; 36];
    let mut index = 1;
    while index < table.len() {
        table[index] = table[index - 1] / (index * index) as f64;
        index += 1;
    }
    table
};

/// The Taylor series of the sine of `PI * x`: the factors of `x`, `x^3` and
/// so on. The first term left out is below 1e-20 for `x` up to 0.5.
const SINE: [f64; 12] = {
    let mut table = [PI; 12];
    let mut index = 1;
    while index < table.len() {
        let order = (2 * index * (2 * index + 1)) as f64;
        table[index] = -table[index - 1] * PI * PI / order;
        index += 1;
    }
    table
};

const fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A factor that both rates have does not change the length. These rates
    /// are low, so a ratio that keeps the factor still gives a short result.
    /// With the usual rates it would be tens of thousands of times too long,
    /// and the other tests would not end in time.
    #[test]
    fn a_common_factor_does_not_change_the_length() {
        let length = |from, to| {
            let rate = |rate| NonZeroU32::new(rate).unwrap();
            resample(&[[0.0]; 10], rate(from), rate(to)).map(|out| out.len())
        };
        assert_eq!(length(2, 4), Ok(20));
        assert_eq!(length(4, 2), Ok(5));
    }

    /// Only an input of frames without channels can be long enough for a
    /// length that does not fit. A call of `resample` with one would go
    /// through every frame if it did not refuse it, so this checks the
    /// lengths alone, and also the longest ones that fit.
    #[test]
    fn a_length_is_exact_or_refused() {
        assert_eq!(output_length(441, 160, 147), Ok(480));
        assert_eq!(output_length(442, 160, 147), Ok(482));
        assert_eq!(output_length(usize::MAX, 1, 32), Ok(1 << 59));
        assert_eq!(output_length(usize::MAX, 1, 1), Ok(usize::MAX));
        assert_eq!(
            output_length(usize::MAX, 147, 146),
            Err(ResampleError::TooLong)
        );
        assert_eq!(
            ResampleError::TooLong.to_string(),
            "the audio at the new rate does not fit in memory"
        );
    }
}
