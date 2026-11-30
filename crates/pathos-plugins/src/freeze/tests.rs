use pathos_core::{Command, Project};
use proptest::prelude::*;

use super::Played;
use super::traces::{TRACKS, apply, command, frozen, song};

/// The frozen audio goes to the measurements, which have this rate too.
#[test]
fn a_freeze_has_the_rate_of_the_measurements() {
    assert_eq!(super::FREEZE_RATE.get(), pathos_measure::SAMPLE_RATE);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The core agrees with the model on which edits remove a freeze. So this
    /// finds every input that `Played` lacks or has too much. Two commands
    /// change a freeze even if the track plays the same.
    #[test]
    fn the_core_removes_a_freeze_exactly_when_what_is_played_changes(
        commands in prop::collection::vec(command(), 0..20),
        last in command(),
    ) {
        let before = frozen(&apply(song().history().present(), &commands));
        let after = apply(&before, &[last]);
        for track in 0..TRACKS {
            let Some(played) = Played::of(&before, track) else {
                continue;
            };
            let same = Played::of(&after, track) == Some(played);
            let freeze = |project: &Project| project.plugin(track).and_then(|plugin| plugin.freeze);
            let expected = match last {
                _ if after == before => freeze(&before),
                Command::SetPlugin { track: changed, .. } if changed == track => None,
                Command::FreezeTrack { track: changed, hash, .. } if changed == track => {
                    prop_assert!(same);
                    prop_assert_eq!(freeze(&after).map(|asset| asset.hash), Some(hash));
                    continue;
                }
                _ if same => freeze(&before),
                _ => None,
            };
            prop_assert_eq!(freeze(&after), expected, "track {}, {:?}", track, last);
        }
    }
}
