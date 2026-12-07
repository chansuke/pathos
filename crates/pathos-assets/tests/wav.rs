//! The import of WAV files (ADR 40).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::fs;
use std::io::{self, Cursor, Read};
use std::path::Path;

use pathos_assets::{Asset, Channels, ImportError, InvalidAsset, decode, import};
use proptest::prelude::*;

const PCM: u16 = 1;
const FLOAT: u16 = 3;

/// A chunk, with the byte that pads an odd length.
fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut chunk = id.to_vec();
    chunk.extend((body.len() as u32).to_le_bytes());
    chunk.extend(body);
    chunk.resize(chunk.len().next_multiple_of(2), 0);
    chunk
}

/// The fields of a `fmt ` chunk.
fn format(code: u16, channels: u16, rate: u32, frame: u16, bits: u16) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(code.to_le_bytes());
    body.extend(channels.to_le_bytes());
    body.extend(rate.to_le_bytes());
    body.extend(rate.wrapping_mul(u32::from(frame)).to_le_bytes());
    body.extend(frame.to_le_bytes());
    body.extend(bits.to_le_bytes());
    body
}

/// A `fmt ` chunk whose format code is in its extension.
fn extensible(code: u16, channels: u16, frame: u16, bits: u16, valid: u16) -> Vec<u8> {
    let mut body = format(0xfffe, channels, 48_000, frame, bits);
    body.extend(22u16.to_le_bytes());
    body.extend(valid.to_le_bytes());
    body.extend(3u32.to_le_bytes());
    body.extend(code.to_le_bytes());
    body.extend(*b"\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71");
    body
}

fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
    let body = chunks.concat();
    let mut file = b"RIFF".to_vec();
    file.extend((body.len() as u32 + 4).to_le_bytes());
    file.extend(b"WAVE");
    file.extend(body);
    file
}

fn wav(format: &[u8], samples: &[u8]) -> Vec<u8> {
    riff(&[chunk(b"fmt ", format), chunk(b"data", samples)])
}

fn read(file: &[u8]) -> Result<Asset, ImportError> {
    decode(file)
}

fn message(file: &[u8]) -> String {
    read(file).unwrap_err().to_string()
}

/// The file that hound writes for `samples`.
fn hound<S: hound::Sample + Copy>(spec: hound::WavSpec, samples: &[S]) -> Vec<u8> {
    let mut file = Cursor::new(Vec::new());
    let mut writer = hound::WavWriter::new(&mut file, spec).unwrap();
    for &sample in samples {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    file.into_inner()
}

proptest! {
    /// Integers of every size, as another library writes them, divided by
    /// half their range. A size of up to 24 bits is exact.
    #[test]
    fn integers_are_divided_by_half_their_range(
        size in prop::sample::select(vec![8u16, 16, 24, 32]),
        channels in 1u16..=2,
        rate in 1u32..400_000,
        frames in prop::collection::vec(any::<[i32; 2]>(), 1..200),
    ) {
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: size,
            sample_format: hound::SampleFormat::Int,
        };
        let samples: Vec<i32> = frames.concat().iter().map(|sample| sample >> (32 - size)).collect();
        let asset = read(&hound(spec, &samples)).unwrap();
        prop_assert_eq!(asset.rate().get(), rate);
        prop_assert_eq!(asset.channels().count(), channels);
        let half = f64::from(1u32 << (size - 1));
        let expected: Vec<f32> =
            samples.iter().map(|&sample| (f64::from(sample) / half) as f32).collect();
        prop_assert_eq!(asset.samples(), expected);
        if size <= 24 {
            for (&sample, &integer) in asset.samples().iter().zip(&samples) {
                prop_assert_eq!(f64::from(sample) * half, f64::from(integer));
            }
        }
    }

    /// Floats keep their bits.
    #[test]
    fn floats_are_kept(
        stereo in any::<bool>(),
        frames in prop::collection::vec([prop::num::f32::NORMAL, prop::num::f32::NORMAL], 1..200),
    ) {
        let spec = hound::WavSpec {
            channels: 1 + u16::from(stereo),
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let samples = frames.concat();
        let asset = read(&hound(spec, &samples)).unwrap();
        prop_assert_eq!(asset.samples(), samples);
    }

    /// Bytes that are not a WAV file give an error and never a panic, also
    /// after the start of one.
    #[test]
    fn other_bytes_are_an_error(
        bytes in prop::collection::vec(any::<u8>(), 0..100),
        start in 0usize..4,
    ) {
        let mut file = match start {
            0 => Vec::new(),
            1 => riff(&[]),
            2 => [riff(&[]), b"fmt ".to_vec()].concat(),
            _ => riff(&[chunk(b"fmt ", &format(PCM, 1, 48_000, 2, 16))]),
        };
        file.extend(&bytes);
        prop_assert!(read(&file).is_err());
    }
}

/// The lowest, middle and highest integer of each size. The same sound in
/// another size is one asset.
#[test]
fn integers_have_exact_values() {
    let eighth = wav(&format(PCM, 1, 48_000, 1, 8), &[0x00, 0x80, 0xc0, 0xff]);
    let asset = read(&eighth).unwrap();
    assert_eq!(asset.samples(), [-1.0, 0.0, 0.5, 127.0 / 128.0]);
    assert_eq!(asset.samples()[1].to_bits(), 0);
    for (bits, samples) in [
        (16, vec![0, 0x80, 0, 0, 0, 0x40, 0, 0x7f]),
        (24, vec![0, 0, 0x80, 0, 0, 0, 0, 0, 0x40, 0, 0, 0x7f]),
        (
            32,
            vec![0, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0, 0x7f],
        ),
    ] {
        let file = wav(&format(PCM, 1, 48_000, bits / 8, bits), &samples);
        assert_eq!(read(&file).unwrap().id(), asset.id(), "{bits} bits");
    }
    let file = wav(
        &format(PCM, 1, 48_000, 4, 32),
        &[0xff, 0xff, 0xff, 0x7f, 1, 0, 0, 0],
    );
    let asset = read(&file).unwrap();
    assert_eq!(asset.samples(), [1.0, 1.0 / 2_147_483_648.0]);
}

/// An extensible format names its code in its extension. Unused bits are the
/// lowest ones, so 20 bits in 24 are read as 24.
#[test]
fn an_extensible_format_is_read() {
    let file = wav(
        &extensible(PCM, 2, 6, 24, 20),
        &[0x10, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0x40],
    );
    let asset = read(&file).unwrap();
    assert_eq!(asset.channels(), Channels::Stereo);
    assert_eq!(asset.samples(), [1.0 / 524_288.0, -0.5, 0.0, 0.5]);
    let file = wav(&extensible(FLOAT, 1, 4, 32, 32), &0.3f32.to_le_bytes());
    assert_eq!(read(&file).unwrap().samples(), [0.3]);

    let mut other = extensible(PCM, 1, 2, 16, 16);
    other[39] = 0;
    for format in [other, format(0xfffe, 1, 48_000, 2, 16)] {
        assert_eq!(
            message(&wav(&format, &[0, 0])),
            "not supported: WAV format 0xfffe with 16 bits"
        );
    }
}

/// Chunks of any length may stand anywhere, and an odd one is padded. What
/// is missing after the samples is not needed, and neither are the total
/// length and the bytes per second.
#[test]
fn other_chunks_are_skipped() {
    let mut format = format(PCM, 1, 48_000, 1, 8);
    format.extend([9; 101]);
    let mut file = riff(&[
        chunk(b"LIST", b"odd"),
        chunk(b"fmt ", &format),
        chunk(b"JUNK", &[1; 100_000]),
        chunk(b"data", &[0x80, 0xc0, 0x40]),
        chunk(b"id3 ", b"even"),
    ]);
    let expected = [0.0, 0.5, -0.5];
    assert_eq!(read(&file).unwrap().samples(), expected);
    let end = file.len();
    for cut in end - 13..end {
        assert_eq!(read(&file[..cut]).unwrap().samples(), expected);
    }
    file[4..8].fill(0xff);
    let at = file.windows(4).position(|id| id == b"fmt ").unwrap();
    file[at + 16..at + 20].fill(0xff);
    assert_eq!(read(&file).unwrap().samples(), expected);
}

/// A file is cut off at every byte before the end of its samples. The file
/// is longer than what is decoded at once.
#[test]
fn a_cut_off_file_is_an_error() {
    let file = riff(&[
        chunk(b"LIST", b"odd"),
        chunk(b"fmt ", &format(PCM, 2, 48_000, 4, 16)),
        chunk(b"data", &[7; 120_000]),
    ]);
    assert_eq!(read(&file).unwrap().frames(), 30_000);
    for cut in (4..100)
        .chain((100..file.len()).step_by(997))
        .chain([file.len() - 1])
    {
        let error = read(&file[..cut]).unwrap_err();
        assert!(matches!(error, ImportError::CutOff), "{cut}: {error}");
        assert_eq!(error.to_string(), "the file is cut off");
    }
}

/// A reader that fails the test when more of it is read than there is.
struct Endless<'a> {
    start: &'a [u8],
    left: usize,
}

impl Read for Endless<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.start.is_empty() {
            return self.start.read(buffer);
        }
        assert!(
            buffer.len() <= 1 << 20,
            "{} bytes are read at once",
            buffer.len()
        );
        let count = buffer.len().min(self.left);
        buffer[..count].fill(0);
        self.left -= count;
        Ok(count)
    }
}

/// Lengths that the file does not have are an error, and no memory is taken
/// for them: a stated length of 4 GB is read in small parts until the file
/// ends.
#[test]
fn a_stated_length_is_not_trusted() {
    let head = riff(&[chunk(b"fmt ", &format(FLOAT, 1, 48_000, 4, 32))]);
    for (id, length) in [(b"data", 0xffff_ff00u32), (b"JUNK", u32::MAX)] {
        let start = [&head[..], id, &length.to_le_bytes()].concat();
        let file = Endless {
            start: &start,
            left: 100_000,
        };
        assert!(matches!(decode(file), Err(ImportError::CutOff)));
    }
    let mut file = riff(&[]);
    file.extend(b"fmt \xff\xff\xff\xff");
    assert!(matches!(read(&file), Err(ImportError::CutOff)));
}

/// Integers of 8 bits take four times their size as samples, so a file with
/// more than fits in a stored one is refused before its samples are read.
#[test]
fn too_much_audio_is_refused_before_it_is_read() {
    let mut file = riff(&[chunk(b"fmt ", &format(PCM, 1, 48_000, 1, 8))]);
    file.extend(b"data\x00\x00\x00\x40");
    assert!(matches!(
        read(&file),
        Err(ImportError::Invalid(InvalidAsset::TooLong))
    ));
}

#[test]
fn unsupported_files_say_why() {
    for file in [&b""[..], b"RIF", b"RF64\xff\xff\xff\xffWAVE", b"ID3\x03"] {
        assert!(matches!(read(file), Err(ImportError::Unsupported(_))));
    }
    let mut avi = riff(&[]);
    avi[8..12].copy_from_slice(b"AVI ");
    assert_eq!(
        message(&avi),
        "not supported: a RIFF file without WAV audio"
    );
    for (format, expected) in [
        (format(2, 1, 48_000, 1, 4), "WAV format 0x0002 with 4 bits"),
        (
            format(PCM, 1, 48_000, 2, 12),
            "WAV format 0x0001 with 12 bits",
        ),
        (
            format(FLOAT, 1, 48_000, 8, 64),
            "WAV format 0x0003 with 64 bits",
        ),
        (format(PCM, 0, 48_000, 0, 16), "0 channels"),
        (format(PCM, 3, 48_000, 6, 16), "3 channels"),
        (format(PCM, u16::MAX, 48_000, 4, 32), "65535 channels"),
        (
            format(PCM, 2, 48_000, 8, 24),
            "8 bytes for 2 samples of 24 bits",
        ),
        (
            format(PCM, 2, 48_000, 3, 8),
            "3 bytes for 2 samples of 8 bits",
        ),
        (
            format(PCM, 1, 48_000, 0, 8),
            "0 bytes for 1 samples of 8 bits",
        ),
    ] {
        assert_eq!(
            message(&wav(&format, &[0; 48])),
            format!("not supported: {expected}")
        );
    }
}

#[test]
fn broken_files_say_why() {
    let pcm = chunk(b"fmt ", &format(PCM, 2, 48_000, 4, 16));
    let data = chunk(b"data", &[0; 8]);
    for (file, expected) in [
        (
            riff(&[data.clone(), pcm.clone()]),
            "its samples come before their format",
        ),
        (
            riff(&[pcm.clone(), pcm.clone(), data.clone()]),
            "it has two formats",
        ),
        (
            riff(&[pcm.clone(), data.clone(), data.clone()]),
            "it has two runs of samples",
        ),
        (
            riff(&[chunk(b"fmt ", &[1; 14]), data.clone()]),
            "its format is too short",
        ),
        (
            riff(&[pcm.clone(), chunk(b"data", &[0; 6])]),
            "its last frame is not whole",
        ),
        (
            wav(&format(PCM, 1, 0, 2, 16), &[0; 2]),
            "its sample rate is 0",
        ),
    ] {
        assert_eq!(message(&file), format!("the file is broken: {expected}"));
    }
}

/// Audio that cannot be an asset gives the error of the asset.
#[test]
fn audio_that_cannot_be_an_asset_is_refused() {
    let mono = format(FLOAT, 1, 48_000, 4, 32);
    for (file, expected) in [
        (wav(&mono, &[]), InvalidAsset::Empty),
        (
            wav(&mono, &f32::NAN.to_le_bytes()),
            InvalidAsset::NotFinite { frame: 0 },
        ),
        (
            wav(&format(PCM, 1, u32::MAX, 1, 8), &[0]),
            InvalidAsset::RateTooHigh,
        ),
    ] {
        let error = read(&file).unwrap_err();
        assert!(
            matches!(error, ImportError::Invalid(error) if error == expected),
            "{error}"
        );
        assert_eq!(error.to_string(), expected.to_string());
    }
}

/// A file is imported from its path. The name does not matter, and a path
/// that cannot be read is an error.
#[test]
fn a_path_is_imported() {
    let folder = std::env::temp_dir().join(format!("pathos-import-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir(&folder).unwrap();
    let path = folder.join("sound.mp3");
    let file = wav(&format(PCM, 1, 48_000, 2, 16), &[0, 0x40]);
    fs::write(&path, file).unwrap();
    let asset = import(&path);
    let missing = import(Path::new("missing.wav"));
    let directory = import(&folder);
    fs::remove_dir_all(&folder).unwrap();
    assert_eq!(asset.unwrap().samples(), [0.5]);
    assert!(
        matches!(missing, Err(ImportError::Read(error)) if error.kind() == io::ErrorKind::NotFound)
    );
    let error = directory.unwrap_err();
    assert!(matches!(
        &error,
        ImportError::Read(cause) if cause.to_string() == error.to_string()
    ));
}
