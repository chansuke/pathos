//! The audio ports of each plugin of the file, and what a plugin does with
//! those that are not its main output.

use std::ffi::CStr;

use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType,
};
use clack_plugin::plugin::features::{AUDIO_EFFECT, INSTRUMENT, STEREO as STEREO_FEATURE};
use clack_plugin::prelude::*;

#[derive(Clone, Copy)]
pub struct Port {
    pub channels: u32,
    /// The type, or `None` if it is not specified.
    pub kind: Option<&'static CStr>,
    /// Whether the plugin describes the port when the host asks.
    pub described: bool,
}

const fn port(channels: u32) -> Port {
    Port {
        channels,
        kind: None,
        described: true,
    }
}

const fn typed(channels: u32, kind: &'static CStr) -> Port {
    Port {
        channels,
        kind: Some(kind),
        described: true,
    }
}

const MONO: Port = typed(1, c"mono");
const STEREO: Port = typed(2, c"stereo");
const WIDE: Port = port(64);

/// What the plugin does when the host wants to render offline.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Offline {
    Works,
    /// It says that it works only in real time.
    RealTimeOnly,
    /// It refuses only once the host sets the mode.
    Refuses,
}

/// What one plugin of the file has.
pub struct Layout {
    pub id: &'static str,
    /// The list of features, or `None` if the plugin has no list.
    pub features: Option<&'static [&'static CStr]>,
    pub inputs: &'static [Port],
    pub outputs: &'static [Port],
    /// The output with the flag for the main one.
    pub flagged: Option<usize>,
    pub takes_notes: bool,
    /// The layout that the plugin changes to while it is activated, which
    /// CLAP forbids. It tells the host.
    pub becomes: Option<&'static str>,
    /// The same, but the plugin changes in its first `on_main_thread` after
    /// the activation.
    pub becomes_later: Option<&'static str>,
    /// Whether making the plugin hangs. It first starts another process and
    /// prints [`HANGS`](crate::HANGS).
    pub hangs: bool,
    pub offline: Offline,
    /// Whether the plugin has CLAP's state extension.
    pub has_state: bool,
}

impl Layout {
    /// The output that the plugin plays its notes on.
    pub fn main(&self) -> usize {
        self.flagged.unwrap_or(0)
    }

    pub fn ports(&self, is_input: bool) -> &'static [Port] {
        if is_input { self.inputs } else { self.outputs }
    }

    pub(crate) fn describe(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        let place = index as usize;
        let Some(port) = self.ports(is_input).get(place).filter(|p| p.described) else {
            return;
        };
        writer.set(&AudioPortInfo {
            id: ClapId::new(index),
            name: b"Port",
            channel_count: port.channels,
            flags: if !is_input && self.flagged == Some(place) {
                AudioPortFlags::IS_MAIN
            } else {
                AudioPortFlags::empty()
            },
            port_type: port.kind.map(AudioPortType),
            in_place_pair: None,
        });
    }
}

const DEFAULT: Layout = Layout {
    id: crate::ID,
    features: Some(&[INSTRUMENT]),
    inputs: &[],
    outputs: &[STEREO],
    flagged: Some(0),
    takes_notes: true,
    becomes: None,
    becomes_later: None,
    hangs: false,
    offline: Offline::Works,
    has_state: true,
};

pub const OUTPUTS: &str = "pathos.test-plugin.outputs";
pub const ONE_INPUT: &str = "pathos.test-plugin.one-input";
pub const INPUTS: &str = "pathos.test-plugin.inputs";
pub const MAIN_LATER: &str = "pathos.test-plugin.main-later";
/// No output has the flag for the main one.
pub const NO_FLAG: &str = "pathos.test-plugin.no-flag";
pub const MONO_MAIN: &str = "pathos.test-plugin.mono";
/// 256 inputs and 256 outputs.
pub const MOST_PORTS: &str = "pathos.test-plugin.most-ports";
/// 2048 channels, and 64 in most ports.
pub const MOST_CHANNELS: &str = "pathos.test-plugin.most-channels";
/// Has the ports of [`INPUTS`] once it was activated.
pub const BECOMES_INPUTS: &str = "pathos.test-plugin.becomes-inputs";

/// Has the ports of [`INPUTS`] once it was called back after that.
pub const BECOMES_INPUTS_LATER: &str = "pathos.test-plugin.becomes-inputs-later";

pub const SURROUND: &str = "pathos.test-plugin.surround";
pub const SURROUND_TYPE: &str = "pathos.test-plugin.surround-type";
pub const NO_CHANNELS: &str = "pathos.test-plugin.no-channels";
pub const NO_OUTPUT: &str = "pathos.test-plugin.no-output";
pub const NOT_DESCRIBED: &str = "pathos.test-plugin.not-described";
pub const TOO_MANY_INPUTS: &str = "pathos.test-plugin.too-many-inputs";
pub const TOO_MANY_OUTPUTS: &str = "pathos.test-plugin.too-many-outputs";
/// An output with 65 channels.
pub const TOO_WIDE: &str = "pathos.test-plugin.too-wide";
/// An input with as many channels as a port can say that it has.
pub const WIDEST: &str = "pathos.test-plugin.widest";
/// 2049 channels.
pub const TOO_MANY_CHANNELS: &str = "pathos.test-plugin.too-many-channels";
/// An effect, which takes no notes.
pub const EFFECT: &str = "pathos.test-plugin.effect";
/// Says in every activation that its ports have changed.
pub const RESTLESS: &str = "pathos.test-plugin.restless";
pub const REAL_TIME_ONLY: &str = "pathos.test-plugin.real-time-only";
pub const REFUSES_OFFLINE: &str = "pathos.test-plugin.refuses-offline";
/// Has parameters, but not CLAP's state extension.
pub const NO_STATE: &str = "pathos.test-plugin.no-state";
/// Cannot be loaded, since making it hangs.
pub const HANGS_ON_LOAD: &str = "pathos.test-plugin.hangs-on-load";

const MANY_CHANNELS: [Port; 17] = {
    let mut ports = [WIDE; 17];
    ports[0] = STEREO;
    ports
};

/// The plugins of the file. A layout is set by its index.
pub const LAYOUTS: [Layout; 27] = [
    DEFAULT,
    Layout {
        id: OUTPUTS,
        features: None,
        outputs: &[STEREO, STEREO, MONO],
        ..DEFAULT
    },
    Layout {
        id: ONE_INPUT,
        features: Some(&[STEREO_FEATURE, INSTRUMENT]),
        inputs: &[STEREO],
        ..DEFAULT
    },
    Layout {
        id: INPUTS,
        inputs: &[STEREO, MONO, port(0), port(6)],
        outputs: &[STEREO, port(0), port(6)],
        ..DEFAULT
    },
    Layout {
        id: MAIN_LATER,
        inputs: &[MONO],
        outputs: &[MONO, STEREO, STEREO],
        flagged: Some(1),
        ..DEFAULT
    },
    Layout {
        id: NO_FLAG,
        features: Some(&[]),
        outputs: &[port(2), MONO],
        flagged: None,
        ..DEFAULT
    },
    Layout {
        id: MONO_MAIN,
        features: Some(&[c"instruments", c"an instrument"]),
        outputs: &[MONO, STEREO],
        ..DEFAULT
    },
    Layout {
        id: MOST_PORTS,
        inputs: &[MONO; 256],
        outputs: &[STEREO; 256],
        ..DEFAULT
    },
    Layout {
        id: MOST_CHANNELS,
        inputs: &{
            let mut ports = [WIDE; 16];
            ports[15] = port(62);
            ports
        },
        outputs: &MANY_CHANNELS,
        ..DEFAULT
    },
    Layout {
        id: BECOMES_INPUTS,
        becomes: Some(INPUTS),
        ..DEFAULT
    },
    Layout {
        id: BECOMES_INPUTS_LATER,
        becomes_later: Some(INPUTS),
        ..DEFAULT
    },
    Layout {
        id: SURROUND,
        outputs: &[typed(6, c"surround"), STEREO],
        ..DEFAULT
    },
    Layout {
        id: SURROUND_TYPE,
        outputs: &[typed(2, c"surround")],
        ..DEFAULT
    },
    Layout {
        id: NO_CHANNELS,
        outputs: &[port(0)],
        ..DEFAULT
    },
    Layout {
        id: NO_OUTPUT,
        inputs: &[STEREO],
        outputs: &[],
        ..DEFAULT
    },
    Layout {
        id: NOT_DESCRIBED,
        outputs: &[
            STEREO,
            Port {
                channels: 2,
                kind: None,
                described: false,
            },
        ],
        ..DEFAULT
    },
    Layout {
        id: TOO_MANY_INPUTS,
        inputs: &[MONO; 257],
        ..DEFAULT
    },
    Layout {
        id: TOO_MANY_OUTPUTS,
        outputs: &[STEREO; 257],
        ..DEFAULT
    },
    Layout {
        id: TOO_WIDE,
        outputs: &[STEREO, port(65)],
        ..DEFAULT
    },
    Layout {
        id: WIDEST,
        inputs: &[port(u32::MAX)],
        ..DEFAULT
    },
    Layout {
        id: TOO_MANY_CHANNELS,
        inputs: &{
            let mut ports = [WIDE; 16];
            ports[15] = port(63);
            ports
        },
        outputs: &MANY_CHANNELS,
        ..DEFAULT
    },
    Layout {
        id: EFFECT,
        features: Some(&[AUDIO_EFFECT]),
        inputs: &[STEREO],
        takes_notes: false,
        ..DEFAULT
    },
    Layout {
        id: RESTLESS,
        becomes: Some(RESTLESS),
        ..DEFAULT
    },
    Layout {
        id: REAL_TIME_ONLY,
        offline: Offline::RealTimeOnly,
        ..DEFAULT
    },
    Layout {
        id: REFUSES_OFFLINE,
        offline: Offline::Refuses,
        ..DEFAULT
    },
    Layout {
        id: NO_STATE,
        has_state: false,
        ..DEFAULT
    },
    Layout {
        id: HANGS_ON_LOAD,
        hangs: true,
        ..DEFAULT
    },
];

/// The index of a layout, which is one of [`LAYOUTS`].
pub fn layout(id: &str) -> usize {
    LAYOUTS
        .iter()
        .position(|layout| layout.id == id)
        .unwrap_or_default()
}

/// What each sample of the main output gets for input `index` if that is not
/// silent before the block.
pub fn not_silent(index: usize) -> f32 {
    (2 << (index % 8)) as f32
}

/// What it gets if the host gave the plugin buffers for other ports.
pub const WRONG_PORTS: f32 = 1024.0;
/// What it gets if the time of the block is before the end of the last one.
pub const WRONG_TIME: f32 = 4096.0;
/// What it is if two channels of the other ports share samples. A main output
/// that shares its samples holds what was written into the other channel.
pub const SHARED: f32 = 2048.0;
/// What the first of the other channels is filled with. Each channel after it
/// gets one more.
pub const LOUD: f32 = 100.0;

/// Looks at the buffers before the plugin writes into them, and returns what
/// the samples of the main output get.
pub(crate) fn check(audio: &mut Audio, layout: &Layout) -> f32 {
    let mut add = 0.0;
    let mut are_right = audio.input_port_count() == layout.inputs.len()
        && audio.output_port_count() == layout.outputs.len();
    for (index, (port, expected)) in audio.input_ports().zip(layout.inputs).enumerate() {
        let Some(channels) = port
            .channels()
            .ok()
            .and_then(|channels| channels.into_f32())
        else {
            return WRONG_PORTS;
        };
        are_right &= channels.channel_count() == expected.channels
            // Only channels that exist can be constant.
            && port.constant_mask().to_bits().checked_shr(expected.channels).unwrap_or(0) == 0;
        if channels.iter().flatten().any(|sample| *sample != 0.0) {
            add += not_silent(index);
        }
    }
    for (port, expected) in audio.output_ports().zip(layout.outputs) {
        are_right &= port.channel_count() == expected.channels;
    }
    if are_right { add } else { add + WRONG_PORTS }
}

/// Fills every channel but those of the output `main` with a loud value of
/// its own, also in the inputs, which CLAP forbids. If a channel does not
/// keep its value, the main output is filled with [`SHARED`]. Returns `None`
/// if a port has no 32-bit samples.
pub(crate) fn fill_the_others(audio: &mut Audio, main: usize) -> Option<()> {
    let mut loud = LOUD;
    for port in audio.input_ports() {
        for channel in port.channels().ok()?.into_f32()?.raw_data() {
            for frame in 0..audio.frames_count() as usize {
                // SAFETY: the host gives each channel as many samples as the
                // block has frames. This plugin is loaded only by the host of
                // pathos, whose buffers can be written to, and no reference to
                // the samples exists here.
                unsafe { channel.add(frame).write(loud) };
            }
            loud += 1.0;
        }
    }
    for (index, mut port) in audio.output_ports().enumerate() {
        if index != main {
            for channel in port.channels().ok()?.into_f32()?.iter_mut() {
                channel.fill(loud);
                loud += 1.0;
            }
        }
    }

    let mut loud = LOUD;
    let mut keeps = |channel: &[f32]| {
        let keeps = channel.iter().all(|sample| *sample == loud);
        loud += 1.0;
        keeps
    };
    let mut keep = true;
    for port in audio.input_ports() {
        for channel in port.channels().ok()?.into_f32()? {
            keep &= keeps(channel);
        }
    }
    for (index, mut port) in audio.output_ports().enumerate() {
        if index != main {
            for channel in port.channels().ok()?.into_f32()? {
                keep &= keeps(channel);
            }
        }
    }
    if !keep {
        let mut port = audio.output_port(main)?;
        for channel in port.channels().ok()?.into_f32()?.iter_mut() {
            channel.fill(SHARED);
        }
    }
    Some(())
}
