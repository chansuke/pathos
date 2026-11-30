//! One track of a score, and how its notes drive its device (ADR 38).

use pathos_core::MAX_PITCH;
use pathos_dsp::{Device, DeviceEvent, Frame, Triangle, Voices};

/// A note of a track, which sounds from frame `on` up to `off`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Note {
    pub(crate) on: u128,
    pub(crate) off: u128,
    pub(crate) pitch: u8,
    pub(crate) velocity: u8,
}

/// The notes of a track and the device that plays them.
#[derive(Clone, Debug)]
pub(crate) struct Track<D = Triangle> {
    pub(crate) instrument: D,
    /// In the order of their note-ons, which is the order in which the
    /// instrument adds them up.
    pub(crate) notes: Vec<Note>,
}

/// What a track keeps from one frame to the next.
#[derive(Clone, Debug)]
pub(crate) struct TrackState<S = Voices> {
    instrument: S,
    /// The notes that sound: their note-on was sent and their note-off was
    /// not. Notes of one pitch on one track never overlap, so there is at
    /// most one of each pitch.
    sounding: Vec<Note>,
    /// The frame after the last one rendered.
    next: u128,
}

impl<D: Device> Track<D> {
    pub(crate) fn new_state(&self) -> TrackState<D::State> {
        TrackState {
            instrument: self.instrument.new_state(),
            sounding: Vec::with_capacity(usize::from(MAX_PITCH) + 1),
            next: 0,
        }
    }

    pub(crate) fn reset(&self, state: &mut TrackState<D::State>) {
        self.instrument.reset(&mut state.instrument);
        state.sounding.clear();
    }

    /// Sends the note-off of each note that sounds.
    fn release(&self, state: &mut TrackState<D::State>) {
        self.stop_notes(state, u128::MAX);
    }

    /// Sends the note-offs up to `frame`, which take effect on the next frame
    /// to be processed.
    fn stop_notes(&self, state: &mut TrackState<D::State>, frame: u128) {
        let stopped = state.sounding.iter().filter(|note| note.off <= frame);
        let offs = stopped.map(|note| DeviceEvent::NoteOff { pitch: note.pitch });
        self.instrument
            .process(&mut state.instrument, offs, &mut []);
        state.sounding.retain(|note| note.off > frame);
    }

    /// Adds the frames from `frame` on to `out`. It cuts them where notes
    /// start and stop, so that each event falls on the first frame of a run.
    /// When `frame` does not follow the last one rendered, as at the end of a
    /// loop, it first releases the notes that sound: their note-offs lie on
    /// frames that may never come, and their pitches may start again.
    pub(crate) fn add(
        &self,
        state: &mut TrackState<D::State>,
        mut frame: u128,
        mut out: &mut [Frame],
    ) {
        if frame != state.next {
            self.release(state);
        }
        let mut notes = &self.notes[self.notes.partition_point(|note| note.on < frame)..];
        while !out.is_empty() {
            // The note-offs come first, so that a note may start where
            // another of its pitch stops.
            self.stop_notes(state, frame);
            let (starting, later) = notes.split_at(notes.partition_point(|note| note.on <= frame));
            notes = later;
            state.sounding.extend_from_slice(starting);
            let stops = state.sounding.iter().map(|note| note.off);
            let next = stops.chain(later.first().map(|note| note.on)).min();
            // At least one frame, so that the loop always ends.
            let count = next
                .and_then(|next| usize::try_from(next.saturating_sub(frame)).ok())
                .map_or(out.len(), |count| count.clamp(1, out.len()));
            let (run, rest) = out.split_at_mut(count);
            let ons = starting.iter().map(Note::on_event);
            self.instrument.process(&mut state.instrument, ons, run);
            out = rest;
            frame += count as u128;
        }
        state.next = frame;
    }
}

impl Note {
    fn on_event(&self) -> DeviceEvent {
        DeviceEvent::NoteOn {
            pitch: self.pitch,
            velocity: self.velocity,
            // A length that does not fit is longer than any playback.
            length: u64::try_from(self.off - self.on).unwrap_or(u64::MAX),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device that records each event with its frame, counted from its last
    /// reset.
    struct Recorder;

    #[derive(Default)]
    struct Recorded {
        frame: usize,
        events: Vec<(usize, DeviceEvent)>,
    }

    impl Device for Recorder {
        type State = Recorded;

        fn new_state(&self) -> Recorded {
            Recorded::default()
        }

        fn reset(&self, state: &mut Recorded) {
            *state = Recorded::default();
        }

        fn process(
            &self,
            state: &mut Recorded,
            events: impl Iterator<Item = DeviceEvent>,
            out: &mut [Frame],
        ) {
            let frame = state.frame;
            state.events.extend(events.map(|event| (frame, event)));
            state.frame += out.len();
        }
    }

    fn track() -> Track<Recorder> {
        let notes = [(0, 100, 60), (100, 250, 60), (100, 900, 64), (400, 500, 60)];
        Track {
            instrument: Recorder,
            notes: notes
                .map(|(on, off, pitch)| Note {
                    on,
                    off,
                    pitch,
                    velocity: 90,
                })
                .to_vec(),
        }
    }

    fn on(pitch: u8, length: u64) -> DeviceEvent {
        DeviceEvent::NoteOn {
            pitch,
            velocity: 90,
            length,
        }
    }

    fn off(pitch: u8) -> DeviceEvent {
        DeviceEvent::NoteOff { pitch }
    }

    /// Each event falls on its frame, also where a block starts, and on one
    /// frame the note-offs come first.
    #[test]
    fn events_fall_on_their_frames_in_blocks_of_any_size() {
        let track = track();
        for block in [1, 7, 50, 100, 1000] {
            let mut state = track.new_state();
            for start in (0..1000).step_by(block) {
                let mut out = vec![[0.0; 2]; block.min(1000 - start)];
                track.add(&mut state, start as u128, &mut out);
            }
            let expected = [
                (0, on(60, 100)),
                (100, off(60)),
                (100, on(60, 150)),
                (100, on(64, 800)),
                (250, off(60)),
                (400, on(60, 100)),
                (500, off(60)),
                (900, off(64)),
            ];
            assert_eq!(state.instrument.events, expected, "blocks of {block}");
            assert_eq!(state.instrument.frame, 1000);
        }
    }

    /// A frame that does not follow the last one rendered sends the note-off
    /// of each note that sounds, once, before the notes that start there.
    #[test]
    fn a_jump_releases_the_notes_that_sound() {
        let track = track();
        let mut state = track.new_state();
        track.add(&mut state, 0, &mut [[0.0; 2]; 200]);
        state.instrument.events.clear();
        track.add(&mut state, 700, &mut []);
        track.add(&mut state, 50, &mut [[0.0; 2]; 60]);
        assert_eq!(
            state.instrument.events,
            [
                (200, off(60)),
                (200, off(64)),
                (250, on(60, 150)),
                (250, on(64, 800)),
            ]
        );
    }

    /// A reset forgets the notes that sound: their note-offs do not come.
    #[test]
    fn a_reset_forgets_the_notes_that_sound() {
        let track = track();
        let mut state = track.new_state();
        track.add(&mut state, 0, &mut [[0.0; 2]; 300]);
        track.reset(&mut state);
        track.add(&mut state, 300, &mut [[0.0; 2]; 700]);
        assert_eq!(
            state.instrument.events,
            [(100, on(60, 100)), (200, off(60))]
        );
    }
}
