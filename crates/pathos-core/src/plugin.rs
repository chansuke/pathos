//! The plugin of a track and the audio it is frozen to (ADR 41).
//!
//! The identifier and the hash are tokens, which can be built only from text
//! that the model accepts. They have a fixed size, so a command stays a plain
//! value.

use std::fmt;

/// The most characters of a [`PluginIdentifier`].
#[cfg(not(kani))]
const MAX_IDENTIFIER: usize = 128;

/// Kani gets one byte, since it copies every byte of an identifier with each
/// command and plugin, and no command reads one (ADR 11).
#[cfg(kani)]
const MAX_IDENTIFIER: usize = 1;

/// What a plugin is called in its format: one word of 1 to 128 printable ASCII
/// characters.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct PluginIdentifier {
    /// The characters, then zeros.
    bytes: [u8; MAX_IDENTIFIER],
}

impl PluginIdentifier {
    /// The identifier `text`, unless it is not one.
    pub fn new(text: &str) -> Option<Self> {
        let mut bytes = [0; MAX_IDENTIFIER];
        bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        let valid = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic());
        valid.then_some(PluginIdentifier { bytes })
    }
}

impl fmt::Display for PluginIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text: String = self
            .bytes
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| char::from(*byte))
            .collect();
        f.pad(&text)
    }
}

impl fmt::Debug for PluginIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PluginIdentifier({self})")
    }
}

/// The hash of an asset (ADR 40) or of a plugin's state (ADR 41), written as
/// 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct ContentHash {
    /// The first 32 digits. Two numbers are compared without a loop, which
    /// the Kani harnesses rely on.
    high: u128,
    low: u128,
}

impl ContentHash {
    /// The hash `text`, unless it is not one.
    pub fn new(text: &str) -> Option<Self> {
        let digit = |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if text.len() != 64 || !text.bytes().all(digit) {
            return None;
        }
        let (high, low) = text.split_at(32);
        Some(ContentHash {
            high: u128::from_str_radix(high, 16).ok()?,
            low: u128::from_str_radix(low, 16).ok()?,
        })
    }

    /// The hash whose digits are those of `bytes`, two for each byte.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        ContentHash {
            high: u128::from_be_bytes(std::array::from_fn(|index| bytes[index])),
            low: u128::from_be_bytes(std::array::from_fn(|index| bytes[16 + index])),
        }
    }

    /// The bytes that [`from_bytes`](Self::from_bytes) makes the hash from.
    pub fn to_bytes(self) -> [u8; 32] {
        let mut bytes = [0; 32];
        bytes[..16].copy_from_slice(&self.high.to_be_bytes());
        bytes[16..].copy_from_slice(&self.low.to_be_bytes());
        bytes
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}{:032x}", self.high, self.low)
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({self})")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum PluginFormat {
    Clap,
    Vst3,
    Au,
}

impl PluginFormat {
    /// The format that `name` names.
    pub fn new(name: &str) -> Option<Self> {
        match name {
            "clap" => Some(PluginFormat::Clap),
            "vst3" => Some(PluginFormat::Vst3),
            "au" => Some(PluginFormat::Au),
            _ => None,
        }
    }
}

impl fmt::Display for PluginFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PluginFormat::Clap => "clap",
            PluginFormat::Vst3 => "vst3",
            PluginFormat::Au => "au",
        })
    }
}

/// A reference to an asset, a piece of audio (ADR 40). Only this crate makes
/// one, so its numbers are in range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[non_exhaustive]
pub struct AssetRef {
    pub hash: ContentHash,
    /// Not 0.
    pub frames: u32,
    /// In samples per second, and not 0.
    pub rate: u32,
    /// 1 or 2.
    pub channels: u8,
}

impl AssetRef {
    /// The reference with these numbers, unless one is out of range.
    pub(crate) fn new(hash: ContentHash, frames: u64, rate: u64, channels: u64) -> Option<Self> {
        let channels = match channels {
            1 => 1,
            2 => 2,
            _ => return None,
        };
        Some(AssetRef {
            hash,
            frames: u32::try_from(frames).ok().filter(|frames| *frames > 0)?,
            rate: u32::try_from(rate).ok().filter(|rate| *rate > 0)?,
            channels,
        })
    }
}

/// What an edit refers to outside the project file, in the folder beside it
/// (ADR 40, ADR 41).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reference {
    Asset(AssetRef),
    /// The state of a plugin.
    State(ContentHash),
}

/// A plugin on a track. Its parameters are in
/// [`Project::parameters`](crate::Project::parameters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Plugin {
    pub format: PluginFormat,
    pub identifier: PluginIdentifier,
    /// The hash of the state, which holds a value of every parameter.
    pub state: Option<ContentHash>,
    /// The freeze of the track: what the plugin played when the track was
    /// frozen. The model keeps it beside the plugin; here it cannot outlive
    /// the plugin it needs.
    pub freeze: Option<AssetRef>,
}

/// A value that a command gave to a parameter of a plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Parameter {
    pub id: u32,
    /// The bits of the value as a 64-bit float.
    pub value: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identifier_is_one_word_of_printable_ascii() {
        let longest = "~".repeat(128);
        for text in ["!", "org.example:synth/2", longest.as_str()] {
            assert_eq!(PluginIdentifier::new(text).unwrap().to_string(), text);
        }
        let too_long = "a".repeat(129);
        for text in ["", "a b", " ", "a\t", "\0", "a\u{7f}", "é", &too_long] {
            assert_eq!(PluginIdentifier::new(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_hash_is_64_lowercase_hex_digits() {
        let ordered = "0123456789abcdef".repeat(4);
        let leading_zeros = format!("{}1{}2", "0".repeat(31), "0".repeat(31));
        for text in [&ordered, &leading_zeros, &"f".repeat(64)] {
            assert_eq!(ContentHash::new(text).unwrap().to_string(), *text);
        }
        assert_ne!(ContentHash::new(&ordered), ContentHash::new(&leading_zeros));
        for text in [
            String::new(),
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
            format!("+{}", "a".repeat(63)),
            format!("{}+{}", "a".repeat(32), "a".repeat(31)),
            "é".repeat(32),
        ] {
            assert_eq!(ContentHash::new(&text), None, "{text:?}");
        }
    }

    #[test]
    fn a_hash_is_its_digits_in_bytes() {
        let text = "00".repeat(15) + "01fe" + &"20".repeat(14) + "0a";
        let hash = ContentHash::new(&text).unwrap();
        let mut bytes = [0x20; 32];
        bytes[..15].fill(0);
        bytes[15] = 0x01;
        bytes[16] = 0xfe;
        bytes[31] = 0x0a;
        assert_eq!(hash.to_bytes(), bytes);
        assert_eq!(ContentHash::from_bytes(bytes), hash);
    }

    #[test]
    fn tokens_are_shown_as_text_when_a_test_fails() {
        let hash = "a".repeat(64);
        assert_eq!(
            format!("{:?}", ContentHash::new(&hash).unwrap()),
            format!("ContentHash({hash})")
        );
        assert_eq!(
            format!("{:?}", PluginIdentifier::new("synth").unwrap()),
            "PluginIdentifier(synth)"
        );
    }
}
