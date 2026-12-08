//! Where the song is at each frame, as a plugin hears it (ADR 41): a freeze
//! and live playback both tell a plugin the song with these values.

use std::num::NonZeroU32;

use pathos_core::{PPQ, Project};

/// The song at a frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Song {
    /// Quarter notes from the start.
    pub beats: f64,
    pub seconds: f64,
    /// Quarter notes per minute.
    pub tempo: f64,
}

/// A tempo from a frame of the song on.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Change {
    /// The frame nearest to the change, as the schedule rounds it.
    frame: u64,
    tick: u64,
    us_per_quarter: u64,
    /// [`PPQ`] times the microseconds from the start to the exact change.
    start: u128,
}

/// The tempo changes of a project with their frames at one rate. More than
/// one change can be at a frame; the last of them counts.
#[derive(Clone, Debug, PartialEq)]
pub struct SongClock {
    changes: Vec<Change>,
    rate: NonZeroU32,
}

impl SongClock {
    pub fn new(project: &Project, rate: NonZeroU32) -> Self {
        let map = project.tempo_map();
        let mut changes: Vec<Change> = Vec::with_capacity(project.tempo().len());
        for change in project.tempo() {
            let start = changes.last().map_or(0, |before| {
                let ticks = u128::from(change.tick - before.tick);
                before.start + ticks * u128::from(before.us_per_quarter)
            });
            changes.push(Change {
                // No song is so long that it reaches such a frame.
                frame: u64::try_from(map.sample_of(rate.get().into(), change.tick))
                    .unwrap_or(u64::MAX),
                tick: change.tick,
                us_per_quarter: change.us_per_quarter,
                start,
            });
        }
        Self { changes, rate }
    }

    /// The first frame after `after` at which the tempo changes.
    pub fn next_change(&self, after: u64) -> Option<u64> {
        let later = self.changes.partition_point(|change| change.frame <= after);
        self.changes.get(later).map(|change| change.frame)
    }

    /// The song at `frame`. The numbers are whole up to the last division,
    /// so nothing adds up over a long song.
    pub fn song_at(&self, frame: u64) -> Song {
        let later = self.changes.partition_point(|change| change.frame <= frame);
        // Every project has a tempo at tick 0, which is on frame 0.
        let tempo = self.changes[..later]
            .last()
            .expect("every project has a tempo at tick 0");
        let ppq = u128::from(PPQ);
        let rate = u128::from(self.rate.get());
        // Both are in microseconds times `PPQ` times the rate. The exact
        // change can be up to half a frame after `frame`. The song is at the
        // change then, so that its position never goes back.
        let since = (u128::from(frame) * 1_000_000 * ppq).saturating_sub(tempo.start * rate);
        let quarter = u128::from(tempo.us_per_quarter) * ppq * rate;
        let beats = u128::from(tempo.tick) * quarter + since * ppq;
        Song {
            beats: beats as f64 / (quarter * ppq) as f64,
            seconds: frame as f64 / f64::from(self.rate.get()),
            tempo: 60_000_000.0 / tempo.us_per_quarter as f64,
        }
    }
}

#[cfg(test)]
mod tests {
    use pathos_core::Command;
    use proptest::prelude::*;

    use super::*;

    fn rate(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).unwrap()
    }

    /// A project with the tempo changes `(tick, microseconds per quarter)`.
    fn with_tempo(changes: &[(u64, u64)]) -> Project {
        changes
            .iter()
            .fold(Project::default(), |project, &(tick, us)| {
                let command = Command::SetTempo {
                    tick,
                    us_per_quarter: us,
                };
                project.apply(0, command).unwrap().0
            })
    }

    /// The song at `frame`, computed with floats.
    fn expected(project: &Project, rate: u32, frame: u64) -> Song {
        let map = project.tempo_map();
        let mut seconds = 0.0;
        let mut last = project.tempo()[0];
        let mut before = last;
        let mut start = 0.0;
        for change in project.tempo() {
            let ticks = (change.tick - before.tick) as f64;
            seconds += ticks / 960.0 * before.us_per_quarter as f64 / 1e6;
            before = *change;
            if map.sample_of(rate.into(), change.tick) <= u128::from(frame) {
                (last, start) = (*change, seconds);
            }
        }
        let now = frame as f64 / f64::from(rate);
        let quarter = last.us_per_quarter as f64 / 1e6;
        Song {
            beats: last.tick as f64 / 960.0 + (now - start).max(0.0) / quarter,
            seconds: now,
            tempo: 60.0 / quarter,
        }
    }

    fn is_close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(1.0)
    }

    proptest! {
        /// The song agrees with one computed with floats, its beats never go
        /// back, and the next change is the first frame of a change after
        /// the given one.
        #[test]
        fn the_song_follows_the_tempo_changes(
            changes in prop::collection::vec((1..20_000u64, 1..2_000_000u64), 0..6),
            rate in prop_oneof![Just(1u32), Just(44_100), Just(48_000), 1..200_000u32],
            frames in prop::collection::vec(0..2_000_000u64, 1..20),
        ) {
            let project = with_tempo(&changes);
            let clock = SongClock::new(&project, super::tests::rate(rate));
            let map = project.tempo_map();
            let mut frames = frames;
            frames.sort_unstable();
            let mut beats = 0.0;
            for frame in frames {
                let song = clock.song_at(frame);
                let expected = expected(&project, rate, frame);
                prop_assert!(is_close(song.beats, expected.beats), "{:?} {:?}", song, expected);
                prop_assert!(is_close(song.tempo, expected.tempo), "{:?} {:?}", song, expected);
                prop_assert_eq!(song.seconds, expected.seconds);
                prop_assert!(song.beats >= beats, "the song goes back at {}", frame);
                beats = song.beats;

                let next = project.tempo().iter()
                    .map(|change| u64::try_from(map.sample_of(rate.into(), change.tick)).unwrap())
                    .find(|&change| change > frame);
                prop_assert_eq!(clock.next_change(frame), next);
            }
        }
    }

    /// Two changes round to one frame, and the later one counts. The exact
    /// time of the third is after its frame, where the song is just at the
    /// change.
    #[test]
    fn the_song_never_goes_back_at_changes_of_the_tempo() {
        let project = with_tempo(&[(0, 1_000_000), (1, 1), (2, 500_000), (3, 600_000)]);
        let clock = SongClock::new(&project, rate(48_000));
        let changes: Vec<_> = [0, 49, 50, 74, 75]
            .map(|frame| clock.next_change(frame))
            .into();
        assert_eq!(changes, [Some(50), Some(50), Some(75), Some(75), None]);
        let songs = [0, 49, 50, 74, 75, 175].map(|frame| clock.song_at(frame));
        let tempos = songs.map(|song| song.tempo);
        assert_eq!(tempos, [60.0, 60.0, 120.0, 120.0, 100.0, 100.0]);
        // Tick 2 is at 50.00005 frames and tick 3 at 75.00005.
        assert_eq!(songs[0].beats, 0.0);
        assert_eq!((songs[2].beats, songs[4].beats), (2.0 / 960.0, 3.0 / 960.0));
        assert!(songs.map(|song| song.beats).is_sorted(), "{songs:?}");
        assert_eq!(songs[5].seconds, 175.0 / 48_000.0);
    }
}
