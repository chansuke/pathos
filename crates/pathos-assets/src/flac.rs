//! Reading of FLAC files, which symphonia decodes.

use std::io::Read;
use std::num::NonZeroU32;

use symphonia::core::audio::{Audio, GenericAudioBufferRef};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSourceStream, ReadOnlySource};
use symphonia::default::codecs::FlacDecoder;
use symphonia::default::formats::FlacReader;

use crate::asset::check_size;
use crate::import::sample_from_integer;
use crate::{Asset, Channels, ImportError};

/// The most bits of a sample. The decoder has no room for the difference of
/// two channels of 32 bits, and an `f32` is exact up to 24.
const MOST_BITS: u32 = 24;

/// Reads a FLAC file.
///
/// The decoder leaves out frames that are damaged, and it wraps samples that
/// do not fit in the bits that the file states. This checks that the frames
/// follow each other up to the length that the file states, and that the
/// samples have the MD5 hash that it states. A file that does not state its
/// length is refused, since it could be cut off. One that does not state a
/// hash is refused before its samples are decoded, also when it is whole,
/// since nothing else shows that they are the ones that were encoded.
///
/// The hash is for damage and for faults of the encoder and the decoder. It
/// does not protect against someone who makes a file with a hash to match.
pub(crate) fn read(file: impl Read + Send + Sync) -> Result<Asset, ImportError> {
    let source = Box::new(ReadOnlySource::new(file));
    let stream = MediaSourceStream::new(source, Default::default());
    let mut reader = FlacReader::try_new(stream, FormatOptions::default())?;
    let [track] = reader.tracks() else {
        return Err(broken("it does not have one track"));
    };
    let Some(CodecParameters::Audio(parameters)) = &track.codec_params else {
        return Err(broken("its track is not audio"));
    };
    let length = track
        .num_frames
        .ok_or_else(|| unsupported("a FLAC file that does not state its length"))?;
    let rate = parameters
        .sample_rate
        .and_then(NonZeroU32::new)
        .ok_or_else(|| broken("it does not state its sample rate"))?;
    let count = parameters
        .channels
        .as_ref()
        .map_or(0, |channels| channels.count());
    let channels = u16::try_from(count)
        .ok()
        .and_then(Channels::new)
        .ok_or_else(|| unsupported(format!("{count} channels")))?;
    match parameters.bits_per_sample {
        Some(..=MOST_BITS) => {}
        Some(bits) => return Err(unsupported(format!("FLAC with {bits} bits"))),
        None => return Err(broken("it does not state the bits of a sample")),
    }
    check_size(rate, channels, length)?;
    if parameters.verification_check.is_none() {
        return Err(unsupported(
            "a FLAC file that has no hash of its samples; \
             it can be converted to a FLAC file that has one, or to WAV",
        ));
    }

    let options = AudioDecoderOptions::default().verify(true);
    let mut decoder = FlacDecoder::try_new(parameters, &options)?;
    let mut samples = Vec::new();
    let mut frames = 0;
    while let Some(packet) = reader.next_packet()? {
        // The packet is in memory, so an io error says that it is too short,
        // and not that the file cannot be read.
        let decoded = decoder.decode(&packet).map_err(|error| match error {
            Error::IoError(_) => broken("one of its frames is too short for its samples"),
            error => error.into(),
        })?;
        let GenericAudioBufferRef::S32(buffer) = decoded else {
            return Err(broken("its samples are not integers"));
        };
        if u64::try_from(packet.pts.get()) != Ok(frames) {
            return Err(broken("some of its samples are missing"));
        }
        frames += buffer.frames() as u64;
        if frames > length {
            return Err(broken("it holds more samples than it states"));
        }
        // The decoder shifts each sample left until it has 32 bits.
        samples.extend(buffer.iter_interleaved().map(sample_from_integer));
    }
    if frames < length {
        return Err(ImportError::CutOff);
    }
    // Without a result the samples were not compared with the hash.
    if decoder.finalize().verify_ok != Some(true) {
        return Err(broken("its samples do not have the hash that it states"));
    }
    Ok(Asset::new(rate, channels, samples)?)
}

fn broken(what: &str) -> ImportError {
    ImportError::Broken(what.to_string())
}

fn unsupported(what: impl Into<String>) -> ImportError {
    ImportError::Unsupported(what.into())
}

impl From<Error> for ImportError {
    fn from(error: Error) -> Self {
        match error {
            Error::IoError(error) => error.into(),
            Error::Unsupported(what) => unsupported(what),
            error => Self::Broken(error.to_string()),
        }
    }
}
