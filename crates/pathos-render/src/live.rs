//! What the plugin of a track that is not frozen plays (ADR 41): the notes
//! of the model's schedule, whatever the mixer, and a device that lists
//! them for the plugin instead of sounding. The track sends them with the
//! same rules as it sends notes to an instrument.

use std::borrow::Cow;
use std::num::NonZeroU32;

use pathos_core::{Command, EditError, Project};
use pathos_dsp::{Device, DeviceEvent, Frame};

use crate::notes_of;
use crate::track::{Note, Track};

/// The most events that a list keeps: one more than a block to a plugin can
/// have, so that a list that is too long is known without allocating.
pub const LISTED_EVENTS: usize = 1025;

/// The plugin of a track that is not frozen: the notes that it plays, also
/// while the track is not heard, and the levels at which it is heard.
#[derive(Clone, Debug)]
pub struct Live {
    pub track: Track<EventList>,
    /// The gains of the track and the master in the left and the right
    /// channel.
    pub levels: Frame,
    pub heard: bool,
}

/// A device that makes no sound and lists the events that it takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventList;

/// The events that an [`EventList`] took since it was cleared, each with its
/// frame from then.
#[derive(Clone, Debug)]
pub struct Listed {
    pub(crate) frame: usize,
    pub(crate) events: Vec<(usize, DeviceEvent)>,
    /// Whether an event was left out, since the list was full.
    pub(crate) full: bool,
}

impl Listed {
    pub fn events(&self) -> &[(usize, DeviceEvent)] {
        &self.events
    }

    /// Whether events were left out, since there were more than
    /// [`LISTED_EVENTS`].
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Forgets the events and counts the frames from 0 again, as at the
    /// start of a block. The notes that sound stay as they are.
    pub fn clear(&mut self) {
        self.frame = 0;
        self.events.clear();
        self.full = false;
    }
}

impl Device for EventList {
    type State = Listed;

    fn new_state(&self) -> Listed {
        Listed {
            frame: 0,
            events: Vec::with_capacity(LISTED_EVENTS),
            full: false,
        }
    }

    fn reset(&self, state: &mut Listed) {
        state.clear();
    }

    fn process(
        &self,
        state: &mut Listed,
        events: impl Iterator<Item = DeviceEvent>,
        out: &mut [Frame],
    ) {
        for event in events {
            if state.events.len() < LISTED_EVENTS {
                state.events.push((state.frame, event));
            } else {
                state.full = true;
            }
        }
        state.frame += out.len();
    }
}

/// The notes that the plugin of `track` plays at `rate`, as a score gives
/// them to a live plugin: in the order of their note-ons and then their
/// pitches, whatever the mixer.
pub fn plugin_notes(
    project: &Project,
    track: u64,
    rate: NonZeroU32,
) -> Result<Vec<Note>, EditError> {
    project.track(track).ok_or(EditError::UnknownTrack)?;
    let events = every_track_heard(project).schedule(rate.get().into());
    let notes = notes_of(events, project.track_count(), |other| other == track);
    Ok(notes.into_iter().nth(track as usize).unwrap_or_default())
}

/// The project with every track heard: a plugin plays its notes whatever
/// the mixer, which sets only how loud it is heard.
pub(crate) fn every_track_heard(project: &Project) -> Cow<'_, Project> {
    let mut heard = Cow::Borrowed(project);
    for track in 0..project.track_count() {
        let settings = project.track(track).unwrap_or_default();
        let commands = [
            settings.muted.then_some(Command::SetTrackMute {
                track,
                muted: false,
            }),
            settings
                .solo
                .then_some(Command::SetTrackSolo { track, solo: false }),
        ];
        for command in commands.into_iter().flatten() {
            // The track is there, so the command applies.
            if let Ok((next, _)) = heard.apply(0, command) {
                heard = Cow::Owned(next);
            }
        }
    }
    heard
}

#[cfg(test)]
mod tests {
    use super::*;

    fn off(pitch: u8) -> DeviceEvent {
        DeviceEvent::NoteOff { pitch }
    }

    /// A list keeps the events that fit in the memory it has, and says that
    /// it left out the others. Clearing it starts again at frame 0.
    #[test]
    fn a_list_keeps_what_fits_and_starts_again_when_cleared() {
        let mut state = EventList.new_state();
        let capacity = state.events.capacity();
        EventList.process(&mut state, [off(1)].into_iter(), &mut [[0.0; 2]; 3]);
        let many = (0..LISTED_EVENTS - 1).map(|_| off(2));
        EventList.process(&mut state, many, &mut [[0.0; 2]; 4]);
        assert_eq!(state.events().len(), LISTED_EVENTS);
        assert_eq!(state.events()[0], (0, off(1)));
        assert_eq!(state.events()[LISTED_EVENTS - 1], (3, off(2)));
        assert!(!state.is_full());

        EventList.process(&mut state, [off(3)].into_iter(), &mut []);
        assert_eq!(state.events().len(), LISTED_EVENTS);
        assert!(state.is_full());
        assert_eq!(state.events.capacity(), capacity);

        for clear in [Listed::clear, |state: &mut Listed| EventList.reset(state)] {
            EventList.process(&mut state, [off(3)].into_iter(), &mut [[0.0; 2]; 5]);
            clear(&mut state);
            assert!(state.events().is_empty());
            assert!(!state.is_full());
            EventList.process(&mut state, [].into_iter(), &mut [[0.0; 2]; 2]);
            EventList.process(&mut state, [off(4)].into_iter(), &mut [[0.0; 2]; 1]);
            assert_eq!(state.events(), [(2, off(4))]);
            assert_eq!(state.events.capacity(), capacity);
        }
    }
}

#[cfg(test)]
mod notes_tests {
    use pathos_core::{PluginFormat, PluginIdentifier};

    use super::*;
    use crate::{Assets, Score};

    /// The project after `commands`. Its clips have the ids 0, 1 and so on.
    fn apply(project: Project, commands: &[Command]) -> Project {
        let clips = project.clips().len() as u64;
        let start = (project, clips);
        let (project, _) = commands.iter().fold(start, |(project, next), &command| {
            project.apply(next, command).unwrap()
        });
        project
    }

    fn note(id: u64, start: u64, pitch: u64) -> Command {
        Command::AddNote {
            id,
            start,
            length: 480,
            pitch,
            velocity: 90,
        }
    }

    /// A freeze and a score take the notes of a plugin from one place, which
    /// leaves out the mixer and the other tracks.
    #[test]
    fn a_plugin_plays_the_notes_of_its_track_whatever_the_mixer() {
        let rate = NonZeroU32::new(8_000).unwrap();
        let identifier = PluginIdentifier::new("synth").unwrap();
        let mut project = Project::default();
        for track in 0..3 {
            project = apply(
                project,
                &[
                    Command::AddTrack,
                    Command::AddClip {
                        track,
                        start: 0,
                        length: 3840,
                    },
                    Command::SetPlugin {
                        track,
                        format: PluginFormat::Clap,
                        identifier,
                    },
                ],
            );
        }
        let notes = [
            note(0, 0, 60),
            note(0, 0, 50),
            note(1, 480, 70),
            note(0, 960, 40),
        ];
        let project = apply(project, &notes);
        let expected = |pitches: &[(u128, u8)]| -> Vec<Note> {
            let note = |&(on, pitch)| Note {
                on,
                off: on + 2000,
                pitch,
                velocity: 90,
            };
            pitches.iter().map(note).collect()
        };
        let first = expected(&[(0, 50), (0, 60), (4000, 40)]);
        let second = expected(&[(2000, 70)]);
        for mixer in [
            &[][..],
            &[Command::SetTrackMute {
                track: 0,
                muted: true,
            }],
            &[Command::SetTrackSolo {
                track: 2,
                solo: true,
            }],
        ] {
            let project = apply(project.clone(), mixer);
            let score = Score::new(&project, rate, &Assets::new()).unwrap();
            for (track, expected) in [(0, &first), (1, &second), (2, &Vec::new())] {
                let notes = plugin_notes(&project, track, rate).unwrap();
                assert_eq!(&notes, expected, "track {track}, {mixer:?}");
                let live = score.live(track as usize).unwrap();
                assert_eq!(&live.track.notes, expected, "track {track}, {mixer:?}");
            }
        }
        let missing = plugin_notes(&project, 3, rate);
        assert_eq!(missing, Err(EditError::UnknownTrack));
    }
}
