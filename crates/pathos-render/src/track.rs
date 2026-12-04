//! One track of a score, and how its notes drive its device (ADR 38) or its
//! frozen audio plays (ADR 41).

use std::sync::Arc;

use pathos_core::MAX_PITCH;
use pathos_dsp::{Device, DeviceEvent, Frame, Triangle, Voices};

use crate::audio::Audio;

/// A note of a track, which sounds from frame `on` up to `off`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Note {
    pub(crate) on: u128,
    pub(crate) off: u128,
    pub(crate) pitch: u8,
    pub(crate) velocity: u8,
}

/// The audio that a frozen track plays from frame 0 of the song on. A sample
/// follows from its frame alone, so it needs no state.
#[derive(Clone, Debug)]
pub(crate) struct Frozen {
    /// At the rate of the score. Only dropping the score lets go of it, which
    /// the audio thread never does (ADR 18).
    pub(crate) audio: Arc<Audio>,
    /// The gains of the track and the master in the left and the right
    /// channel.
    pub(crate) levels: Frame,
    /// A track that is not heard keeps its audio, so that hearing it again
    /// does not load and convert it.
    pub(crate) heard: bool,
}

/// The notes of a track and the device that plays them, or the audio of a
/// frozen track. Only [`new_state`](Self::new_state) allocates, so the audio
/// thread can call the other methods. A later score may render its version of
/// the track with the same state (ADR 39).
#[derive(Clone, Debug)]
pub struct Track<D = Triangle> {
    pub(crate) instrument: D,
    /// In the order of their note-ons and then their pitches, which is the
    /// order in which the instrument adds them up. A track with a plugin has
    /// none, so those that sounded before it had one are released.
    pub(crate) notes: Vec<Note>,
    pub(crate) frozen: Option<Frozen>,
}

/// What a track keeps from one frame to the next: the state of its device
/// and the notes that sound.
#[derive(Clone, Debug)]
pub struct TrackState<S = Voices> {
    instrument: S,
    /// The notes that sound: their note-on was sent and their note-off was
    /// not. Notes of one pitch on one track never overlap, so there is at
    /// most one of each pitch.
    sounding: Vec<Note>,
    /// The frame after the last one rendered.
    next: u128,
}

impl<D: Device> Track<D> {
    /// A reset state, with all the memory that rendering the track needs.
    pub fn new_state(&self) -> TrackState<D::State> {
        TrackState {
            instrument: self.instrument.new_state(),
            sounding: Vec::with_capacity(usize::from(MAX_PITCH) + 1),
            next: 0,
        }
    }

    /// Resets the device, as at a seek, and forgets the notes that sound.
    pub fn reset(&self, state: &mut TrackState<D::State>) {
        self.instrument.reset(&mut state.instrument);
        state.sounding.clear();
    }

    /// Sends the note-off of each note that sounds.
    fn release(&self, state: &mut TrackState<D::State>) {
        self.stop_notes(state, |_| true);
    }

    /// Releases the notes that sound but are not notes of this track: after
    /// an edit, their note-offs lie on frames that may never come. A note
    /// stays if this track has one of its pitch that starts and stops on its
    /// frames. Its velocity may differ: it is heard from the next note-on.
    pub fn release_missing(&self, state: &mut TrackState<D::State>) {
        // At most one note of a pitch starts on a frame.
        let has = |sounding: &Note| {
            self.notes
                .binary_search_by_key(&sounding.start(), Note::start)
                .is_ok_and(|index| self.notes[index].off == sounding.off)
        };
        self.stop_notes(state, |note| !has(note));
    }

    /// Sends the note-offs of the notes that sound and that `stops` picks,
    /// which take effect on the next frame to be processed, and forgets them.
    fn stop_notes(&self, state: &mut TrackState<D::State>, stops: impl Fn(&Note) -> bool) {
        let stopped = state.sounding.iter().filter(|note| stops(note));
        let offs = stopped.map(|note| DeviceEvent::NoteOff { pitch: note.pitch });
        self.instrument
            .process(&mut state.instrument, offs, &mut []);
        state.sounding.retain(|note| !stops(note));
    }

    /// Adds the frames from `start` on to `out`: first those of the notes,
    /// then those of the frozen audio.
    ///
    /// When `start` does not follow the last one rendered, as at the end of a
    /// loop, it first releases the notes that sound: their note-offs lie on
    /// frames that may never come, and their pitches may start again.
    pub fn add(&self, state: &mut TrackState<D::State>, start: u64, out: &mut [Frame]) {
        self.add_notes(state, start, out);
        if let Some(Frozen {
            audio,
            levels,
            heard: true,
        }) = &self.frozen
        {
            audio.add(*levels, start, out);
        }
    }

    /// Cuts `out` where notes start and stop, so that each event falls on the
    /// first frame of a run.
    fn add_notes(&self, state: &mut TrackState<D::State>, start: u64, mut out: &mut [Frame]) {
        let mut frame = u128::from(start);
        if frame != state.next {
            self.release(state);
        }
        let mut notes = &self.notes[self.notes.partition_point(|note| note.on < frame)..];
        while !out.is_empty() {
            // The note-offs come first, so that a note may start where
            // another of its pitch stops.
            self.stop_notes(state, |note| note.off <= frame);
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
    /// The key that the notes of a track are in the order of.
    fn start(&self) -> (u128, u8) {
        (self.on, self.pitch)
    }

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
        track_of(&[(0, 100, 60), (100, 250, 60), (100, 900, 64), (400, 500, 60)])
    }

    /// A track with notes of `on`, `off` and `pitch`.
    fn track_of(notes: &[(u128, u128, u8)]) -> Track<Recorder> {
        Track {
            instrument: Recorder,
            notes: notes
                .iter()
                .map(|&(on, off, pitch)| Note {
                    on,
                    off,
                    pitch,
                    velocity: 90,
                })
                .collect(),
            frozen: None,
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
                track.add(&mut state, start as u64, &mut out);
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

    /// A new version of the track releases each note that sounds and that it
    /// does not have on the same frames, once. The others go on up to their
    /// note-offs, whatever their velocity is now.
    #[test]
    fn a_new_version_releases_the_notes_it_does_not_have() {
        let before = track_of(&[
            (0, 500, 60),
            (0, 500, 61),
            (0, 500, 62),
            (10, 500, 63),
            (10, 500, 64),
            (10, 500, 65),
        ]);
        // 60, 63 and 65 stay. 61 moved, 62 is shorter and 64 is gone, though
        // it starts again later.
        let mut after = track_of(&[
            (0, 500, 60),
            (0, 300, 62),
            (9, 500, 61),
            (10, 500, 63),
            (10, 500, 65),
            (250, 500, 64),
        ]);
        after.notes[0].velocity = 1;
        let mut state = before.new_state();
        before.add(&mut state, 0, &mut [[0.0; 2]; 200]);
        state.instrument.events.clear();
        after.release_missing(&mut state);
        after.release_missing(&mut state);
        after.add(&mut state, 200, &mut [[0.0; 2]; 400]);
        assert_eq!(
            state.instrument.events,
            [
                (200, off(61)),
                (200, off(62)),
                (200, off(64)),
                (250, on(64, 250)),
                (500, off(60)),
                (500, off(63)),
                (500, off(65)),
                (500, off(64)),
            ]
        );
    }
}
