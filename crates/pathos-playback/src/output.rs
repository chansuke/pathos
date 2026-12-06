//! The audio device: a cpal output stream whose callback runs the [`Engine`].

use std::fmt;
use std::num::NonZeroU32;
#[cfg(not(loom))]
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(loom)]
use loom::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use pathos_plugin_ipc::ring::MAX_FRAMES;

use crate::engine::{Engine, Snapshot, Transport};
use crate::handoff::{Publisher, handoff};
use crate::live::Format;

/// The samples converted at once from the engine's `f32` to the device's
/// format, allocated before the stream starts.
const BUFFER: usize = 8192;

/// The fewest frames of a block of a live plugin: 10.7 ms at 48 kHz for the
/// host to give its result (ADR 41).
pub const SHORTEST_BLOCK: usize = 512;

/// The frames of a block of a live plugin while the length of the device's
/// callbacks is not known.
pub const UNKNOWN_CALLBACK_BLOCK: usize = 1024;

/// Why a live plugin cannot play on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLong {
    /// The frames of the device's longest callback.
    pub callback: usize,
}

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the audio device asks for {} frames at once, and a live plugin can take at most {MAX_FRAMES}",
            self.callback
        )
    }
}

impl std::error::Error for TooLong {}

/// The frames of each block of a live plugin, for a device whose longest
/// callback has `callback` frames, or `0` if it is not known: the shortest
/// whole number of callbacks that is at least [`SHORTEST_BLOCK`], so that
/// the host has time for each block, or [`UNKNOWN_CALLBACK_BLOCK`].
pub fn live_block(callback: usize) -> Result<usize, TooLong> {
    match callback {
        0 => Ok(UNKNOWN_CALLBACK_BLOCK),
        1..=MAX_FRAMES => Ok(callback * SHORTEST_BLOCK.div_ceil(callback)),
        _ => Err(TooLong { callback }),
    }
}

/// Keeps in `longest` the frames of the longest callback, of which this one
/// has `samples` samples of `channels` channels.
pub fn note_callback(longest: &AtomicUsize, samples: usize, channels: usize) {
    if let Some(frames) = samples.checked_div(channels) {
        longest.fetch_max(frames, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct OutputError(String);

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutputError {}

fn error(context: &str) -> impl FnOnce(cpal::Error) -> OutputError {
    move |error| OutputError(format!("{context}: {error}"))
}

/// Playback on the default output device. Dropping it stops the stream.
pub struct Output {
    // Dropped first, so that the audio thread is gone before the publisher.
    _stream: cpal::Stream,
    publisher: Publisher<Snapshot>,
    transport: Arc<Transport>,
    sample_rate: NonZeroU32,
    /// The frames of each callback, as the device said before the first one.
    /// It is a hint, and `0` if the device did not say.
    callback: usize,
    /// The frames of the longest callback so far.
    longest: std::sync::Arc<AtomicUsize>,
}

impl Output {
    pub fn open() -> Result<Self, OutputError> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| OutputError("no output device".into()))?;
        let supported = device
            .default_output_config()
            .map_err(error("cannot read the output configuration"))?;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let sample_rate = NonZeroU32::new(config.sample_rate)
            .ok_or_else(|| OutputError("the device has no sample rate".into()))?;
        let (publisher, player) = handoff();
        let transport = Arc::new(Transport::default());
        let engine = Engine::new(player, transport.clone());
        let longest = std::sync::Arc::new(AtomicUsize::new(0));
        let measured = longest.clone();
        let stream = match sample_format {
            SampleFormat::F32 => build::<f32>(&device, &config, engine, measured),
            SampleFormat::I16 => build::<i16>(&device, &config, engine, measured),
            SampleFormat::I32 => build::<i32>(&device, &config, engine, measured),
            SampleFormat::U16 => build::<u16>(&device, &config, engine, measured),
            format => return Err(OutputError(format!("unsupported sample format {format}"))),
        }?;
        // Before the first callback, so that it is the device's own hint.
        let callback = stream.buffer_size().map_or(0, |frames| frames as usize);
        stream.play().map_err(error("cannot start the stream"))?;
        Ok(Self {
            _stream: stream,
            publisher,
            transport,
            sample_rate,
            callback,
            longest,
        })
    }

    /// The rate and the block of a live plugin that starts now, for the
    /// longest callback that the device said or had so far. A callback can
    /// be longer later, and the blocks of a plugin that started before are
    /// then late until it starts again.
    pub fn live_format(&self) -> Result<Format, TooLong> {
        let callback = self.callback.max(self.longest.load(Ordering::Relaxed));
        Ok(Format {
            rate: self.sample_rate,
            block: live_block(callback)?,
        })
    }

    /// The device's rate, at which the score of every published snapshot must
    /// be built.
    pub fn sample_rate(&self) -> NonZeroU32 {
        self.sample_rate
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Plays `snapshot` from the next block on. A note that sounds goes on if
    /// the snapshot has it, and fades out otherwise (ADR 39).
    pub fn publish(&self, snapshot: Snapshot) {
        self.publisher.publish(snapshot);
        self.collect();
    }

    /// Frees the snapshot the audio thread is done with. Call it now and then,
    /// such as once a frame, so that a newer one is not held back.
    pub fn collect(&self) {
        self.publisher.collect();
    }
}

/// Number of `f32` samples to preallocate for converting a device with
/// `channels` channels: whole frames up to `BUFFER`, or one whole frame when
/// a single frame is larger than `BUFFER`, and `0` when `channels` is zero.
pub fn buffer_len(channels: usize) -> usize {
    BUFFER
        .checked_div(channels)
        .map_or(0, |frames| frames.max(1) * channels)
}

/// Fills `data` in whole-frame chunks that fit in `buffer`, asking `fill` for
/// `f32` samples and converting each to `T`. Writes silence when `channels`
/// is zero or `buffer` cannot hold a whole frame, and never allocates.
pub fn fill_device<T: Sample + FromSample<f32>>(
    data: &mut [T],
    buffer: &mut [f32],
    channels: usize,
    mut fill: impl FnMut(&mut [f32], usize),
) {
    let chunk = buffer
        .len()
        .checked_div(channels)
        .map_or(0, |frames| frames * channels);
    if chunk == 0 {
        data.fill(T::EQUILIBRIUM);
        return;
    }
    for part in data.chunks_mut(chunk) {
        let samples = &mut buffer[..part.len()];
        fill(samples, channels);
        for (out, &sample) in part.iter_mut().zip(samples.iter()) {
            *out = T::from_sample(sample);
        }
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut engine: Engine,
    longest: std::sync::Arc<AtomicUsize>,
) -> Result<cpal::Stream, OutputError>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let mut buffer = vec![0.0; buffer_len(channels)];
    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| {
                // Here, since the engine can be called more than once in a
                // callback.
                note_callback(&longest, data.len(), channels);
                fill_device(data, &mut buffer, channels, |samples, channels| {
                    engine.fill(samples, channels);
                });
            },
            |error| eprintln!("audio output: {error}"),
            None,
        )
        .map_err(error("cannot open the output stream"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_len_handles_zero_divisors_and_wide_frames() {
        assert_eq!(buffer_len(0), 0);
        assert_eq!(buffer_len(1), BUFFER);
        assert_eq!(buffer_len(2), BUFFER);
        assert_eq!(buffer_len(3), (BUFFER / 3) * 3);
        assert_eq!(buffer_len(3) % 3, 0);
        assert_eq!(buffer_len(BUFFER), BUFFER);
        assert_eq!(buffer_len(BUFFER + 1), BUFFER + 1);
    }

    #[test]
    fn fill_device_splits_chunks_larger_than_buffer_and_non_multiples() {
        let mut buffer = vec![0.0; 6];
        let mut data = vec![-1.0f32; 17];
        let mut chunks = Vec::new();
        let mut next = 1usize;
        fill_device(&mut data, &mut buffer, 2, |samples, channels| {
            assert_eq!(channels, 2);
            chunks.push(samples.len());
            for sample in samples {
                *sample = next as f32;
                next += 1;
            }
        });
        assert_eq!(chunks, [6, 6, 5]);
        let expected: Vec<f32> = (1..=17).map(|i| i as f32).collect();
        assert_eq!(data, expected);

        // Unaligned scratch buffer rounds down to whole frames.
        let mut unaligned = vec![0.0; 5];
        let mut data = vec![0.0f32; 11];
        let mut chunks = Vec::new();
        fill_device(&mut data, &mut unaligned, 2, |samples, channels| {
            assert_eq!(channels, 2);
            chunks.push(samples.len());
            samples.fill(0.25);
        });
        assert_eq!(chunks, [4, 4, 3]);
        assert_eq!(data, vec![0.25; 11]);
    }

    #[test]
    fn fill_device_converts_f32_i16_i32_and_u16() {
        let input = [-1.0f32, -0.5, 0.0, 0.5, 1.0];

        fn run<T: Sample + FromSample<f32> + PartialEq + fmt::Debug>(input: &[f32], fill_value: T) {
            let mut buffer = vec![0.0; 2];
            let mut out = vec![fill_value; input.len()];
            let mut cursor = 0;
            fill_device(&mut out, &mut buffer, 1, |samples, channels| {
                assert_eq!(channels, 1);
                let end = cursor + samples.len();
                samples.copy_from_slice(&input[cursor..end]);
                cursor = end;
            });
            let expected: Vec<T> = input.iter().copied().map(T::from_sample).collect();
            assert_eq!(out, expected);
        }

        run::<f32>(&input, 0.123);
        run::<i16>(&input, 123);
        run::<i32>(&input, 123);
        run::<u16>(&input, 123);
    }

    #[test]
    fn fill_device_writes_silence_for_zero_channels_or_undersized_buffer() {
        let mut buffer = vec![0.0; buffer_len(0)];
        let mut f32_out = vec![0.5f32; 5];
        fill_device(&mut f32_out, &mut buffer, 0, |_, _| {
            panic!("fill must not run for 0 channels");
        });
        assert_eq!(f32_out, [0.0f32; 5]);

        let mut i16_out = vec![42i16; 4];
        fill_device(&mut i16_out, &mut buffer, 0, |_, _| {
            panic!("fill must not run for 0 channels");
        });
        assert_eq!(i16_out, [i16::EQUILIBRIUM; 4]);

        let mut i32_out = vec![42i32; 4];
        fill_device(&mut i32_out, &mut buffer, 0, |_, _| {
            panic!("fill must not run for 0 channels");
        });
        assert_eq!(i32_out, [i32::EQUILIBRIUM; 4]);

        let mut u16_out = vec![0u16; 4];
        fill_device(&mut u16_out, &mut buffer, 0, |_, _| {
            panic!("fill must not run for 0 channels");
        });
        assert_eq!(u16_out, [u16::EQUILIBRIUM; 4]);

        // Buffer smaller than one frame writes silence without panicking.
        let mut tiny = vec![0.0; 1];
        let mut stereo_out = vec![123u16; 4];
        fill_device(&mut stereo_out, &mut tiny, 2, |_, _| {
            panic!("fill must not run when buffer is smaller than one frame");
        });
        assert_eq!(stereo_out, [u16::EQUILIBRIUM; 4]);
    }

    #[test]
    fn fill_device_handles_one_two_and_more_than_buffer_channels() {
        for channels in [1, 2, BUFFER + 1] {
            let mut buffer = vec![0.0; buffer_len(channels)];
            let total = buffer.len() + channels + 3;
            let mut data = vec![0i16; total];
            let mut cursor = 0usize;
            fill_device(&mut data, &mut buffer, channels, |samples, ch| {
                assert_eq!(ch, channels);
                for sample in samples {
                    *sample = if cursor.is_multiple_of(2) { 0.5 } else { -0.5 };
                    cursor += 1;
                }
            });
            assert_eq!(cursor, total);
            assert_eq!(data[0], i16::from_sample(0.5f32));
            assert_eq!(data[1], i16::from_sample(-0.5f32));
            assert_eq!(
                data[total - 1],
                i16::from_sample(if (total - 1).is_multiple_of(2) {
                    0.5f32
                } else {
                    -0.5f32
                })
            );
        }
    }

    /// A block is a whole number of callbacks and at least the shortest
    /// block, and one callback if that is longer. It has the most frames
    /// that the ring takes, and no longer callback can play live. Under
    /// loom the ring takes one frame, so the blocks are those of a real ring.
    #[cfg(not(loom))]
    #[test]
    fn a_block_is_the_fewest_callbacks_that_give_the_host_time() {
        let blocks = [1, 2, 3, 100, 128, 256, 300, 511, 512, 513, 1000, 4096]
            .map(|callback| live_block(callback).unwrap());
        let expected = [
            512, 512, 513, 600, 512, 512, 600, 1022, 512, 513, 1000, 4096,
        ];
        assert_eq!(blocks, expected);
        for callback in 1..=MAX_FRAMES {
            let block = live_block(callback).unwrap();
            assert!(block >= SHORTEST_BLOCK && block.is_multiple_of(callback));
            assert!(block < SHORTEST_BLOCK + callback && block <= MAX_FRAMES);
        }
        assert_eq!(live_block(0), Ok(UNKNOWN_CALLBACK_BLOCK));
        let callback = MAX_FRAMES + 1;
        assert_eq!(live_block(callback), Err(TooLong { callback }));
        let said = "the audio device asks for 8193 frames at once, and a live plugin can take at most 8192";
        assert_eq!(TooLong { callback }.to_string(), said);
    }

    /// The longest callback counts its frames, also of a device with no
    /// channels, which plays nothing.
    #[test]
    fn the_longest_callback_is_kept() {
        let longest = AtomicUsize::new(0);
        for (samples, channels, frames) in [(0, 0, 0), (512, 2, 256), (300, 1, 300), (512, 2, 300)]
        {
            note_callback(&longest, samples, channels);
            assert_eq!(longest.load(Ordering::Relaxed), frames);
        }
        note_callback(&longest, 900, 0);
        assert_eq!(longest.load(Ordering::Relaxed), 300);
    }

    /// A stream without an audio device. The test runs the engine instead.
    #[cfg(not(loom))]
    struct NoDevice;

    #[cfg(not(loom))]
    impl StreamTrait for NoDevice {
        fn play(&self) -> Result<(), cpal::Error> {
            Ok(())
        }

        fn pause(&self) -> Result<(), cpal::Error> {
            Ok(())
        }

        fn buffer_size(&self) -> Result<cpal::FrameCount, cpal::Error> {
            Ok(0)
        }

        fn now(&self) -> cpal::StreamInstant {
            cpal::StreamInstant::ZERO
        }
    }

    /// A live plugin gets blocks for the longest callback that the device
    /// said or had, at the device's rate.
    #[cfg(not(loom))]
    #[test]
    fn a_live_plugin_gets_blocks_for_the_longest_callback() {
        let (publisher, _player) = handoff();
        let rate = NonZeroU32::new(44_100).unwrap();
        let mut output = Output {
            _stream: cpal::platform::CustomStream::from_stream(NoDevice).into(),
            publisher,
            transport: Arc::default(),
            sample_rate: rate,
            callback: 0,
            longest: std::sync::Arc::default(),
        };
        let format = |block| Ok(Format { rate, block });
        assert_eq!(output.live_format(), format(UNKNOWN_CALLBACK_BLOCK));
        output.longest.store(300, Ordering::Relaxed);
        assert_eq!(output.live_format(), format(600));
        output.callback = 256;
        assert_eq!(output.live_format(), format(600));
        output.callback = 700;
        assert_eq!(output.live_format(), format(700));
        output.longest.store(MAX_FRAMES + 1, Ordering::Relaxed);
        let callback = MAX_FRAMES + 1;
        assert_eq!(output.live_format(), Err(TooLong { callback }));
    }

    /// Each published snapshot is played from the next block on. Publishing
    /// one also frees the one before, so that the third is not held back.
    #[cfg(not(loom))]
    #[test]
    fn publish_hands_each_snapshot_to_the_engine() {
        let (publisher, player) = handoff();
        let transport = Arc::new(Transport::default());
        let mut engine = Engine::new(player, transport.clone());
        let sample_rate = NonZeroU32::new(8000).unwrap();
        let output = Output {
            _stream: cpal::platform::CustomStream::from_stream(NoDevice).into(),
            publisher,
            transport,
            sample_rate,
            callback: 0,
            longest: std::sync::Arc::default(),
        };
        output.transport().play();
        let mut states = crate::state::States::default();
        // The metronome clicks on frame 0, so a snapshot with it sounds there.
        for metronome in [true, false, true] {
            let project = pathos_core::Project::default();
            let assets = pathos_render::Assets::new();
            let mut score =
                pathos_render::Score::new(&project, output.sample_rate(), &assets).unwrap();
            if metronome {
                score = score.with_metronome();
            }
            output.publish(Snapshot::new(score, &mut states));
            output.transport().seek(0);
            let mut out = [0.0; 64];
            engine.fill(&mut out, 2);
            assert_eq!(out.iter().any(|&sample| sample != 0.0), metronome);
        }
    }
}
