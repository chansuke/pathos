//! The import of FLAC files (ADR 40). flacenc encodes them, and symphonia,
//! which shares no code with it, decodes them.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::io::{self, Cursor, Read};

use flacenc::component::BitRepr;
use flacenc::error::Verify;
use pathos_assets::{Asset, ImportError, InvalidAsset, decode};
use proptest::prelude::*;

/// Where the smallest and the largest size of a frame start.
const BLOCKS: usize = 8;
/// Where the sample rate, the channels, the bits and the length of a file
/// start, in 64 bits.
const LAYOUT: usize = 18;
/// Where the hash of the samples starts.
const HASH: usize = 26;
/// Where the metadata of a file of flacenc ends.
const METADATA: usize = 42;

/// The error of a file without a hash of its samples.
const NO_HASH: &str = "not supported: a FLAC file that has no hash of its samples; \
                       it can be converted to a FLAC file that has one, or to WAV";

/// A FLAC file with frames of 256 samples for each channel.
fn flac(samples: &[i32], channels: usize, bits: usize, rate: usize) -> Vec<u8> {
    let config = flacenc::config::Encoder::default().into_verified().unwrap();
    let source = flacenc::source::MemSource::from_samples(samples, channels, bits, rate);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, 256).unwrap();
    let mut file = flacenc::bitsink::ByteSink::new();
    stream.write(&mut file).unwrap();
    let mut file = file.as_slice().to_vec();
    // flacenc counts the last frame, which is shorter, in the smallest size
    // of a frame. RFC 9639 (8.2) leaves it out, and equal sizes mean that the
    // frames are numbered.
    file[BLOCKS..BLOCKS + 4].copy_from_slice(&[1, 0, 1, 0]);
    file
}

fn wav(samples: &[i32], channels: usize, bits: usize, rate: usize) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels: channels as u16,
        sample_rate: rate as u32,
        bits_per_sample: bits as u16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut file = Cursor::new(Vec::new());
    let mut writer = hound::WavWriter::new(&mut file, spec).unwrap();
    for &sample in samples {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    file.into_inner()
}

/// 1000 frames that the predictors of FLAC fit well, with the lowest and the
/// highest value.
fn waves(channels: usize, bits: usize) -> Vec<i32> {
    let half = 1 << (bits - 1);
    let mut samples: Vec<i32> = (0..1000 * channels as i32)
        .map(|index| {
            let saw = index % 200 - 100;
            (half / 128) * saw + (index * index) % 5
        })
        .collect();
    samples[..2].copy_from_slice(&[-half, half - 1]);
    samples
}

fn read(file: &[u8]) -> Result<Asset, ImportError> {
    decode(file)
}

fn message(file: &[u8]) -> String {
    read(file).unwrap_err().to_string()
}

/// The fields of a file that tell its layout: 20 bits of sample rate, 3 of
/// the channels less 1, 5 of the bits less 1, and 36 of length.
fn layout(file: &mut [u8]) -> &mut [u8; 8] {
    (&mut file[LAYOUT..LAYOUT + 8]).try_into().unwrap()
}

fn with_length(mut file: Vec<u8>, length: u64) -> Vec<u8> {
    let layout = layout(&mut file);
    let others = u64::from_be_bytes(*layout) >> 36 << 36;
    *layout = (others | length).to_be_bytes();
    file
}

/// The same file without a hash of its samples, which zeros stand for.
fn without_hash(mut file: Vec<u8>) -> Vec<u8> {
    file[HASH..METADATA].fill(0);
    file
}

/// The same sound from WAV and FLAC, with one id, for each layout and size
/// that both have.
#[test]
fn wav_and_flac_are_one_asset() {
    for channels in [1, 2] {
        for bits in [8, 16, 24] {
            let samples = waves(channels, bits);
            let from_flac = read(&flac(&samples, channels, bits, 44_100)).unwrap();
            let from_wav = read(&wav(&samples, channels, bits, 44_100)).unwrap();
            assert_eq!(from_flac, from_wav, "{channels} channels of {bits} bits");
            assert_eq!(from_flac.id(), from_wav.id());
            assert_eq!(from_flac.frames(), 1000);
            assert_eq!(from_flac.samples()[0], -1.0);
        }
    }
}

proptest! {
    #[test]
    fn any_sound_is_one_asset_from_wav_and_flac(
        bits in prop::sample::select(vec![8usize, 16, 24]),
        channels in 1usize..=2,
        rate in 1usize..96_000,
        frames in prop::collection::vec(any::<[i32; 2]>(), 300..700),
    ) {
        let samples: Vec<i32> =
            frames.concat().iter().map(|sample| sample >> (32 - bits)).collect();
        prop_assert_eq!(
            read(&flac(&samples, channels, bits, rate)).unwrap(),
            read(&wav(&samples, channels, bits, rate)).unwrap()
        );
    }
}

/// A file is cut off at any byte, also between two of its frames.
#[test]
fn a_cut_off_file_is_an_error() {
    let file = flac(&waves(2, 16), 2, 16, 48_000);
    for cut in 4..file.len() {
        assert!(read(&file[..cut]).is_err(), "{cut} of {}", file.len());
    }
    for cut in [10, file.len() - 1] {
        let error = read(&file[..cut]).unwrap_err();
        assert!(matches!(error, ImportError::CutOff), "{cut}: {error}");
    }
}

/// A file without a hash is refused, also when it is whole, since nothing
/// else shows that its samples are the ones that were encoded.
#[test]
fn a_file_without_a_hash_is_refused() {
    for channels in [1, 2] {
        let file = flac(&waves(channels, 16), channels, 16, 48_000);
        assert!(read(&file).is_ok());
        let error = read(&without_hash(file)).unwrap_err();
        assert!(matches!(error, ImportError::Unsupported(_)));
        assert_eq!(error.to_string(), NO_HASH);
    }
}

/// A changed bit in any byte of the frames is an error. This does not cover
/// damage whose checksums are right. Without a hash the file is refused as it
/// is when it is whole, so its samples are not decoded, unless the header of
/// its first frame is damaged.
#[test]
fn a_damaged_file_is_an_error() {
    let file = flac(&waves(1, 16), 1, 16, 48_000);
    let without_hash = without_hash(file.clone());
    assert_eq!(message(&without_hash), NO_HASH);
    assert!(read(&file).is_ok());
    for mut file in [file, without_hash.clone()] {
        for at in METADATA..file.len() {
            file[at] ^= 0x10;
            assert!(read(&file).is_err(), "byte {at}");
            file[at] ^= 0x10;
        }
    }
    // The header of a frame and its checksum take 6 bytes.
    for at in METADATA + 6..without_hash.len() {
        let mut file = without_hash.clone();
        file[at] ^= 0x10;
        assert_eq!(message(&file), NO_HASH, "byte {at}");
    }
}

/// A file whose samples do not have the hash it states is an error.
#[test]
fn a_wrong_hash_is_an_error() {
    let mut file = flac(&waves(1, 16), 1, 16, 48_000);
    file[HASH] ^= 1;
    assert_eq!(
        message(&file),
        "the file is broken: its samples do not have the hash that it states"
    );
}

/// The file states how many frames it has. One that does not could be cut
/// off without a trace.
#[test]
fn a_wrong_length_is_an_error() {
    let file = flac(&waves(1, 16), 1, 16, 48_000);
    assert_eq!(
        message(&with_length(file.clone(), 0)),
        "not supported: a FLAC file that does not state its length"
    );
    assert_eq!(
        message(&with_length(file.clone(), 999)),
        "the file is broken: it holds more samples than it states"
    );
    assert!(matches!(
        read(&with_length(file.clone(), 1001)),
        Err(ImportError::CutOff)
    ));
    assert!(matches!(
        read(&with_length(file, (1 << 36) - 1)),
        Err(ImportError::Invalid(InvalidAsset::TooLong))
    ));
}

/// A frame that is missing in the middle, with the others whole. It is found
/// before the hash of the samples is compared.
#[test]
fn a_missing_frame_is_an_error() {
    let mut file = flac(&waves(1, 16), 1, 16, 48_000);
    // A frame starts with a code, its layout and its number.
    let starts: Vec<usize> = (METADATA..file.len() - 5)
        .filter(|&at| {
            file[at..at + 4] == file[METADATA..METADATA + 4] && usize::from(file[at + 4]) < 4
        })
        .collect();
    // The last frame has another layout, since it is shorter.
    let [_, second, third] = starts[..] else {
        panic!("{starts:?}");
    };
    file.drain(second..third);
    assert_eq!(
        message(&file),
        "the file is broken: some of its samples are missing"
    );
}

/// Files of 32 bits and of three channels, as their first frame states too.
#[test]
fn unsupported_layouts_say_why() {
    let file = flac(&waves(1, 16), 1, 16, 48_000);
    let with = |layout_bits: u64, frame_bits: u8| {
        let mut file = file.clone();
        let layout = layout(&mut file);
        *layout = (u64::from_be_bytes(*layout) | layout_bits).to_be_bytes();
        file[METADATA + 3] |= frame_bits;
        file[METADATA + 5] = checksum(&file[METADATA..METADATA + 5], 0x107, 8) as u8;
        file
    };
    assert_eq!(with(0, 0), file);
    assert_eq!(
        message(&with(31 << 36, 0b1110)),
        "not supported: FLAC with 32 bits"
    );
    assert_eq!(message(&with(2 << 41, 2 << 4)), "not supported: 3 channels");
}

/// Metadata that states more than the file has is an error.
#[test]
fn metadata_that_does_not_fit_is_an_error() {
    let file = flac(&waves(1, 16), 1, 16, 48_000);
    // A comment, a cue sheet and a picture, each of 16 MB.
    for kind in [4, 5, 6] {
        let mut file = file.clone();
        file[4] = 0;
        file.splice(METADATA.., [[0x80 | kind].as_slice(), &[0xff; 40]].concat());
        assert!(read(&file).is_err(), "metadata of kind {kind}");
    }
}

/// Bits, from the highest of each byte.
#[derive(Default)]
struct Bits(Vec<bool>);

impl Bits {
    fn push(&mut self, value: u32, count: u32) {
        self.0
            .extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
    }

    fn bytes(&self) -> Vec<u8> {
        self.0
            .chunks(8)
            .map(|bits| {
                bits.iter()
                    .enumerate()
                    .map(|(at, &bit)| u8::from(bit) << (7 - at))
                    .sum()
            })
            .collect()
    }
}

/// The remainder of `bytes` by a polynomial with 8 or 16 bits.
fn checksum(bytes: &[u8], polynomial: u32, bits: u32) -> u32 {
    bytes.iter().fold(0, |sum, &byte| {
        (0..8).fold(sum ^ u32::from(byte) << (bits - 8), |sum, _| {
            let shifted = sum << 1;
            let divided = if shifted >> bits & 1 == 1 {
                shifted ^ polynomial
            } else {
                shifted
            };
            divided & ((1 << bits) - 1)
        })
    })
}

/// Two channels of a frame, which are each the same `sample` 16 times, stored
/// in `bits` bits.
fn stored(sample: u32, bits: u32) -> Vec<u8> {
    let mut channels = Bits::default();
    for _ in 0..2 {
        // Nothing is predicted, and nothing is compressed.
        channels.push(0b0001_0000, 8);
        channels.push(0b00_0000_1111, 10);
        channels.push(bits, 5);
        for _ in 0..16 {
            channels.push(sample, bits);
        }
    }
    channels.bytes()
}

/// A stereo file of 16 bits with one frame of 16 samples, whose `channels`
/// are a middle and a difference. The checksums are right, and the hash is
/// the one of other samples.
fn one_frame(channels: &[u8]) -> Vec<u8> {
    let mut header = Bits::default();
    header.push(0xfff8_60a0, 32);
    header.push(0, 8);
    header.push(15, 8);
    let mut frame = header.bytes();
    frame.push(checksum(&frame, 0x107, 8) as u8);
    frame.extend(channels);
    let sum = checksum(&frame, 0x1_8005, 16) as u16;
    frame.extend(sum.to_be_bytes());

    let mut file = with_length(flac(&waves(2, 16), 2, 16, 48_000), 16);
    // The frames have 16 samples each.
    file[BLOCKS..BLOCKS + 4].copy_from_slice(&[0, 16, 0, 16]);
    // How long they are in bytes is not known.
    file[12..18].fill(0);
    file.splice(METADATA.., frame);
    file
}

/// Samples that do not fit in the 16 bits of their file wrap in the decoder:
/// the first ones only do not fit in 16 bits, and the others not in 32 either.
/// With a hash of other samples the file is broken, and without one it is
/// refused. This does not cover a file whose hash was made for the samples
/// that wrapped.
#[test]
fn samples_out_of_range_are_refused() {
    for (sample, bits) in [(40_000, 17), (0x3fff_ffff, 31)] {
        let file = one_frame(&stored(sample, bits));
        assert_eq!(
            message(&file),
            "the file is broken: its samples do not have the hash that it states",
            "{bits} bits"
        );
        assert_eq!(message(&without_hash(file)), NO_HASH, "{bits} bits");
    }
}

/// A frame that is too short for its samples, with checksums that are right,
/// is broken content. The decoder reports it as an io error, but nothing
/// failed to be read.
#[test]
fn a_frame_too_short_for_its_samples_is_broken() {
    let channels = stored(5, 16);
    assert_eq!(
        message(&one_frame(&channels[..channels.len() - 10])),
        "the file is broken: one of its frames is too short for its samples"
    );
}

/// A file of which no frame is whole is cut off. The decoder finds no frame
/// in it and does not report an error.
#[test]
fn a_file_without_a_whole_frame_is_cut_off() {
    let mut file = one_frame(&stored(5, 16));
    *file.last_mut().unwrap() ^= 1;
    let error = read(&file).unwrap_err();
    assert!(matches!(error, ImportError::CutOff), "{error}");
}

/// A reader that always fails with the same error.
struct Failing(io::ErrorKind);

impl Read for Failing {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        // The text of the decoder for a frame that is too short.
        Err(io::Error::new(self.0, "unexpected end of bitstream"))
    }
}

/// An error of the reader stays one, at any byte of the file, also one that
/// looks like the error of the decoder for a frame that is too short. This
/// does not cover a reader that fails once and then goes on.
#[test]
fn a_failed_read_is_not_broken_content() {
    let file = flac(&waves(1, 16), 1, 16, 48_000);
    for kind in [io::ErrorKind::Other, io::ErrorKind::PermissionDenied] {
        for at in 0..=file.len() {
            let error = decode(file[..at].chain(Failing(kind))).unwrap_err();
            assert!(
                matches!(&error, ImportError::Read(error) if error.kind() == kind),
                "byte {at}: {error}"
            );
        }
    }
}
