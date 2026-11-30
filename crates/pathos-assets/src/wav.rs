//! Reading of WAV files, and writing of stored assets.
//!
//! Reading is not left to a library, since an asset must not lose a sample
//! without an error, and the libraries do not promise that. hound 3.5.1 stops
//! at a chunk of an odd length before the samples and ignores a wrong frame
//! size. The reader of symphonia 0.6.1 drops a partial frame at the end and
//! overflows on a high channel count.

use std::io::{self, Read, Write};
use std::num::NonZeroU32;

use crate::asset::{HEADER_BYTES, check_size};
use crate::id::sample_bytes;
use crate::import::sample_from_integer;
use crate::{Asset, Channels, ImportError};

const INTEGER: u16 = 1;
const FLOAT: u16 = 3;
/// The format code is in the extension of the `fmt ` chunk.
const EXTENSIBLE: u16 = 0xfffe;

/// The bytes of a `fmt ` chunk with that extension.
const EXTENSIBLE_BYTES: usize = 40;

/// What follows the format code in the extension.
const SUBFORMAT: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// The bytes that are decoded at once: whole frames of every supported size.
const BLOCK: usize = 24 * 2048;

/// The layout of the samples, from the `fmt ` chunk.
struct Format {
    rate: NonZeroU32,
    channels: Channels,
    encoding: Encoding,
}

#[derive(Clone, Copy)]
enum Encoding {
    /// Integers of 8 bits, with 128 for silence.
    Unsigned8,
    Signed16,
    Signed24,
    Signed32,
    Float32,
}

impl Encoding {
    /// The bytes of a sample.
    fn bytes(self) -> u16 {
        match self {
            Self::Unsigned8 => 1,
            Self::Signed16 => 2,
            Self::Signed24 => 3,
            Self::Signed32 | Self::Float32 => 4,
        }
    }
}

/// Reads a WAV file. A chunk after the samples may be cut off, since nothing
/// in it is needed.
///
/// The total length in the header and the bytes per second are ignored, since
/// programs write wrong ones, and nothing here needs them. So is the number
/// of valid bits of an extensible format: the unused bits are the lowest
/// ones, and they count as part of the sample.
pub(crate) fn read(mut file: impl Read) -> Result<Asset, ImportError> {
    let mut start = [0; 12];
    file.read_exact(&mut start)?;
    if !(start.starts_with(b"RIFF") && start.ends_with(b"WAVE")) {
        return Err(ImportError::Unsupported(
            "a RIFF file without WAV audio".into(),
        ));
    }
    let mut format = None;
    let mut asset = None;
    loop {
        let mut header = Vec::new();
        file.by_ref().take(8).read_to_end(&mut header)?;
        let Ok([a, b, c, d, length @ ..]) = <[u8; 8]>::try_from(header) else {
            break;
        };
        let length = u32::from_le_bytes(length);
        let read = match &[a, b, c, d] {
            b"fmt " if format.is_some() => return Err(broken("it has two formats")),
            b"fmt " => {
                let read = length.min(EXTENSIBLE_BYTES as u32);
                let mut body = vec![0; read as usize];
                file.read_exact(&mut body)?;
                format = Some(read_format(&body)?);
                read
            }
            b"data" if asset.is_some() => return Err(broken("it has two runs of samples")),
            b"data" => {
                let format = format
                    .as_ref()
                    .ok_or_else(|| broken("its samples come before their format"))?;
                asset = Some(read_samples(&mut file, format, length)?);
                length
            }
            _ => 0,
        };
        // A chunk of an odd length is followed by one more byte.
        let rest = u64::from(length - read) + u64::from(length % 2);
        if io::copy(&mut file.by_ref().take(rest), &mut io::sink())? < rest {
            break;
        }
    }
    asset.ok_or(ImportError::CutOff)
}

fn read_format(body: &[u8]) -> Result<Format, ImportError> {
    let Some((fields, extension)) = body.split_first_chunk::<16>() else {
        return Err(broken("its format is too short"));
    };
    let [c0, c1, n0, n1, r0, r1, r2, r3, _, _, _, _, a0, a1, b0, b1] = *fields;
    let mut code = u16::from_le_bytes([c0, c1]);
    if code == EXTENSIBLE
        && let Some([low, high, rest @ ..]) = extension.get(8..)
        && rest == SUBFORMAT
    {
        code = u16::from_le_bytes([*low, *high]);
    }
    let bits = u16::from_le_bytes([b0, b1]);
    let encoding = match (code, bits) {
        (INTEGER, 8) => Encoding::Unsigned8,
        (INTEGER, 16) => Encoding::Signed16,
        (INTEGER, 24) => Encoding::Signed24,
        (INTEGER, 32) => Encoding::Signed32,
        (FLOAT, 32) => Encoding::Float32,
        _ => {
            return Err(ImportError::Unsupported(format!(
                "WAV format {code:#06x} with {bits} bits"
            )));
        }
    };
    let count = u16::from_le_bytes([n0, n1]);
    let channels = Channels::new(count)
        .ok_or_else(|| ImportError::Unsupported(format!("{count} channels")))?;
    let frame = u16::from_le_bytes([a0, a1]);
    if frame != channels.count() * encoding.bytes() {
        return Err(ImportError::Unsupported(format!(
            "{frame} bytes for {count} samples of {bits} bits"
        )));
    }
    let rate = NonZeroU32::new(u32::from_le_bytes([r0, r1, r2, r3]))
        .ok_or_else(|| broken("its sample rate is 0"))?;
    Ok(Format {
        rate,
        channels,
        encoding,
    })
}

/// Reads `length` bytes of samples.
fn read_samples(file: &mut impl Read, format: &Format, length: u32) -> Result<Asset, ImportError> {
    let &Format {
        rate,
        channels,
        encoding,
    } = format;
    let frame = u32::from(channels.count() * encoding.bytes());
    if !length.is_multiple_of(frame) {
        return Err(broken("its last frame is not whole"));
    }
    check_size(rate, channels, u64::from(length / frame))?;
    let mut samples = Vec::new();
    let mut block = vec![0; BLOCK];
    let length = length as usize;
    for start in (0..length).step_by(BLOCK) {
        let bytes = &mut block[..BLOCK.min(length - start)];
        file.read_exact(bytes)?;
        decode(bytes, encoding, &mut samples);
    }
    Ok(Asset::new(rate, channels, samples)?)
}

/// Adds the samples in `bytes` to `samples`. Each integer goes into the high
/// bytes of 32 bits.
fn decode(bytes: &[u8], encoding: Encoding, samples: &mut Vec<f32>) {
    let integer = |bytes| sample_from_integer(i32::from_le_bytes(bytes));
    match encoding {
        Encoding::Unsigned8 => {
            samples.extend(bytes.iter().map(|byte| integer([0, 0, 0, byte ^ 0x80])));
        }
        Encoding::Signed16 => {
            samples.extend(
                bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|&[a, b]| integer([0, 0, a, b])),
            );
        }
        Encoding::Signed24 => {
            samples.extend(
                bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|&[a, b, c]| integer([0, a, b, c])),
            );
        }
        Encoding::Signed32 => {
            samples.extend(bytes.as_chunks().0.iter().copied().map(integer));
        }
        Encoding::Float32 => {
            samples.extend(bytes.as_chunks().0.iter().copied().map(f32::from_le_bytes));
        }
    }
}

/// Writes `asset` as a WAV file of 32-bit floats, which hold its samples bit
/// for bit. Nothing overflows, since an asset is small enough for a WAV file.
pub(crate) fn write(out: &mut impl Write, asset: &Asset) -> io::Result<()> {
    let channels = asset.channels().count();
    let frame = channels * Encoding::Float32.bytes();
    let frames = asset.frames() as u32;
    let length = frames * u32::from(frame);
    let rate = asset.rate().get();

    let mut header = Vec::new();
    header.extend(b"RIFF");
    header.extend((HEADER_BYTES + length).to_le_bytes());
    header.extend(b"WAVEfmt ");
    header.extend(18u32.to_le_bytes());
    header.extend(FLOAT.to_le_bytes());
    header.extend(channels.to_le_bytes());
    header.extend(rate.to_le_bytes());
    header.extend((rate * u32::from(frame)).to_le_bytes());
    header.extend(frame.to_le_bytes());
    header.extend(32u16.to_le_bytes());
    // A format other than integers has an extension, here empty, and a `fact`
    // chunk with the number of frames.
    header.extend(0u16.to_le_bytes());
    header.extend(b"fact");
    header.extend(4u32.to_le_bytes());
    header.extend(frames.to_le_bytes());
    header.extend(b"data");
    header.extend(length.to_le_bytes());
    out.write_all(&header)?;
    sample_bytes(asset.samples()).try_for_each(|bytes| out.write_all(&bytes))
}

fn broken(what: &str) -> ImportError {
    ImportError::Broken(what.to_string())
}
