//! The name of an asset: the SHA-256 hash of its encoding.
//!
//! The encoding is these bytes, one after another, with every number in
//! little-endian order. A change to it needs another domain prefix, so that
//! an old id never names other audio.
//!
//! | Bytes | Value |
//! |---|---|
//! | 0 to 15 | the domain prefix: `pathos-asset-v1` in ASCII, then a zero byte |
//! | 16 to 19 | the sample rate in hertz, as a `u32` |
//! | 20 to 23 | the number of channels, 1 or 2, as a `u32` |
//! | 24 to 31 | the number of frames, as a `u64` |
//! | from 32 | the bits of each `f32` sample, frame by frame, and in each frame left before right |
//!
//! Every field before the samples has a fixed size, so the values can be read
//! back from the bytes, and two assets never have the same encoding.

use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;

use sha2::{Digest, Sha256};

use crate::Channels;

const DOMAIN: &[u8; 16] = b"pathos-asset-v1\0";

/// The id of an asset. It prints as 64 lowercase hexadecimal digits and
/// parses from nothing else, so it is safe as a file name.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetId([u8; 32]);

impl AssetId {
    /// The id of the audio of an asset.
    pub(crate) fn of(rate: NonZeroU32, channels: Channels, samples: &[f32]) -> Self {
        let mut hash = Sha256::new();
        encode(rate, channels, samples, |bytes| hash.update(bytes));
        Self(hash.finalize().into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }
}

/// Writes `bytes` as lowercase hexadecimal digits, two for each byte.
pub(crate) fn write_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

/// Passes the encoding of the audio to `out`, piece by piece.
fn encode(rate: NonZeroU32, channels: Channels, samples: &[f32], mut out: impl FnMut(&[u8])) {
    let channels = channels.count();
    out(DOMAIN);
    out(&rate.get().to_le_bytes());
    out(&u32::from(channels).to_le_bytes());
    out(&(samples.len() as u64 / u64::from(channels)).to_le_bytes());
    for bytes in sample_bytes(samples) {
        out(&bytes);
    }
}

/// The bits of `samples` in little-endian order, in pieces.
pub(crate) fn sample_bytes(samples: &[f32]) -> impl Iterator<Item = Vec<u8>> {
    samples.chunks(16 * 1024).map(|samples| {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    })
}

impl fmt::Display for AssetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

impl fmt::Debug for AssetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AssetId({self})")
    }
}

/// Text that is not an asset id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidAssetId;

impl fmt::Display for InvalidAssetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not 64 lowercase hexadecimal digits")
    }
}

impl std::error::Error for InvalidAssetId {}

impl FromStr for AssetId {
    type Err = InvalidAssetId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits: &[u8; 64] = text.as_bytes().try_into().map_err(|_| InvalidAssetId)?;
        let mut id = [0; 32];
        for (byte, &[high, low]) in id.iter_mut().zip(digits.as_chunks().0) {
            *byte = 16 * digit(high)? + digit(low)?;
        }
        Ok(Self(id))
    }
}

fn digit(digit: u8) -> Result<u8, InvalidAssetId> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        _ => Err(InvalidAssetId),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::Asset;

    fn encoding(asset: &Asset) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode(asset.rate(), asset.channels(), asset.samples(), |piece| {
            bytes.extend_from_slice(piece);
        });
        bytes
    }

    /// Reads the values back from an encoding.
    fn decode(bytes: &[u8]) -> Option<Asset> {
        let (domain, bytes) = bytes.split_first_chunk()?;
        let (rate, bytes) = bytes.split_first_chunk()?;
        let (channels, bytes) = bytes.split_first_chunk()?;
        let (frames, bytes) = bytes.split_first_chunk()?;
        let (samples, []) = bytes.as_chunks() else {
            return None;
        };
        let asset = Asset::new(
            NonZeroU32::new(u32::from_le_bytes(*rate))?,
            Channels::new(u32::from_le_bytes(*channels).try_into().ok()?)?,
            samples.iter().copied().map(f32::from_le_bytes).collect(),
        )
        .ok()?;
        (domain == DOMAIN && u64::from_le_bytes(*frames) == asset.frames()).then_some(asset)
    }

    fn asset() -> impl Strategy<Value = Asset> {
        use prop::num::f32::{NORMAL, SUBNORMAL, ZERO};
        let sample = NORMAL | SUBNORMAL | ZERO;
        (
            1u32..500_000,
            any::<bool>(),
            prop::collection::vec([sample, sample], 1..100),
        )
            .prop_map(|(rate, stereo, frames)| {
                let channels = if stereo {
                    Channels::Stereo
                } else {
                    Channels::Mono
                };
                let rate = NonZeroU32::new(rate).unwrap();
                Asset::new(rate, channels, frames.concat()).unwrap()
            })
    }

    proptest! {
        /// An encoding gives back the asset it came from, so two assets never
        /// share one.
        #[test]
        fn an_encoding_gives_the_asset_back(asset in asset()) {
            prop_assert_eq!(decode(&encoding(&asset)), Some(asset));
        }

        /// The same samples in another layout or at another rate are another
        /// encoding.
        #[test]
        fn the_layout_and_the_rate_change_the_encoding(asset in asset()) {
            let channels = match asset.channels() {
                Channels::Mono => Channels::Stereo,
                Channels::Stereo => Channels::Mono,
            };
            let rate = asset.rate().checked_add(1).unwrap();
            for other in [
                Asset::new(asset.rate(), channels, asset.samples().to_vec()),
                Asset::new(rate, asset.channels(), asset.samples().to_vec()),
            ] {
                let other = other.unwrap();
                prop_assert_ne!(encoding(&other), encoding(&asset));
                prop_assert_ne!(other.id(), asset.id());
            }
        }
    }

    /// The bytes of an encoding, one by one, also when the samples come in
    /// several pieces.
    #[test]
    fn an_encoding_has_the_documented_bytes() {
        let mut samples = vec![1.0, -0.5];
        samples.resize(40_000, 0.25);
        let rate = NonZeroU32::new(48_000).unwrap();
        let asset = Asset::new(rate, Channels::Stereo, samples).unwrap();
        let mut expected = b"pathos-asset-v1\0".to_vec();
        expected.extend([0x80, 0xbb, 0, 0]);
        expected.extend([2, 0, 0, 0]);
        expected.extend([0x20, 0x4e, 0, 0, 0, 0, 0, 0]);
        expected.extend([0, 0, 0x80, 0x3f]);
        expected.extend([0, 0, 0, 0xbf]);
        expected.extend([0, 0, 0x80, 0x3e].repeat(39_998));
        assert_eq!(encoding(&asset), expected);
    }
}
