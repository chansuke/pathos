use std::path::PathBuf;

use proptest::prelude::*;

use super::traces::{TRACKS, apply, command, edits, frozen, hash, song};
use super::*;

fn folder() -> AssetFolder {
    AssetFolder::beside(Path::new("/music/song.pathos")).unwrap()
}

fn request(document: &Document, track: u64) -> Result<FreezeRequest, FreezeError> {
    FreezeRequest::new(document, track, Some(folder()), None)
}

/// A finished freeze of track 0 of `document` to the asset with this hash.
fn finished(document: &Document, digit: &str) -> FrozenTrack {
    let hash = hash(digit);
    let command = Command::FreezeTrack {
        track: 0,
        hash,
        frames: 5,
        rate: 48_000,
        channels: 2,
    };
    let request = request(document, 0).unwrap();
    request.finished(hash, command, None, FreezeEnd::Quiet)
}

#[test]
fn a_freeze_needs_a_clap_plugin_and_a_folder() {
    let mut document = song();
    let reason = |document: &Document, track, folder| {
        let request = FreezeRequest::new(document, track, folder, None);
        request.unwrap_err().to_string()
    };
    assert_eq!(request(&document, 1).unwrap().track(), 1);
    assert_eq!(
        reason(&document, 0, None),
        "save the project before freezing"
    );
    edits(&mut document, &["set-plugin 0 vst3 a", "set-plugin 1 au a"]);
    edits(&mut document, &["remove-plugin 2"]);
    for (track, name) in [(0, "vst3"), (1, "au")] {
        // It is the same for a project that was never saved.
        for folder in [None, Some(folder())] {
            let expected = format!(
                "{name} plugins cannot be loaded yet; this version can freeze only CLAP plugins"
            );
            assert_eq!(reason(&document, track, folder), expected);
        }
    }
    for track in [2, 3] {
        assert_eq!(
            reason(&document, track, Some(folder())),
            "the track has no plugin"
        );
    }
}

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

/// Each edit that a user can make while track 0 is frozen, and whether the
/// result still fits. Track 0 has the clips 0 and 1, and track 1 has 2 and 3.
#[test]
fn a_result_fits_exactly_if_the_track_still_plays_the_same() {
    let keeps = Ok(());
    let changed = Err(StaleFreeze::TrackChanged);
    let mut start = song();
    edits(
        &mut start,
        &[
            "set-plugin-parameter 0 7 0",
            "add-clip 0 9600 960",
            "undo",
            "add-clip 0 9600 960",
        ],
    );
    let empty = start.history().next_clip_id() - 1;
    let move_empty = format!("move-clip {empty} 0 19200");
    let split_empty = format!("split-clip {empty} 10000");
    let state = format!("set-plugin-state 0 {}", hash("a"));
    let other_state = format!("set-plugin-state 1 {}", hash("a"));
    let negative_zero = format!("set-plugin-parameter 0 7 {}", (-0f64).to_bits());
    let cases: &[(&[&str], Result<(), StaleFreeze>)] = &[
        (&[], keeps),
        (&["set-track-volume 0 5", "set-track-pan 0 5"], keeps),
        (&["mute-track 0", "solo-track 1"], keeps),
        (&["set-master-volume 5", "add-track"], keeps),
        (&["add-clip 0 28800 960"], keeps),
        (&[&move_empty], keeps),
        (&[&split_empty], keeps),
        (&["split-clip 0 720"], keeps),
        (&["split-clip 0 240"], changed),
        (&["split-clip 0 480"], keeps),
        (&["add-note 3 1440 10 60 1", "delete-clip 2"], keeps),
        (&[&other_state, "set-plugin-parameter 1 7 1"], keeps),
        (&["move-clip 3 0 14400"], changed),
        (&["move-clip 0 0 1"], changed),
        (&["move-clip 0 1 14400"], changed),
        (&["add-note 0 1440 10 60 1"], changed),
        (&["remove-note 0 0 60"], changed),
        (&["remove-note 0 0 60", "add-note 0 0 480 60 100"], keeps),
        (&["remove-note 0 0 60", "add-note 0 0 480 60 99"], changed),
        (&["remove-note 0 0 60", "add-note 0 0 479 60 100"], changed),
        (&["remove-note 0 0 60", "add-note 0 0 480 59 100"], changed),
        (&["delete-clip 1"], changed),
        (&["set-tempo 1000000 400000"], changed),
        (&["set-tempo 0 400000", "set-tempo 0 500000"], keeps),
        (&["set-tempo 5 400000", "remove-tempo 5"], keeps),
        (&[&state], changed),
        // A state empties the parameters. Here only the state differs.
        (&[&state, "set-plugin-parameter 0 7 0"], changed),
        (&["set-plugin-parameter 0 7 0"], keeps),
        (&["set-plugin-parameter 0 7 1"], changed),
        (
            &["set-plugin-parameter 0 7 1", "set-plugin-parameter 0 7 0"],
            keeps,
        ),
        (&[&negative_zero], changed),
        (&["set-plugin-parameter 0 8 0"], changed),
        (&["set-plugin 0 clap a"], changed),
        (
            &["set-plugin 0 clap a", "set-plugin-parameter 0 7 0"],
            keeps,
        ),
        (
            &["set-plugin 0 clap b", "set-plugin-parameter 0 7 0"],
            changed,
        ),
        (
            &["set-plugin 0 au a", "set-plugin-parameter 0 7 0"],
            changed,
        ),
        (&["remove-plugin 0"], changed),
        // An undo that leaves nothing to redo, and one that does.
        (&["remove-note 0 0 60", "undo", "redo"], changed),
        (&["set-track-pan 0 5", "undo", "redo"], keeps),
        (&["remove-note 0 0 60", "undo", "set-track-pan 0 5"], keeps),
        (
            &["remove-note 0 0 60", "undo"],
            Err(StaleFreeze::WouldClearRedo),
        ),
        (
            &["set-track-pan 0 5", "undo"],
            Err(StaleFreeze::WouldClearRedo),
        ),
        (&["undo"], Err(StaleFreeze::WouldClearRedo)),
    ];
    for (lines, expected) in cases {
        let mut document = start.clone();
        let frozen = finished(&document, "c");
        edits(&mut document, lines);
        let ready = frozen.ready(&document, Some(&folder()));
        assert_eq!(ready.map(|_| ()), *expected, "{lines:?}");
    }
}

#[test]
fn a_result_that_fits_is_one_edit() {
    let mut document = song();
    let frozen = finished(&document, "c");
    assert_eq!(frozen.track(), 0);
    let ready = frozen.ready(&document, Some(&folder())).unwrap();
    assert_eq!((ready.hash, ready.end), (hash("c"), FreezeEnd::Quiet));
    assert!(ready.playback.is_none());
    document.edit(ready.edit.unwrap()).unwrap();
    let plugin = document.history().present().plugin(0).unwrap();
    assert_eq!(plugin.freeze.unwrap().hash, hash("c"));
}

/// The same asset again adds no step of undo, so it cannot clear redo either.
/// Another asset does.
#[test]
fn the_asset_that_a_track_has_already_is_no_edit() {
    let mut document = song();
    let line = format!("freeze-track 0 {} 5 48000 2", hash("c"));
    edits(&mut document, &[&line]);
    let same = finished(&document, "c");
    let other = finished(&document, "d");
    edits(&mut document, &["add-track", "undo"]);
    let ready = same.ready(&document, Some(&folder())).unwrap();
    assert_eq!((ready.edit, ready.hash), (None, hash("c")));
    let stale = other.ready(&document, Some(&folder()));
    assert_eq!(stale.map(|_| ()), Err(StaleFreeze::WouldClearRedo));
}

/// The user saw these steps when the freeze started, and knows that an edit
/// removes them.
#[test]
fn redo_from_before_the_freeze_does_not_stop_it() {
    let mut document = song();
    edits(&mut document, &["add-track", "undo"]);
    let frozen = finished(&document, "c");
    edits(&mut document, &["redo", "undo"]);
    let stale = frozen.ready(&document, Some(&folder()));
    assert_eq!(stale.map(|_| ()), Err(StaleFreeze::WouldClearRedo));

    let frozen = finished(&document, "c");
    assert!(frozen.ready(&document, Some(&folder())).is_ok());
}

#[test]
fn a_result_fits_only_the_folder_that_has_its_asset() {
    let document = song();
    let beside = |path: &str| AssetFolder::beside(Path::new(path)).unwrap();
    let elsewhere = beside("/other/song.pathos");
    for folder in [None, Some(&elsewhere), Some(&beside("song.pathos"))] {
        let stale = finished(&document, "c").ready(&document, folder);
        assert_eq!(stale.map(|_| ()), Err(StaleFreeze::FolderChanged));
    }

    // A path from the working directory and the whole one are the same.
    let folder = beside("song.pathos");
    let whole: PathBuf = std::env::current_dir().unwrap().join("song.pathos");
    let request = FreezeRequest::new(&document, 0, Some(folder), None).unwrap();
    let Some(Edit::Apply(command)) = finished(&document, "c").ready.edit else {
        panic!("no edit");
    };
    let frozen = request.finished(hash("c"), command, None, FreezeEnd::Cut);
    let ready = frozen.ready(&document, AssetFolder::beside(&whole).as_ref());
    assert_eq!(ready.unwrap().end, FreezeEnd::Cut);
}

/// A document with fewer edits is another one.
#[test]
fn a_result_does_not_fit_a_document_with_fewer_edits() {
    let mut document = song();
    let start = document.clone();
    edits(&mut document, &["add-track", "undo"]);
    let stale = finished(&document, "c").ready(&start, Some(&folder()));
    assert_eq!(stale.map(|_| ()), Err(StaleFreeze::TrackChanged));
}

#[test]
fn each_stale_result_has_a_reason_of_its_own() {
    let reasons = [
        StaleFreeze::FolderChanged,
        StaleFreeze::TrackChanged,
        StaleFreeze::WouldClearRedo,
    ]
    .map(|stale| stale.to_string());
    assert!(reasons[0].contains("saved elsewhere"), "{reasons:?}");
    assert!(reasons[1].contains("changed"), "{reasons:?}");
    assert!(reasons[2].contains("undone"), "{reasons:?}");
}
