//! The audio ports of the plugin, and the buffers that it gets for them.
//!
//! The plugin gets a buffer of 32-bit samples for every channel that it
//! describes, since CLAP requires the same number of ports and every plugin
//! takes 32 bits. No two channels share samples, so nothing is processed in
//! place. Only the main output is played.

use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfoBuffer, AudioPortType, PluginAudioPorts,
};
use std::ops::Range;

use clack_host::prelude::*;
use pathos_plugin_ipc::ring::MAX_FRAMES;

use crate::plugin::Failure;

/// The most inputs, and the most outputs.
const MAX_PORTS: u32 = 256;
/// The most channels of a port. CLAP's mask of the constant channels has no
/// more bits.
const MAX_CHANNELS: u32 = 64;
/// The most memory for the samples of all ports, in bytes. It is counted for
/// the largest block that the ring can hold, so that it does not depend on
/// the block size whether a plugin is supported.
const MAX_BYTES: usize = 64 << 20;

/// The ports that the plugin described while it was inactive, within the
/// limits.
pub struct Layout {
    /// The number of channels of each input.
    inputs: Vec<usize>,
    /// The number of channels of each output.
    outputs: Vec<usize>,
    /// The index of the main output, which is mono or stereo.
    main: usize,
}

struct Port {
    channels: u32,
    is_main: bool,
    /// Whether the type of the port is neither mono, stereo nor unspecified.
    is_other_type: bool,
}

impl Layout {
    /// Reads the ports, or says why this host cannot use them. CLAP lets a
    /// host do this only while the plugin is inactive, on the main thread.
    pub fn read(
        ports: &PluginAudioPorts,
        plugin: &PluginMainThreadHandle,
    ) -> Result<Self, Failure> {
        let inputs = read_ports(ports, plugin, true)?;
        let outputs = read_ports(ports, plugin, false)?;
        let bytes = inputs
            .iter()
            .chain(&outputs)
            .try_fold(0usize, |sum, port| sum.checked_add(port.channels as usize))
            .and_then(|channels| channels.checked_mul(MAX_FRAMES))
            .and_then(|samples| samples.checked_mul(size_of::<f32>()));
        if bytes.is_none_or(|bytes| bytes > MAX_BYTES) {
            return Err(format!(
                "the audio ports of the plugin need more than {} MiB",
                MAX_BYTES >> 20
            ));
        }
        // CLAP allows one main output and puts it first. A flag on a later
        // port still says which output the plugin means. CLAP does not say
        // which one is the main output if none has the flag.
        let main = outputs.iter().position(|port| port.is_main).unwrap_or(0);
        let port = outputs.get(main).ok_or("the plugin has no audio output")?;
        if !(1..=2).contains(&port.channels) {
            return Err(format!(
                "only mono and stereo are supported, and the main output of this plugin has \
                 {} channels",
                port.channels
            ));
        }
        if port.is_other_type {
            return Err(
                "only mono and stereo are supported, and the main output of this plugin has \
                 another type"
                    .to_owned(),
            );
        }
        let channels = |ports: Vec<Port>| {
            let channels = ports.into_iter().map(|port| port.channels as usize);
            channels.collect()
        };
        Ok(Self {
            inputs: channels(inputs),
            outputs: channels(outputs),
            main,
        })
    }
}

fn read_ports(
    ports: &PluginAudioPorts,
    plugin: &PluginMainThreadHandle,
    is_input: bool,
) -> Result<Vec<Port>, Failure> {
    let direction = if is_input { "input" } else { "output" };
    let count = ports.count(plugin, is_input);
    if count > MAX_PORTS {
        return Err(format!(
            "the plugin has {count} audio {direction}s, and at most {MAX_PORTS} are supported"
        ));
    }
    let ports = (0..count).map(|index| {
        let number = index + 1;
        let mut buffer = AudioPortInfoBuffer::new();
        let port = ports
            .get(plugin, index, is_input, &mut buffer)
            .ok_or_else(|| {
                format!("the plugin does not describe its audio {direction} {number}")
            })?;
        let channels = port.channel_count;
        if channels > MAX_CHANNELS {
            return Err(format!(
                "audio {direction} {number} of the plugin has {channels} channels, \
                 and at most {MAX_CHANNELS} are supported"
            ));
        }
        let known = [AudioPortType::MONO, AudioPortType::STEREO];
        Ok(Port {
            channels,
            is_main: port.flags.contains(AudioPortFlags::IS_MAIN),
            is_other_type: port.port_type.is_some_and(|kind| !known.contains(&kind)),
        })
    });
    ports.collect()
}

/// The samples of all ports. Making them allocates everything, and using them
/// allocates nothing.
pub struct PortBuffers {
    max_frames: usize,
    /// The channels of each port, one after another, with `max_frames`
    /// samples each.
    inputs: Vec<Box<[f32]>>,
    outputs: Vec<Box<[f32]>>,
    main: usize,
    // clack gives a plugin wrong pointers if one of these grows, so each has
    // the exact number of channels and ports from the start.
    input_ports: AudioPorts,
    output_ports: AudioPorts,
}

impl PortBuffers {
    /// `max_frames` is from 1 to [`MAX_FRAMES`], so with the limits of the
    /// layout no size overflows.
    pub fn new(layout: &Layout, max_frames: usize) -> Self {
        let samples = |ports: &[usize]| {
            let ports = ports.iter();
            let ports = ports.map(|channels| vec![0.0; channels * max_frames].into_boxed_slice());
            ports.collect()
        };
        let pointers = |ports: &[usize]| AudioPorts::with_capacity(ports.iter().sum(), ports.len());
        Self {
            max_frames,
            inputs: samples(&layout.inputs),
            outputs: samples(&layout.outputs),
            main: layout.main,
            input_ports: pointers(&layout.inputs),
            output_ports: pointers(&layout.outputs),
        }
    }

    /// The buffers for these frames of a block, all silent: a plugin may
    /// have written into its inputs, and what it leaves unwritten in its
    /// outputs is silence.
    pub fn silent(
        &mut self,
        frames: Range<usize>,
    ) -> (InputAudioBuffers<'_>, OutputAudioBuffers<'_>) {
        let max_frames = self.max_frames;
        // clack sets the constant mask by the number of the port and not by
        // that of the channel, so no channel is said to be constant.
        let inputs = self.inputs.iter_mut().map(|port| AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_input_only(
                silent_channels(port, max_frames, frames.clone()).map(|buffer| InputChannel {
                    buffer,
                    is_constant: false,
                }),
            ),
        });
        let outputs = self.outputs.iter_mut().map(|port| AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_output_only(silent_channels(
                port,
                max_frames,
                frames.clone(),
            )),
        });
        (
            self.input_ports.with_input_buffers(inputs),
            self.output_ports.with_output_buffers(outputs),
        )
    }

    /// The left and the right samples of the main output, which are the same
    /// if it is mono.
    pub fn main(&self) -> Option<[&[f32]; 2]> {
        let mut channels = self.outputs.get(self.main)?.chunks_exact(self.max_frames);
        let left = channels.next()?;
        Some([left, channels.next().unwrap_or(left)])
    }
}

fn silent_channels(
    port: &mut [f32],
    max_frames: usize,
    frames: Range<usize>,
) -> impl Iterator<Item = &mut [f32]> {
    port.chunks_exact_mut(max_frames).map(move |channel| {
        let channel = &mut channel[frames.clone()];
        channel.fill(0.0);
        channel
    })
}
