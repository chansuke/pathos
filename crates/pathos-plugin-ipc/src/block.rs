//! What a block carries, and the check that both processes make of it. The
//! app checks an event before it sends it, and the host checks it again after
//! it has read it from the shared memory, since neither trusts the other.

/// A frame of sound: the left and the right sample.
pub type Frame = [f32; 2];

/// The number of 64-bit words that an event takes in the shared memory.
pub(crate) const EVENT_WORDS: usize = 4;

const NOTE_ON: u8 = 1;
const NOTE_OFF: u8 = 2;
const PARAMETER: u8 = 3;
const SONG: u8 = 4;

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
    /// The song from this frame on, such as after a change of the tempo or a
    /// jump of a loop. The host calls the plugin again from this frame, with
    /// this song at the first frame of the call.
    Song(Transport),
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
                EventKind::Song(song) => song.is_valid(),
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
            } => [head(NOTE_ON, key), u64::from(note), velocity.to_bits(), 0],
            EventKind::NoteOff { note, key } => [head(NOTE_OFF, key), u64::from(note), 0, 0],
            EventKind::Parameter { id, value } => {
                [head(PARAMETER, 0), u64::from(id), value.to_bits(), 0]
            }
            EventKind::Song(song) => {
                let [beats, seconds, tempo, _] = song.to_words();
                [head(SONG, u8::from(song.playing)), beats, seconds, tempo]
            }
        }
    }

    /// The event that the words hold, or `None` if they hold none. The frame
    /// and the values are not checked; see [`is_valid`](Self::is_valid).
    pub(crate) fn from_words([head, first, second, third]: [u64; EVENT_WORDS]) -> Option<Self> {
        let [f0, f1, f2, f3, kind, key, 0, 0] = head.to_le_bytes() else {
            return None;
        };
        let frame = u32::from_le_bytes([f0, f1, f2, f3]);
        if kind == SONG {
            let words = [first, second, third, u64::from(key)];
            let song = Transport::from_words(words)?;
            let kind = EventKind::Song(song);
            return Some(Self { frame, kind });
        }
        // Only a song uses the last word.
        if third != 0 {
            return None;
        }
        let id = u32::try_from(first).ok()?;
        let value = f64::from_bits(second);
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
        Some(Self { frame, kind })
    }
}

/// The number of 64-bit words that a transport takes in the shared memory.
pub(crate) const TRANSPORT_WORDS: usize = 4;

/// Every position is less than this, since CLAP holds one as a signed 64-bit
/// number with 31 bits after the binary point.
const POSITIONS_END: f64 = (1u64 << 32) as f64;

/// The song at a frame of a block. Positions are from 0 and less than 2 to
/// the power of 32.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transport {
    /// The quarter notes since the start of the song.
    pub beats: f64,
    /// The seconds since the start of the song.
    pub seconds: f64,
    /// The quarter notes per minute, which is finite and more than 0. It
    /// holds until the next song in the block.
    pub tempo: f64,
    /// Whether the song plays. A freeze always plays it. Before the song
    /// starts, it stands still at its start.
    pub playing: bool,
}

impl Transport {
    pub fn is_valid(&self) -> bool {
        let positions = 0.0..POSITIONS_END;
        positions.contains(&self.beats)
            && positions.contains(&self.seconds)
            && self.tempo.is_finite()
            && self.tempo > 0.0
    }

    pub(crate) fn to_words(self) -> [u64; TRANSPORT_WORDS] {
        let [beats, seconds, tempo] = [self.beats, self.seconds, self.tempo].map(f64::to_bits);
        [beats, seconds, tempo, u64::from(self.playing)]
    }

    /// The transport that the words hold, or `None` if the last word is
    /// neither 0 nor 1. The numbers are not checked; see
    /// [`is_valid`](Self::is_valid).
    pub(crate) fn from_words(
        [beats, seconds, tempo, playing]: [u64; TRANSPORT_WORDS],
    ) -> Option<Self> {
        let playing = match playing {
            0 => false,
            1 => true,
            _ => return None,
        };
        let [beats, seconds, tempo] = [beats, seconds, tempo].map(f64::from_bits);
        Some(Self {
            beats,
            seconds,
            tempo,
            playing,
        })
    }
}

fn is_note(note: u32, key: u8) -> bool {
    i32::try_from(note).is_ok() && key <= LAST_KEY
}

/// Whether every event can be in a block of `frames` frames and the events
/// are in the order of their frames, as CLAP requires. A song comes first at
/// its frame, so that the events at the frame go to the call that it starts,
/// and a frame has at most one.
pub fn are_valid(events: &[Event], frames: u32) -> bool {
    events.iter().all(|event| event.is_valid(frames))
        && events.is_sorted_by_key(|event| event.frame)
        && events.windows(2).all(|pair| {
            !matches!(pair[1].kind, EventKind::Song(_)) || pair[0].frame < pair[1].frame
        })
}

#[cfg(all(test, not(loom)))]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const PLAYS: Transport = Transport {
        beats: 1.5,
        seconds: 0.75,
        tempo: 120.0,
        playing: true,
    };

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
            EventKind::Song(PLAYS),
            EventKind::Song(Transport {
                playing: false,
                ..PLAYS
            }),
        ] {
            let event = at(0x0102_0304, kind);
            assert_eq!(Event::from_words(event.to_words()), Some(event));
        }
    }

    #[test]
    fn words_that_hold_no_event_are_refused() {
        let [head, id, value, last] = at(1, note_on(2, 60, 1.0)).to_words();
        assert_eq!(last, 0);
        assert_eq!(Event::from_words([0, id, value, 0]), None, "kind 0");
        assert_eq!(Event::from_words([5 << 32, id, value, 0]), None, "kind 5");
        assert_eq!(Event::from_words([head | 1 << 48, id, value, 0]), None);
        assert_eq!(Event::from_words([head | 1 << 56, id, value, 0]), None);
        assert_eq!(
            Event::from_words([head, 1 << 32, value, 0]),
            None,
            "a long id"
        );
        assert_eq!(Event::from_words([head, id, value, 1]), None, "a last word");
        let [head, beats, seconds, tempo] = at(1, EventKind::Song(PLAYS)).to_words();
        assert_eq!(head >> 40 & 0xff, 1, "playing");
        let song = |head| Event::from_words([head, beats, seconds, tempo]);
        assert!(song(head).is_some());
        assert!(song(head & !(1 << 40)).is_some(), "stopped");
        assert_eq!(song(head | 2 << 40), None, "neither playing nor stopped");
        assert_eq!(song(head | 1 << 48), None);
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
        assert!(at(63, EventKind::Song(PLAYS)).is_valid(64));
        assert!(!at(64, EventKind::Song(PLAYS)).is_valid(64));
        let bad = Transport {
            tempo: 0.0,
            ..PLAYS
        };
        assert!(!at(0, EventKind::Song(bad)).is_valid(64));
    }

    #[test]
    fn a_transport_is_valid_only_in_its_ranges() {
        // Not the constant, so that this checks it: 2 to the power of 32.
        let end = 4_294_967_296f64;
        for (position, valid) in [
            (0.0, true),
            (end.next_down(), true),
            (end, false),
            (0f64.next_down(), false),
            (f64::NAN, false),
            (f64::INFINITY, false),
        ] {
            let beats = Transport {
                beats: position,
                ..PLAYS
            };
            let seconds = Transport {
                seconds: position,
                ..PLAYS
            };
            assert_eq!(beats.is_valid(), valid, "{beats:?}");
            assert_eq!(seconds.is_valid(), valid, "{seconds:?}");
        }
        for (tempo, valid) in [
            (0f64.next_up(), true),
            (f64::MAX, true),
            (0.0, false),
            (-120.0, false),
            (f64::NAN, false),
            (f64::INFINITY, false),
        ] {
            assert_eq!(Transport { tempo, ..PLAYS }.is_valid(), valid, "{tempo}");
        }
    }

    /// The bits of any number, or of one near the end of the positions.
    fn bits() -> impl Strategy<Value = u64> {
        prop_oneof![any::<u64>(), (0.0..1e10f64).prop_map(f64::to_bits)]
    }

    proptest! {
        #[test]
        fn words_hold_every_transport(
            numbers: [u64; 3],
            playing in prop_oneof![0..2u64, any::<u64>()],
        ) {
            let [beats, seconds, tempo] = numbers;
            let words = [beats, seconds, tempo, playing];
            let song = Transport::from_words(words);
            prop_assert_eq!(song.is_some(), playing < 2);
            if let Some(song) = song {
                prop_assert_eq!(song.to_words(), words);
                prop_assert_eq!(song.playing, playing == 1);
            }
        }

        #[test]
        fn a_valid_transport_has_only_finite_numbers_in_the_range_of_clap(
            [beats, seconds, tempo] in [bits(), bits(), bits()],
            playing: bool,
        ) {
            let words = [beats, seconds, tempo, u64::from(playing)];
            let song = Transport::from_words(words).unwrap();
            let fits = |position: f64| {
                let fixed = (position * (1u64 << 31) as f64).round();
                position >= 0.0 && fixed < i64::MAX as f64
            };
            let valid = fits(song.beats) && fits(song.seconds)
                && song.tempo > 0.0 && song.tempo < f64::INFINITY;
            prop_assert_eq!(song.is_valid(), valid);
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

    #[test]
    fn a_song_comes_first_at_its_frame_and_alone() {
        let song = |frame| at(frame, EventKind::Song(PLAYS));
        let note = |frame| at(frame, note_on(0, 60, 1.0));
        assert!(are_valid(&[song(0)], 1));
        assert!(are_valid(&[song(0), note(0), song(1), note(1)], 2));
        assert!(are_valid(&[note(0), song(1), song(2)], 3));
        assert!(!are_valid(&[note(1), song(1)], 2), "after a note");
        assert!(!are_valid(&[song(1), song(1)], 2), "twice");
        assert!(!are_valid(&[song(2), song(1)], 3), "out of order");
    }
}
