//! The host's audio thread: it processes the blocks that the app sends, one
//! after another. It allocates nothing once it runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use clack_extensions::note_ports::NoteDialect;
use clack_extensions::params::PluginParams;
use clack_host::events::event_types::{
    MidiEvent, NoteOffEvent, NoteOnEvent, ParamValueEvent, TransportEvent, TransportFlags,
};
use clack_host::events::io::{OutputEventBuffer, TryPushError};
use clack_host::events::spaces::CoreEventSpace;
use clack_host::events::{Event as _, EventFlags, Match, UnknownEvent};
use clack_host::prelude::*;
use clack_host::utils::{BeatTime, SecondsTime};
use pathos_plugin_ipc::block::{Event, EventKind, Transport};
use pathos_plugin_ipc::memory::SharedRing;
use pathos_plugin_ipc::message::MAX_ITEMS;
use pathos_plugin_ipc::output::{self, Output};
use pathos_plugin_ipc::process::end_now;
use pathos_plugin_ipc::ring::{Before, MAX_EVENTS, Receiver};
use pathos_plugin_ipc::values::{self, Answer, Item};
use pathos_plugin_ipc::wait::{Sleeper, Waker};

use crate::callbacks::{Asked, Callbacks, become_audio_thread, take};
use crate::parameters;
use crate::ports::{Layout, PortBuffers};

const KEYS: u8 = 128;
/// The beats of a bar. The song has no other meter than 4/4 yet.
const BEATS_IN_BAR: u16 = 4;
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
    pub values: Values,
    /// Where the plugin's outputs about its parameters go.
    pub outputs: output::Sender,
}

/// The output events of a call of the plugin. Those about a parameter for
/// every note go to the main thread, and the others are dropped. One that
/// does not fit is refused, as CLAP lets a host do. It never allocates.
struct Outputs<'a> {
    sender: &'a mut output::Sender,
    /// Whether one was written or lost, so that the main thread is woken.
    any: bool,
}

impl<'a> Outputs<'a> {
    fn new(sender: &'a mut output::Sender) -> Self {
        Self { sender, any: false }
    }

    /// Wakes the main thread if it has something to tell.
    fn wake(self, asked: &Asked) {
        if self.any {
            asked.wake_main();
        }
    }
}

impl OutputEventBuffer for Outputs<'_> {
    fn try_push(&mut self, event: &UnknownEvent) -> Result<(), TryPushError> {
        let Some(output) = output_of(event) else {
            return Ok(());
        };
        self.any = true;
        if self.sender.push(output) {
            Ok(())
        } else {
            Err(TryPushError::new())
        }
    }
}

/// What the main thread may need of an event: the start and the end of a
/// gesture, and a value for every note and channel. It reads no parameter.
fn output_of(event: &UnknownEvent) -> Option<Output> {
    Some(match event.as_core_event()? {
        CoreEventSpace::ParamGestureBegin(begin) => Output::Begin(begin.param_id()?.get()),
        CoreEventSpace::ParamGestureEnd(end) => Output::End(end.param_id()?.get()),
        CoreEventSpace::ParamValue(value) if value.pckn().matches_all() => Output::Value {
            id: value.param_id()?.get(),
            value: value.value(),
            record: !value.header().flags().contains(EventFlags::DONT_RECORD),
        },
        _ => return None,
    })
}

/// The group of values that the main thread sends, as far as it has come. It
/// stays with the exchange, so a restart loses none of it.
pub struct Values {
    receiver: values::Receiver,
    /// Its values, as events at the first frame. There is room for the most
    /// values of a request, so taking them allocates nothing.
    batch: Vec<ParamValueEvent>,
    /// The number of the group, once its end has come.
    end: Option<u64>,
}

impl Values {
    /// Reserves the room for a group, which the audio thread cannot do.
    pub fn new(receiver: values::Receiver) -> Self {
        Self {
            receiver,
            batch: Vec::with_capacity(MAX_ITEMS),
            end: None,
        }
    }

    /// Takes the items that wait, up to the end of the group. If it took
    /// any, it wakes the main thread, which then sends more.
    fn take(&mut self, asked: &Asked) {
        let mut took = false;
        while self.end.is_none()
            && let Some(item) = self.receiver.pop()
        {
            took = true;
            match item {
                // The main thread sends only parameters that the plugin has.
                Item::Value { id, value } => {
                    if let Some(id) = ClapId::from_raw(id) {
                        self.batch.push(parameters::event((id, value)));
                    }
                }
                Item::End { number } => self.end = Some(number),
            }
        }
        if took {
            asked.wake_main();
        }
    }

    /// The values of the group whose end has come.
    fn ready(&self) -> Option<&[ParamValueEvent]> {
        self.end.map(|_| self.batch.as_slice())
    }

    /// Tells the main thread whether the plugin used the group that was
    /// ready, if one was.
    fn answer(&mut self, answer: Answer, asked: &Asked) {
        if let Some(number) = self.end.take() {
            self.receiver.answer(number, answer);
            self.batch.clear();
            asked.wake_main();
        }
    }
}

/// What the plugin takes and gives, as it said while it was inactive.
pub struct Form {
    /// `Clap` or `Midi`.
    pub dialect: NoteDialect,
    pub ports: Layout,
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
        form: Form,
        max_frames: usize,
        asked: Arc<Asked>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stops = stop.clone();
        let mut buffers = Buffers {
            events: EventBuffer::with_capacity(MAX_INPUT),
            ports: PortBuffers::new(&form.ports, max_frames),
        };
        let thread = thread::Builder::new()
            .name("audio".to_owned())
            .spawn(move || {
                become_audio_thread();
                run(processor, exchange, &form, &mut buffers, &asked, &stops)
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
    ports: PortBuffers,
}

fn run(
    processor: StoppedPluginAudioProcessor<Callbacks>,
    mut exchange: Exchange,
    form: &Form,
    buffers: &mut Buffers,
    asked: &Asked,
    stop: &AtomicBool,
) -> Stopped {
    let mut processor = PluginAudioProcessor::from(processor);
    // If it fails, every block fails, which the app reports.
    let _ = processor.start_processing();
    loop {
        while !stop.load(Ordering::Acquire) {
            exchange.values.take(asked);
            match exchange.receiver.receive() {
                Ok(Some(block)) => {
                    if block.before().reset {
                        processor.reset();
                        exchange.keys = 0;
                        exchange.time = 0;
                    }
                    // A group that is whole is set at the block's first frame.
                    let call = Call {
                        events: block.events(),
                        song: block.transport(),
                        before: block.before(),
                        values: exchange.values.ready().unwrap_or_default(),
                        start: 0,
                    };
                    let mut outputs = Outputs::new(&mut exchange.outputs);
                    let processed = process(
                        &mut processor,
                        buffers,
                        form.dialect,
                        &mut exchange.keys,
                        (call, block.frames(), exchange.time),
                        &mut outputs,
                        asked,
                    );
                    exchange.time += block.frames() as u64;
                    block.finish(buffers.ports.main().filter(|_| processed));
                    exchange.done.wake();
                    outputs.wake(asked);
                    let answer = if processed {
                        Answer::Used
                    } else {
                        Answer::Failed
                    };
                    // After the outputs of the block, so that the main thread
                    // tells them before the answer.
                    exchange.values.answer(answer, asked);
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
        // Processing a block flushes the parameters too, but none is there,
        // so a group that is whole is set in a flush. The main thread sends
        // values only to a plugin with parameters.
        let values = exchange.values.ready();
        if (take(&asked.flush) | values.is_some())
            && let Some(params) = form.params
        {
            let mut outputs = Outputs::new(&mut exchange.outputs);
            params.flush_active(
                &mut processor.plugin_handle(),
                &InputEvents::from_buffer(&values.unwrap_or_default()),
                &mut OutputEvents::from_buffer(&mut outputs),
            );
            outputs.wake(asked);
        }
        exchange.values.answer(Answer::Used, asked);
        // The pipe is emptied before the next look for blocks, as
        // `Receiver::receive` requires.
        if !matches!(exchange.sleeper.sleep(), Ok(true)) {
            end_now();
        }
    }
}

/// What is left of a block, from the first frame of the next call of the
/// plugin's process.
#[derive(Clone, Copy)]
struct Call<'a> {
    /// The events from that frame on.
    events: &'a [Event],
    /// The song before the first of them.
    song: Option<Transport>,
    before: Before,
    /// The values to set at its first frame.
    values: &'a [ParamValueEvent],
    start: usize,
}

impl<'a> Call<'a> {
    /// The song of the call, its events, its end, and what is left after it.
    /// A song at its first frame is its own, and it ends before the next one,
    /// which comes first at a later frame, as a checked block has it.
    fn split(mut self, frames: usize) -> (Self, usize, Option<Self>) {
        if let Some((first, rest)) = self.events.split_first()
            && let EventKind::Song(song) = first.kind
            && first.frame as usize == self.start
        {
            self.song = Some(song);
            self.events = rest;
        }
        let is_song = |event: &Event| matches!(event.kind, EventKind::Song(_));
        let length = self.events.iter().position(is_song);
        let (events, later) = self.events.split_at(length.unwrap_or(self.events.len()));
        let end = later.first().map_or(frames, |song| song.frame as usize);
        let next = Call {
            events: later,
            song: self.song,
            // Only the first call stops the notes and sets the values.
            before: Before::default(),
            values: &[],
            start: end,
        };
        let call = Self { events, ..self };
        (call, end, (!later.is_empty()).then_some(next))
    }
}

/// Processes a block of `frames` frames in one call of the plugin's process
/// for each song in it, with the song at the first frame of the call. Returns
/// whether every call succeeded: one that fails fails the block, and so does
/// a change of the ports, since the buffers fit only the ports that were
/// read. After such a change, the blocks fail until the next activation.
fn process(
    processor: &mut PluginAudioProcessor<Callbacks>,
    buffers: &mut Buffers,
    dialect: NoteDialect,
    keys: &mut u128,
    (call, frames, time): (Call<'_>, usize, u64),
    told: &mut Outputs<'_>,
    asked: &Asked,
) -> bool {
    let Ok(processor) = processor.as_started_mut() else {
        return false;
    };
    let mut next = Some(call);
    while let Some(call) = next {
        let (call, end, later) = call.split(frames);
        if asked.ports_changed.load(Ordering::Acquire) {
            return false;
        }
        buffers.events.clear();
        let offset = call.start as u32;
        push_events(
            &mut buffers.events,
            dialect,
            call.before,
            keys,
            offset,
            call.events,
        );
        let song = call.song.map(song);
        let (inputs, mut outputs) = buffers.ports.silent(call.start..end);
        // The values are at the first frame, so they come first.
        let events = (&call.values, &buffers.events);
        let processed = processor.process(
            &inputs,
            &mut outputs,
            &InputEvents::from_buffer(&events),
            &mut OutputEvents::from_buffer(told),
            Some(time + call.start as u64),
            song.as_ref(),
        );
        if processed.is_err() {
            return false;
        }
        next = later;
    }
    true
}

/// What CLAP calls the transport, which was checked, at the first frame of a
/// call. The bar follows from the position that the plugin gets, since that
/// can be rounded up to the next bar.
fn song(transport: Transport) -> TransportEvent {
    let beats = BeatTime::from_float(transport.beats);
    // A valid position is less than 2 to the power of 32, so the bar fits.
    let bar = beats.to_int() / i64::from(BEATS_IN_BAR);
    let mut flags = TransportFlags::from_iter([
        TransportFlags::HAS_TEMPO,
        TransportFlags::HAS_BEATS_TIMELINE,
        TransportFlags::HAS_SECONDS_TIMELINE,
        TransportFlags::HAS_TIME_SIGNATURE,
    ]);
    flags.set(TransportFlags::IS_PLAYING, transport.playing);
    TransportEvent {
        header: EventHeader::new_core(0, EventFlags::empty()),
        flags,
        song_pos_beats: beats,
        song_pos_seconds: SecondsTime::from_float(transport.seconds),
        tempo: transport.tempo,
        tempo_inc: 0.0,
        loop_start_beats: BeatTime::default(),
        loop_end_beats: BeatTime::default(),
        loop_start_seconds: SecondsTime::default(),
        loop_end_seconds: SecondsTime::default(),
        bar_start: BeatTime::from_int(bar * i64::from(BEATS_IN_BAR)),
        bar_number: bar as i32,
        time_signature_numerator: BEATS_IN_BAR,
        time_signature_denominator: 4,
    }
}

/// Adds the events of a call for the plugin, at their frames after `start`.
/// Before them, if the block says so, every key in `keys` gets a note-off for
/// all of its notes. A reset has stopped the notes already and left no key in
/// `keys`.
fn push_events(
    buffer: &mut EventBuffer,
    dialect: NoteDialect,
    before: Before,
    keys: &mut u128,
    start: u32,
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
        let time = event.frame - start;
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
            // A song starts a call of its own.
            EventKind::Song(_) => {}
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
            0,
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
            0,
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
            0,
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
            0,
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
            0,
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
