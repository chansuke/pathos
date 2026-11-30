//! Decoding of a file into an asset.

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use crate::{Asset, InvalidAsset, flac, wav};

/// Reads the audio of a WAV or FLAC file, with one or two channels.
///
/// The first bytes of the file tell its format, not its name. WAV files hold
/// integers of 8, 16, 24 or 32 bits or floats of 32 bits, and FLAC files
/// integers of up to 24 bits. The file is read to its end, and memory is only
/// taken for samples that are in it, not for a length that it states.
///
/// A FLAC file must state its length and an MD5 hash of its samples, and the
/// samples must match both. A valid file can leave them out, and it is
/// refused too. A hash that matches does not show who made the file.
///
/// Integers become floats in the same way for both formats: an integer of
/// `n` bits is divided by 2^(n-1), so the result is from -1 up to, but not
/// including, 1. Up to 24 bits this is exact. An integer of 32 bits is
/// rounded to the nearest `f32`, or to the even one of two that are as near,
/// so the highest values become 1. Floats keep their value.
pub fn import(path: &Path) -> Result<Asset, ImportError> {
    decode(File::open(path)?)
}

/// Reads the audio of the bytes of a file, as [`import`] does.
pub fn decode(file: impl Read + Send + Sync) -> Result<Asset, ImportError> {
    let mut file = BufReader::new(file);
    let mut start = Vec::new();
    file.by_ref().take(4).read_to_end(&mut start)?;
    let format = start.clone();
    let file = start.as_slice().chain(file);
    match format.as_slice() {
        b"RIFF" => wav::read(file),
        b"fLaC" => flac::read(file),
        _ => Err(ImportError::Unsupported(
            "only WAV and FLAC files can be imported".to_string(),
        )),
    }
}

/// Converts an integer sample that was shifted left until it has 32 bits,
/// which divides it by the same power of two whatever its size was.
pub(crate) fn sample_from_integer(shifted: i32) -> f32 {
    shifted as f32 / 2_147_483_648.0
}

/// Why a file is not an asset.
#[derive(Debug)]
pub enum ImportError {
    /// The file cannot be read.
    Read(io::Error),
    /// The format or the layout of the audio is not supported.
    Unsupported(String),
    /// The file breaks the rules of its format.
    Broken(String),
    /// The file ends before the audio that it states does.
    CutOff,
    /// The audio cannot be an asset.
    Invalid(InvalidAsset),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::Broken(what) => write!(f, "the file is broken: {what}"),
            Self::CutOff => f.write_str("the file is cut off"),
            Self::Invalid(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ImportError {}

impl From<io::Error> for ImportError {
    /// A reader that ends too early means that the file is cut off.
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Self::CutOff
        } else {
            Self::Read(error)
        }
    }
}

impl From<InvalidAsset> for ImportError {
    fn from(error: InvalidAsset) -> Self {
        Self::Invalid(error)
    }
}
