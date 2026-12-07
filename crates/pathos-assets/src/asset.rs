//! A piece of audio and what refers to it.

use std::fmt;
use std::num::NonZeroU32;

use crate::AssetId;

/// The bytes of a stored WAV file after its first 8 and before the samples:
/// the `WAVE` tag, an 18-byte `fmt ` chunk, a 4-byte `fact` chunk and the
/// header of the `data` chunk.
pub(crate) const HEADER_BYTES: u32 = 4 + (8 + 18) + (8 + 4) + 8;

/// The number of channels of an asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channels {
    Mono,
    Stereo,
}

impl Channels {
    /// The channels for a count of 1 or 2.
    pub fn new(count: u16) -> Option<Self> {
        match count {
            1 => Some(Self::Mono),
            2 => Some(Self::Stereo),
            _ => None,
        }
    }

    pub fn count(self) -> u16 {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
        }
    }
}

/// A piece of audio: one or more whole frames of finite samples, short enough
/// for a WAV file. It never changes.
///
/// A sample of -0.0 becomes 0.0, so two assets are equal exactly when every
/// bit of them is, and exactly when their ids are.
#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    id: AssetId,
    rate: NonZeroU32,
    channels: Channels,
    samples: Vec<f32>,
}

impl Asset {
    /// The audio of `samples`, frame by frame, and in each frame left before
    /// right.
    pub fn new(
        rate: NonZeroU32,
        channels: Channels,
        mut samples: Vec<f32>,
    ) -> Result<Self, InvalidAsset> {
        let channel_count = usize::from(channels.count());
        if !samples.len().is_multiple_of(channel_count) {
            return Err(InvalidAsset::PartialFrame);
        }
        check_size(rate, channels, (samples.len() / channel_count) as u64)?;
        for (index, sample) in samples.iter_mut().enumerate() {
            if !sample.is_finite() {
                let frame = (index / channel_count) as u64;
                return Err(InvalidAsset::NotFinite { frame });
            }
            if *sample == 0.0 {
                *sample = 0.0;
            }
        }
        Ok(Self {
            id: AssetId::of(rate, channels, &samples),
            rate,
            channels,
            samples,
        })
    }

    pub fn id(&self) -> AssetId {
        self.id
    }

    /// The sample rate in hertz.
    pub fn rate(&self) -> NonZeroU32 {
        self.rate
    }

    pub fn channels(&self) -> Channels {
        self.channels
    }

    /// The number of frames, which is never 0.
    pub fn frames(&self) -> u64 {
        self.samples.len() as u64 / u64::from(self.channels.count())
    }

    /// The samples, frame by frame, and in each frame left before right.
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// What a command states to use this asset.
    pub fn reference(&self) -> AssetRef {
        AssetRef {
            id: self.id,
            frames: self.frames(),
            rate: self.rate,
            channels: self.channels,
        }
    }
}

/// Checks that a file can hold audio of this size, before it is in memory.
/// A WAV file gives the bytes after its first 8, and the bytes in a second of
/// audio, as a `u32`.
pub(crate) fn check_size(
    rate: NonZeroU32,
    channels: Channels,
    frames: u64,
) -> Result<(), InvalidAsset> {
    let frame_bytes = 4 * u32::from(channels.count());
    if frames == 0 {
        return Err(InvalidAsset::Empty);
    }
    if frames > u64::from((u32::MAX - HEADER_BYTES) / frame_bytes) {
        return Err(InvalidAsset::TooLong);
    }
    if rate.get().checked_mul(frame_bytes).is_none() {
        return Err(InvalidAsset::RateTooHigh);
    }
    Ok(())
}

/// What a command states about an asset it uses. It may be wrong: loading
/// the asset checks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetRef {
    pub id: AssetId,
    pub frames: u64,
    /// The sample rate in hertz.
    pub rate: NonZeroU32,
    pub channels: Channels,
}

/// Why some audio cannot be an asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidAsset {
    /// There is no frame, so there is nothing to play.
    Empty,
    /// The last frame misses a channel.
    PartialFrame,
    /// A sample of `frame`, counted from 0, is infinite or not a number.
    NotFinite { frame: u64 },
    /// A WAV file cannot hold so many samples.
    TooLong,
    /// A WAV file cannot state such a sample rate.
    RateTooHigh,
}

impl fmt::Display for InvalidAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the audio is empty"),
            Self::PartialFrame => f.write_str("the last frame of the audio misses a channel"),
            Self::NotFinite { frame } => write!(
                f,
                "frame {frame} has a sample that is infinite or not a number"
            ),
            Self::TooLong => f.write_str("the audio is longer than the 4 GiB of a WAV file"),
            Self::RateTooHigh => f.write_str("the sample rate is too high for a WAV file"),
        }
    }
}

impl std::error::Error for InvalidAsset {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The most frames for which the size fields of a stored file do not
    /// overflow, and one more, for both layouts.
    #[test]
    fn an_asset_fits_in_a_wav_file() {
        let rate = NonZeroU32::new(48_000).unwrap();
        for (channels, frame_bytes) in [(Channels::Mono, 4), (Channels::Stereo, 8)] {
            let most = (u64::from(u32::MAX) - 50) / frame_bytes;
            assert_eq!(check_size(rate, channels, 1), Ok(()));
            assert_eq!(check_size(rate, channels, most), Ok(()));
            for frames in [most + 1, u64::MAX] {
                assert_eq!(
                    check_size(rate, channels, frames),
                    Err(InvalidAsset::TooLong)
                );
            }
        }
    }
}
