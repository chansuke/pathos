//! The host's audio thread: it processes the blocks that the app sends, one
//! after another. It allocates nothing once it runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use clack_extensions::note_ports::NoteDialect;
use clack_extensions::params::PluginParams;
use clack_host::events::Match;
use clack_host::events::event_types::{MidiEvent, NoteOffEvent, NoteOnEvent, ParamValueEvent};
use clack_host::prelude::*;
use pathos_plugin_ipc::block::{Event, EventKind};
use pathos_plugin_ipc::memory::SharedRing;
use pathos_plugin_ipc::process::end_now;
use pathos_plugin_ipc::ring::{Before, MAX_EVENTS, Receiver};
use pathos_plugin_ipc::wait::{Sleeper, Waker};

use crate::callbacks::{Asked, Callbacks, become_audio_thread, take};

const KEYS: u8 = 128;
/// The most events of a block for the plugin: a note-off for each key and
/// MIDI's "all notes off", and then the block's own.
const MAX_INPUT: usize = KEYS as usize + 1 + MAX_EVENTS;

/// What the audio thread has in every activation.
pub struct Exchange {
    pub receiver: Receiver<SharedRing>,
    pub sleeper: Sleeper,
    pub done: Waker,
    /// The keys that had a note-on since the notes were last stopped. A
    /// note-off does not take its key out, since another note on the key may
    /// still sound, so a key that sounds is never missing.
    pub keys: u128,
    /// The frames since the plugin was last reset.
    pub time: u64,
}

/// How the plugin takes its input.
#[derive(Clone, Copy)]
pub struct Input {
    /// `Clap` or `Midi`.
    pub dialect: NoteDialect,
    /// The number of channels of the output, 1 or 2.
    pub channels: usize,
    pub params: Option<PluginParams>,
}

/// What the thread gives back when it stops.
pub struct Stopped {
    pub processor: StoppedPluginAudioProcessor<Callbacks>,
    pub exchange: Exchange,
}

pub struct AudioThread {
    thread: JoinHandle<Stopped>,
    stop: Arc<AtomicBool>,
}

impl AudioThread {
    pub fn start(
        processor: StoppedPluginAudioProcessor<Callbacks>,
        exchange: Exchange,
        input: Input,
        max_frames: usize,
        asked: Arc<Asked>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stops = stop.clone();
        let mut buffers = Buffers::new(max_frames);
        let thread = thread::Builder::new()
            .name("audio".to_owned())
            .spawn(move || {
                become_audio_thread();
                run(processor, exchange, input, &mut buffers, &asked, &stops)
            })?;
        Ok(Self { thread, stop })
    }

    /// Stops the thread after the block it processes, and waits for it.
    /// Returns `None` if it panicked.
    pub fn stop(self, waker: &Waker) -> Option<Stopped> {
        self.stop.store(true, Ordering::Release);
        waker.wake();
        self.thread.join().ok()
    }
}

struct Buffers {
    events: EventBuffer,
    left: Box<[f32]>,
    right: Box<[f32]>,
    ports: AudioPorts,
}

impl Buffers {
    fn new(max_frames: usize) -> Self {
        let channel = || vec![0.0; max_frames].into_boxed_slice();
        Self {
            events: EventBuffer::with_capacity(MAX_INPUT),
            left: channel(),
            right: channel(),
            ports: AudioPorts::with_capacity(2, 1),
        }
    }
}

fn run(
    processor: StoppedPluginAudioProcessor<Callbacks>,
    mut exchange: Exchange,
    input: Input,
    buffers: &mut Buffers,
    asked: &Asked,
    stop: &AtomicBool,
) -> Stopped {
    let mut processor = PluginAudioProcessor::from(processor);
    // If it fails, every block fails, which the app reports.
    let _ = processor.start_processing();
    loop {
        while !stop.load(Ordering::Acquire) {
            match exchange.receiver.receive() {
                Ok(Some(block)) => {
                    let before = block.before();
                    let frames = block.frames();
                    if before.reset {
                        processor.reset();
                        exchange.keys = 0;
                        exchange.time = 0;
                    }
                    buffers.events.clear();
                    push_events(
                        &mut buffers.events,
                        input.dialect,
                        before,
                        &mut exchange.keys,
                        block.events(),
                    );
                    let processed = process(
                        &mut processor,
                        buffers,
                        input.channels,
                        frames,
                        exchange.time,
                    );
                    exchange.time += frames as u64;
                    let right = if input.channels == 1 {
                        &buffers.left
                    } else {
                        &buffers.right
                    };
                    block.finish(processed.then_some([&buffers.left[..], &right[..]]));
                    exchange.done.wake();
                }
                Ok(None) => break,
                // The app has broken the protocol, so nothing it sends can be
                // trusted, and it sees this process end.
                Err(_) => end_now(),
            }
        }
        if stop.load(Ordering::Acquire) {
            let processor = processor.into_stopped();
            return Stopped {
                processor,
                exchange,
            };
        }
        // Processing a block flushes the parameters too, but none is there.
        if take(&asked.flush)
            && let Some(params) = input.params
        {
            let mut output = OutputEvents::void();
            params.flush_active(
                &mut processor.plugin_handle(),
                &InputEvents::empty(),
                &mut output,
            );
        }
        // The pipe is emptied before the next look for blocks, as
        // `Receiver::receive` requires.
        if !matches!(exchange.sleeper.sleep(), Ok(true)) {
            end_now();
        }
    }
}

/// Returns whether the plugin processed the block.
fn process(
    processor: &mut PluginAudioProcessor<Callbacks>,
    buffers: &mut Buffers,
    channels: usize,
    frames: usize,
    time: u64,
) -> bool {
    let Ok(processor) = processor.as_started_mut() else {
        return false;
    };
    let (left, right) = (&mut buffers.left[..frames], &mut buffers.right[..frames]);
    // A plugin that leaves a part of its output unwritten gives silence.
    left.fill(0.0);
    right.fill(0.0);
    let mut output = buffers.ports.with_output_buffers([AudioPortBuffer {
        latency: 0,
        channels: AudioPortBufferType::f32_output_only([left, right].into_iter().take(channels)),
    }]);
    processor
        .process(
            &InputAudioBuffers::empty(),
            &mut output,
            &buffers.events.as_input(),
            &mut OutputEvents::void(),
            Some(time),
            None,
        )
        .is_ok()
}

/// Adds the events of a block for the plugin. Before them, if the block says
/// so, every key in `keys` gets a note-off for all of its notes. A reset has
/// stopped the notes already and left no key in `keys`.
fn push_events(
    buffer: &mut EventBuffer,
    dialect: NoteDialect,
    before: Before,
    keys: &mut u128,
    events: &[Event],
) {
    let clap = dialect == NoteDialect::Clap;
    if before.stop_notes {
        for key in (0..KEYS).filter(|key| *keys >> key & 1 == 1) {
            if clap {
                let all = Pckn::new(0u16, 0u16, u16::from(key), Match::All);
                buffer.push(&NoteOffEvent::new(0, all, 0.0));
            } else {
                buffer.push(&MidiEvent::new(0, 0, [0x80, key, 0]));
            }
        }
        if !clap {
            buffer.push(&MidiEvent::new(0, 0, [0xb0, 123, 0]));
        }
        *keys = 0;
    }
    for event in events {
        let time = event.frame;
        match event.kind {
            EventKind::NoteOn {
                note,
                key,
                velocity,
            } => {
                *keys |= 1 << key;
                if clap {
                    let pckn = Pckn::new(0u16, 0u16, u16::from(key), note);
                    buffer.push(&NoteOnEvent::new(time, pckn, velocity));
                } else {
                    // In MIDI, a note-on with the velocity 0 is a note-off.
                    let velocity = (velocity * 127.0).round().clamp(1.0, 127.0) as u8;
                    buffer.push(&MidiEvent::new(time, 0, [0x90, key, velocity]));
                }
            }
            EventKind::NoteOff { note, key } => {
                if clap {
                    let pckn = Pckn::new(0u16, 0u16, u16::from(key), note);
                    buffer.push(&NoteOffEvent::new(time, pckn, 0.0));
                } else {
                    buffer.push(&MidiEvent::new(time, 0, [0x80, key, 0]));
                }
            }
            // CLAP keeps the largest identifier for "none", and no plugin has
            // a parameter with it.
            EventKind::Parameter { id, value } => {
                if let Some(id) = ClapId::from_raw(id) {
                    let all = Pckn::match_all();
                    buffer.push(&ParamValueEvent::new(time, id, all, value));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clack_host::events::spaces::CoreEventSpace;

    use super::*;

    fn note_on(note: u32, key: u8, velocity: f64) -> Event {
        let kind = EventKind::NoteOn {
            note,
            key,
            velocity,
        };
        Event { frame: 3, kind }
    }

    fn stop_notes() -> Before {
        Before {
            stop_notes: true,
            reset: false,
        }
    }

    /// The key and the note of each note-off, where `None` is every note.
    fn note_offs(buffer: &EventBuffer) -> Vec<(u16, Option<u32>)> {
        let offs = buffer
            .iter()
            .filter_map(|event| match event.as_core_event() {
                Some(CoreEventSpace::NoteOff(off)) => {
                    Some((off.key().into_specific()?, off.note_id().into_specific()))
                }
                _ => None,
            });
        offs.collect()
    }

    fn midi(buffer: &EventBuffer) -> Vec<(u32, [u8; 3])> {
        let events = buffer
            .iter()
            .filter_map(|event| match event.as_core_event() {
                Some(CoreEventSpace::Midi(midi)) => Some((event.header().time(), midi.data())),
                _ => None,
            });
        events.collect()
    }

    #[test]
    fn stopping_the_notes_ends_every_key_that_may_sound() {
        let mut buffer = EventBuffer::with_capacity(MAX_INPUT);
        let mut keys = 0;
        let off = Event {
            frame: 4,
            kind: EventKind::NoteOff { note: 1, key: 60 },
        };
        // Two notes on one key, of which only one ends.
        let events = [
            note_on(1, 60, 1.0),
            note_on(2, 60, 1.0),
            note_on(3, 127, 1.0),
            off,
        ];
        push_events(
            &mut buffer,
            NoteDialect::Clap,
            Before::default(),
            &mut keys,
            &events,
        );
        assert_eq!(note_offs(&buffer), [(60, Some(1))]);
        buffer.clear();
        let next = [note_on(4, 0, 1.0)];
        push_events(
            &mut buffer,
            NoteDialect::Clap,
            stop_notes(),
            &mut keys,
            &next,
        );
        assert_eq!(note_offs(&buffer), [(60, None), (127, None)]);
        assert_eq!(keys, 1, "only the note of this block");
    }

    #[test]
    fn a_plugin_that_takes_only_midi_gets_midi() {
        let mut buffer = EventBuffer::with_capacity(MAX_INPUT);
        let mut keys = 0;
        let events = [note_on(1, 60, 1.0), note_on(2, 61, 0.0)];
        push_events(
            &mut buffer,
            NoteDialect::Midi,
            Before::default(),
            &mut keys,
            &events,
        );
        assert_eq!(midi(&buffer), [(3, [0x90, 60, 127]), (3, [0x90, 61, 1])]);
        buffer.clear();
        let off = Event {
            frame: 5,
            kind: EventKind::NoteOff { note: 9, key: 62 },
        };
        push_events(
            &mut buffer,
            NoteDialect::Midi,
            stop_notes(),
            &mut keys,
            &[off],
        );
        let stopped = [(0, [0x80, 60, 0]), (0, [0x80, 61, 0]), (0, [0xb0, 123, 0])];
        assert_eq!(midi(&buffer)[..3], stopped);
        assert_eq!(midi(&buffer)[3..], [(5, [0x80, 62, 0])]);
    }

    #[test]
    fn a_parameter_keeps_its_value_and_frame() {
        let mut buffer = EventBuffer::with_capacity(MAX_INPUT);
        let parameter = |id| Event {
            frame: 7,
            kind: EventKind::Parameter { id, value: -0.25 },
        };
        let events = [parameter(5), parameter(u32::MAX)];
        push_events(
            &mut buffer,
            NoteDialect::Clap,
            Before::default(),
            &mut 0,
            &events,
        );
        assert_eq!(
            buffer.len(),
            1,
            "the identifier that means none is left out"
        );
        let Some(CoreEventSpace::ParamValue(change)) =
            buffer.get(0).and_then(|event| event.as_core_event())
        else {
            panic!("not a parameter");
        };
        let id = change.param_id().map(ClapId::get);
        assert_eq!((id, change.value()), (Some(5), -0.25));
        assert_eq!(buffer.get(0).map(|event| event.header().time()), Some(7));
    }
}
