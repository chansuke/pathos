//! The built-in instrument (ADR 15): a triangle wave for each note. The JSFX
//! instrument of the comparison with REAPER copies its formula (ADR 33).

use std::num::NonZeroU32;

use crate::{Device, DeviceEvent, Frame};

/// The frequency of each MIDI pitch in hertz, in equal temperament with A4
/// (pitch 69) at 440 Hz. The JSFX copy of the instrument takes them from here
/// (ADR 33).
pub const FREQUENCIES: [f32; 128] = frequencies();

const fn frequencies() -> [f32; 128] {
    // 2^(1/12), rounded to the nearest f32.
    const SEMITONE: f32 = 1.059_463_1;
    let mut table = [0.0; 128];
    table[69] = 440.0;
    let mut pitch = 70;
    while pitch < 128 {
        table[pitch] = table[pitch - 1] * SEMITONE;
        pitch += 1;
    }
    let mut pitch = 69;
    while pitch > 0 {
        table[pitch - 1] = table[pitch] / SEMITONE;
        pitch -= 1;
    }
    table
}

/// The most voices a [`Triangle`] sounds at once. At most one voice of each
/// of the 128 pitches is not released, so a full store holds released ones.
pub const MAX_VOICES: usize = 256;

/// A triangle wave of a fixed length. Its level rises over its first 5 ms and
/// falls over its last 5 ms, so that it starts and stops without a click.
#[derive(Clone, Copy, Debug)]
pub struct Tone {
    /// The fraction of a cycle the tone advances each frame.
    step: f64,
    /// The frames over which the tone fades in and out.
    ramp: u64,
    /// The frames since the tone started.
    elapsed: u64,
    /// The frames from the start of the tone to its end.
    length: u64,
}

impl Tone {
    /// A tone of `length` frames that has sounded for `elapsed` of them.
    pub fn new(frequency: f32, rate: NonZeroU32, elapsed: u64, length: u64) -> Self {
        let cycles = f64::from(frequency) / f64::from(rate.get());
        Self {
            // Only the fraction matters.
            step: cycles - (cycles as u64) as f64,
            ramp: u64::from((rate.get() / 200).max(1)),
            elapsed,
            length,
        }
    }

    /// Ends the tone one fade from now, unless it ends sooner.
    fn release(&mut self) {
        self.length = self.length.min(self.elapsed.saturating_add(self.ramp));
    }

    fn has_ended(&self) -> bool {
        self.elapsed >= self.length
    }

    /// Adds the next frames of the tone at `levels` to `out`, up to the end
    /// of either.
    pub fn add(&mut self, levels: Frame, out: &mut [Frame]) {
        let left = self.length.saturating_sub(self.elapsed);
        let count = usize::try_from(left).map_or(out.len(), |left| left.min(out.len()));
        for frame in &mut out[..count] {
            let wave = self.sample(levels);
            frame[0] += wave[0];
            frame[1] += wave[1];
            self.elapsed += 1;
        }
    }

    fn sample(&self, levels: Frame) -> Frame {
        let ramp = self.ramp as f32;
        let envelope = ((self.elapsed + 1) as f32 / ramp)
            .min((self.length - self.elapsed) as f32 / ramp)
            .min(1.0);
        // The phase is computed from the elapsed frames, not accumulated, so
        // that no error builds up. f64 keeps it exact enough for notes of
        // hours.
        let cycles = self.elapsed as f64 * self.step;
        let phase = (cycles - (cycles as u64) as f64) as f32;
        let triangle = 4.0 * (phase - 0.5).abs() - 1.0;
        levels.map(|level| level * envelope * triangle)
    }
}

/// The triangle instrument. It reads its gains while it processes, so a
/// change of them is heard on the notes that sound.
#[derive(Clone, Debug)]
pub struct Triangle {
    pub rate: NonZeroU32,
    /// The gains of the track in the left and the right channel.
    pub gains: Frame,
    /// The gain of the master (ADR 24).
    pub master: f32,
}

/// The state of a [`Triangle`]: its voices, in the order of their note-ons,
/// which fixes the order in which they are added up and so the bits of each
/// sample.
#[derive(Clone, Debug)]
pub struct Voices(Vec<Voice>);

#[derive(Clone, Copy, Debug)]
struct Voice {
    pitch: u8,
    /// The level of its velocity.
    level: f32,
    /// Whether its note-off has come.
    released: bool,
    tone: Tone,
}

impl Voices {
    /// Adds `voice` as the newest. When the store is full, it drops the
    /// oldest released voice to make room.
    fn start(&mut self, voice: Voice) {
        if self.0.len() >= MAX_VOICES {
            let oldest = self.0.iter().position(|voice| voice.released);
            self.0.remove(oldest.unwrap_or(0));
        }
        self.0.push(voice);
    }

    /// Releases the voice of `pitch` that is not released yet, if any.
    fn release(&mut self, pitch: u8) {
        let voice = self
            .0
            .iter_mut()
            .find(|voice| voice.pitch == pitch && !voice.released);
        if let Some(voice) = voice {
            voice.released = true;
            voice.tone.release();
        }
    }
}

impl Device for Triangle {
    type State = Voices;

    fn new_state(&self) -> Voices {
        Voices(Vec::with_capacity(MAX_VOICES))
    }

    fn reset(&self, voices: &mut Voices) {
        voices.0.clear();
    }

    /// A note-on of a pitch above 127 does not sound.
    fn process(
        &self,
        voices: &mut Voices,
        events: impl Iterator<Item = DeviceEvent>,
        out: &mut [Frame],
    ) {
        for event in events {
            match event {
                DeviceEvent::NoteOn {
                    pitch,
                    velocity,
                    length,
                } => {
                    if let Some(&frequency) = FREQUENCIES.get(usize::from(pitch)) {
                        voices.start(Voice {
                            pitch,
                            level: f32::from(velocity) / 127.0,
                            released: false,
                            tone: Tone::new(frequency, self.rate, 0, length),
                        });
                    }
                }
                DeviceEvent::NoteOff { pitch } => voices.release(pitch),
            }
        }
        for voice in &mut voices.0 {
            let levels = self.gains.map(|gain| voice.level * gain * self.master);
            voice.tone.add(levels, out);
        }
        voices.0.retain(|voice| !voice.tone.has_ended());
    }
}
