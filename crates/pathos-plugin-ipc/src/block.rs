//! What a block carries, and the check that both processes make of it. The
//! app checks an event before it sends it, and the host checks it again after
//! it has read it from the shared memory, since neither trusts the other.

/// A frame of sound: the left and the right sample.
pub type Frame = [f32; 2];

/// The number of 64-bit words that an event takes in the shared memory.
pub(crate) const EVENT_WORDS: usize = 3;

const NOTE_ON: u8 = 1;
const NOTE_OFF: u8 = 2;
const PARAMETER: u8 = 3;

/// The largest key of a note.
const LAST_KEY: u8 = 127;

/// Something that happens at the start of a frame of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Event {
    /// The frame, counted from the start of the block.
    pub frame: u32,
    pub kind: EventKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EventKind {
    /// `note` tells notes on the same key apart and is at most `i32::MAX`, as
    /// CLAP requires. `key` is at most 127, and `velocity` is from 0 to 1.
    NoteOn { note: u32, key: u8, velocity: f64 },
    /// Ends the note that started with the same `note` and `key`.
    NoteOff { note: u32, key: u8 },
    /// Sets the parameter `id` to `value`, in the plugin's own unit.
    Parameter { id: u32, value: f64 },
}

impl Event {
    /// Whether the event can be in a block of `frames` frames.
    pub fn is_valid(&self, frames: u32) -> bool {
        self.frame < frames
            && match self.kind {
                EventKind::NoteOn {
                    note,
                    key,
                    velocity,
                } => is_note(note, key) && (0.0..=1.0).contains(&velocity),
                EventKind::NoteOff { note, key } => is_note(note, key),
                EventKind::Parameter { value, .. } => value.is_finite(),
            }
    }

    pub(crate) fn to_words(self) -> [u64; EVENT_WORDS] {
        let [f0, f1, f2, f3] = self.frame.to_le_bytes();
        let head = |kind, key| u64::from_le_bytes([f0, f1, f2, f3, kind, key, 0, 0]);
        match self.kind {
            EventKind::NoteOn {
                note,
                key,
                velocity,
            } => [head(NOTE_ON, key), u64::from(note), velocity.to_bits()],
            EventKind::NoteOff { note, key } => [head(NOTE_OFF, key), u64::from(note), 0],
            EventKind::Parameter { id, value } => {
                [head(PARAMETER, 0), u64::from(id), value.to_bits()]
            }
        }
    }

    /// The event that the words hold, or `None` if they hold none. The frame
    /// and the values are not checked; see [`is_valid`](Self::is_valid).
    pub(crate) fn from_words([head, id, value]: [u64; EVENT_WORDS]) -> Option<Self> {
        let [f0, f1, f2, f3, kind, key, 0, 0] = head.to_le_bytes() else {
            return None;
        };
        let id = u32::try_from(id).ok()?;
        let value = f64::from_bits(value);
        let kind = match kind {
            NOTE_ON => EventKind::NoteOn {
                note: id,
                key,
                velocity: value,
            },
            NOTE_OFF => EventKind::NoteOff { note: id, key },
            PARAMETER => EventKind::Parameter { id, value },
            _ => return None,
        };
        Some(Self {
            frame: u32::from_le_bytes([f0, f1, f2, f3]),
            kind,
        })
    }
}

fn is_note(note: u32, key: u8) -> bool {
    i32::try_from(note).is_ok() && key <= LAST_KEY
}

/// Whether every event can be in a block of `frames` frames and the events
/// are in the order of their frames, as CLAP requires.
pub fn are_valid(events: &[Event], frames: u32) -> bool {
    events.iter().all(|event| event.is_valid(frames))
        && events.is_sorted_by_key(|event| event.frame)
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn note_on(note: u32, key: u8, velocity: f64) -> EventKind {
        EventKind::NoteOn {
            note,
            key,
            velocity,
        }
    }

    fn at(frame: u32, kind: EventKind) -> Event {
        Event { frame, kind }
    }

    #[test]
    fn words_hold_every_kind_of_event() {
        for kind in [
            note_on(i32::MAX as u32, 127, 0.3),
            EventKind::NoteOff { note: 7, key: 60 },
            EventKind::Parameter {
                id: u32::MAX - 1,
                value: -2.5,
            },
        ] {
            let event = at(0x0102_0304, kind);
            assert_eq!(Event::from_words(event.to_words()), Some(event));
        }
    }

    #[test]
    fn words_that_hold_no_event_are_refused() {
        let [head, id, value] = at(1, note_on(2, 60, 1.0)).to_words();
        assert_eq!(Event::from_words([0, id, value]), None, "kind 0");
        assert_eq!(Event::from_words([4 << 32, id, value]), None, "kind 4");
        assert_eq!(Event::from_words([head | 1 << 48, id, value]), None);
        assert_eq!(Event::from_words([head | 1 << 56, id, value]), None);
        assert_eq!(Event::from_words([head, 1 << 32, value]), None, "a long id");
    }

    #[test]
    fn an_event_is_valid_only_inside_its_block_and_its_ranges() {
        assert!(at(63, note_on(0, 0, 0.0)).is_valid(64));
        assert!(at(0, note_on(i32::MAX as u32, 127, 1.0)).is_valid(64));
        assert!(!at(64, note_on(0, 60, 1.0)).is_valid(64));
        assert!(!at(0, note_on(0, 128, 1.0)).is_valid(64));
        assert!(!at(0, note_on(i32::MAX as u32 + 1, 60, 1.0)).is_valid(64));
        for velocity in [-0.1, 1.1, f64::NAN] {
            assert!(!at(0, note_on(0, 60, velocity)).is_valid(64));
        }
        assert!(!at(0, EventKind::NoteOff { note: 0, key: 128 }).is_valid(64));
        for (value, valid) in [(1e9, true), (f64::INFINITY, false), (f64::NAN, false)] {
            let event = at(0, EventKind::Parameter { id: 1, value });
            assert_eq!(event.is_valid(64), valid, "{value}");
        }
    }

    #[test]
    fn events_are_valid_only_in_the_order_of_their_frames() {
        let first = at(1, note_on(0, 60, 1.0));
        let second = at(2, EventKind::NoteOff { note: 0, key: 60 });
        assert!(are_valid(&[], 1));
        assert!(are_valid(&[first, first, second], 3));
        assert!(!are_valid(&[second, first], 3));
        assert!(!are_valid(&[first, second], 2));
    }
}
