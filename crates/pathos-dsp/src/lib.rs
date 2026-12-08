//! The devices that make and process sound (ADR 38), and the conversion of
//! audio to another sample rate (ADR 40).
//!
//! The arithmetic uses only addition, subtraction, multiplication, division,
//! comparison, the absolute value and conversions of `f32` and `f64`, which
//! IEEE 754 and Rust define exactly, and no function of the platform's math
//! library. The samples are therefore the same bit for bit on every platform
//! (ADR 15).

mod resample;
mod triangle;

pub use resample::{MAX_RATIO, ResampleError, resample};
pub use triangle::{FREQUENCIES, MAX_VOICES, Tone, Triangle, Voices};

/// One sample of the left and of the right channel (ADR 21).
pub type Frame = [f32; 2];

/// What a device is told on the first frame of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    /// A note of `length` frames starts. A note-off comes before the next
    /// note-on of the same pitch.
    NoteOn {
        pitch: u8,
        velocity: u8,
        length: u64,
    },
    /// The note of `pitch` stops, at the end of its length or before it.
    NoteOff { pitch: u8 },
}

/// A device. Its value holds its parameters, which do not change while it
/// processes; what it keeps from one frame to the next is its state. It
/// advances frame by frame, and nothing it computes depends on the length of
/// a run, so a render does not depend on how it is cut into runs.
///
/// Only [`new_state`](Self::new_state) allocates. The other methods run on
/// the audio thread, so they do not allocate, free, wait or panic.
pub trait Device {
    type State;

    /// A reset state, with all the memory the device can need.
    fn new_state(&self) -> Self::State;

    /// Makes `state` the same as a new one.
    fn reset(&self, state: &mut Self::State);

    /// Takes `events`, in order, and adds the next `out.len()` frames to
    /// `out`. The events fall on the first of these frames, or with an empty
    /// `out` on the first frame of the next run.
    fn process(
        &self,
        state: &mut Self::State,
        events: impl Iterator<Item = DeviceEvent>,
        out: &mut [Frame],
    );
}
