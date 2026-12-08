//! Quick tests of freezes with the real host process and the test plugin
//! (ADR 41). Cargo runs the test files in the order of their names and stops
//! after one that fails, so a mistake that these tests find does not wait for
//! the slow ones in `freeze.rs`.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

mod studio;
mod watched;

use std::num::NonZeroU32;
use std::time::Duration;

use pathos_folder::load_audio;
use pathos_plugins::freeze::{FreezeEnd, FreezeError, FreezeLimits, FreezeProgress};
use pathos_render::at_rate;
use pathos_test_plugin::ports::HANGS_ON_LOAD;
use pathos_test_plugin::song::{WORDS, heard};
use pathos_test_plugin::{
    FAULT, FAULT_CRASH, FAULT_FAILED, FAULT_FRAME, FAULT_HANG, FAULT_NOT_FINITE, HANG,
    HANG_IN_ACTIVATION, HANG_IN_FLUSH, ID, LATENCY, SONG, STATE_CRASHES, STATE_HANGS,
};

use crate::studio::{Studio, asset};

/// The exact blocks in which the plugin hears the song. Each one starts with
/// what the host said about it.
#[test]
fn the_plugin_hears_the_song_in_each_block() {
    let changes = ["set-tempo 480 400000", "set-tempo 960 1000000"];
    let mut studio = Studio::new("song", ID, &changes);
    studio.set(&[(SONG, 1.0)]);
    studio.limits.tail = Duration::from_secs(2);
    let (sound, end) = studio.freeze();
    // What it plays is never quiet.
    assert_eq!((sound.len(), end), (2 * 48_000, FreezeEnd::Cut));
    // A change is at frame 12,000 and one at 12,000 + 9,600.
    let mut starts = Vec::new();
    for (start, end) in [(0, 12_000), (12_000, 21_600), (21_600, 96_000)] {
        starts.extend((start..end).step_by(512));
    }
    let shortest = WORDS * size_of::<u64>();
    let ends = starts.iter().skip(1).copied().chain([96_000]);
    for (start, end) in starts.iter().copied().zip(ends) {
        if end - start < shortest {
            continue;
        }
        let (first, beat, quarter) = match start {
            0..12_000 => (0, 0.0, 0.5),
            12_000..21_600 => (12_000, 0.5, 0.4),
            _ => (21_600, 1.0, 1.0),
        };
        let seconds = start as f64 / 48_000.0;
        let beats = beat + (start - first) as f64 / 48_000.0 / quarter;
        let words = heard(sound[start..].iter().map(|[left, _]| *left));
        let position = |word: u64| word as f64 / 2f64.powi(31);
        assert_eq!(words[0], 1, "there is no song at {start}");
        assert!(
            (position(words[3]) - beats).abs() < 1e-8,
            "beats at {start}"
        );
        assert!(
            (position(words[4]) - seconds).abs() < 1e-8,
            "seconds at {start}"
        );
        assert_eq!(f64::from_bits(words[5]), 60.0 / quarter, "tempo at {start}");
    }
    studio.close();
}

/// Also where nothing can be heard of it: in the frames that are dropped and
/// after the last sound.
#[test]
fn a_sample_that_is_not_finite_fails_the_freeze_wherever_it_is() {
    let mut studio = Studio::new("finite", ID, &["add-note 0 0 4800 60 100"]);
    studio.set(&[(LATENCY, 2000.0), (FAULT, FAULT_NOT_FINITE)]);
    for (at, block) in [(0, 0), (1000, 512), (60_000, 59_904), (200_000, 199_680)] {
        studio.set(&[(FAULT_FRAME, at.into())]);
        let step = format!("cannot render it from frame {block} on");
        assert_eq!(
            studio.failure(&step),
            "the plugin gave a sample that is not finite"
        );
    }
    studio.close();
}

/// Each of these fails while the plugin renders, after some of the sound.
#[test]
fn a_plugin_that_stops_in_the_middle_leaves_nothing() {
    let step = "cannot render it from frame 10240 on";
    for (name, values, expected) in [
        (
            "crash",
            &[(FAULT, FAULT_CRASH)][..],
            "the plugin host ended: signal: 6",
        ),
        (
            "failed",
            &[(FAULT, FAULT_FAILED)],
            "the plugin could not process a block",
        ),
    ] {
        let mut studio = Studio::new(name, ID, &["add-note 0 0 4800 60 100"]);
        studio.set(&[(FAULT_FRAME, 10_500.0)]);
        studio.set(values);
        let failure = studio.failure(step);
        assert!(failure.starts_with(expected), "{failure}");
        studio.close();
    }
}

#[test]
fn a_crash_while_the_state_is_loaded_is_reported() {
    let mut studio = Studio::new("state-crash", ID, &[]);
    studio.set_state(STATE_CRASHES.to_vec());
    let failure = studio.failure("cannot load its state");
    assert!(
        failure.starts_with("the plugin host ended: signal: 6"),
        "{failure}"
    );
    studio.close();
}

/// Wherever the plugin hangs, it first starts a process of its own. Then the
/// freeze is cancelled, and nothing of it is left.
#[test]
fn a_cancel_ends_the_freeze_wherever_the_plugin_hangs() {
    let hangs = |name: &str, id: &str, prepare: &dyn Fn(&mut Studio)| {
        let mut studio = Studio::new(&format!("hang-{name}"), id, &["add-note 0 0 4800 60 100"]);
        prepare(&mut studio);
        let error = studio.error();
        assert!(matches!(error, FreezeError::Cancelled), "{name}: {error:?}");
        studio.close();
    };
    hangs("load", HANGS_ON_LOAD, &|_| {});
    hangs("state", ID, &|studio| {
        studio.set_state(STATE_HANGS.to_vec());
    });
    hangs("flush", ID, &|studio| studio.set(&[(HANG, HANG_IN_FLUSH)]));
    hangs("activation", ID, &|studio| {
        studio.set(&[(HANG, HANG_IN_ACTIVATION)]);
    });
    hangs("first-block", ID, &|studio| {
        studio.set(&[(FAULT, FAULT_HANG)]);
    });
    hangs("later-block", ID, &|studio| {
        studio.set(&[(FAULT, FAULT_HANG), (FAULT_FRAME, 100_000.0)]);
    });
}

/// The plugin never hangs here, and while it renders, blocks are ready all
/// the time. Only a step on the disk that has started still ends.
#[test]
fn a_cancel_is_noticed_at_each_step_also_of_a_fast_plugin() {
    use FreezeProgress::{Checking, Loading, Rendering, Saving, Scanning};
    for (name, step, stored) in [
        ("scan", Scanning, 0),
        ("loading", Loading, 0),
        ("first-block", Rendering(0), 0),
        ("middle", Rendering(3), 0),
        ("saving", Saving, 0),
        ("checking", Checking, 1),
    ] {
        let studio = Studio::new(&format!("step-{name}"), ID, &["add-note 0 0 480 60 100"]);
        let mut steps = Vec::new();
        let done = studio.try_freeze(|now| {
            steps.push(now);
            if now == step {
                studio.cancel.cancel();
            }
        });
        let error = done.result.unwrap_err();
        assert!(matches!(error, FreezeError::Cancelled), "{name}: {error:?}");
        assert_eq!(steps.last(), Some(&step), "{name}: {steps:?}");
        assert_eq!(studio.stored().len(), stored, "{name}");
        studio.close();
    }
}

#[test]
fn the_progress_is_one_step_after_another_and_each_percent_once() {
    use FreezeProgress::{Checking, Loading, Rendering, Saving, Scanning};
    let mut studio = Studio::new("progress", ID, &["add-note 0 0 480 60 100"]);
    studio.limits.tail = Duration::from_secs(2);
    let mut steps = Vec::new();
    let done = studio.try_freeze(|step| steps.push(step));
    assert!(done.result.is_ok());
    let percent = (0..100).map(Rendering);
    let expected = [Scanning, Loading].into_iter().chain(percent);
    assert!(steps.iter().copied().eq(expected.chain([Saving, Checking])));

    // The catalog from before is enough, and a quiet plugin ends early.
    studio.limits = FreezeLimits::default();
    studio.catalog = done.catalog;
    let mut steps = Vec::new();
    let done = studio.try_freeze(|step| steps.push(step));
    assert!(done.result.is_ok());
    assert_eq!(steps[..2], [Loading, Rendering(0)]);
    assert!(steps.len() < 25, "{steps:?}");
    assert_eq!(steps[steps.len() - 2..], [Saving, Checking]);
    studio.close();
}

/// The audio for playback is exactly what a score makes of the stored one.
#[test]
fn the_audio_for_playback_has_the_rate_of_the_request() {
    let mut studio = Studio::new("playback", ID, &["add-note 0 0 480 60 100"]);
    // Each conversion is slow without optimization, so the sound is short,
    // also if a mistake makes it longer.
    studio.limits.quiet = Duration::from_millis(20);
    studio.limits.tail = Duration::from_millis(100);
    let mut hashes = Vec::new();
    for rate in [44_100, 48_000, 96_000].map(NonZeroU32::new) {
        let ready = studio.ready(rate);
        let asset = asset(&ready);
        let stored = load_audio(Some(&studio.folder()), &asset).unwrap();
        let expected = at_rate(&asset, stored, rate.unwrap()).unwrap();
        assert_eq!(ready.playback, Some(expected));
        hashes.push(ready.hash);
    }
    let ready = studio.ready(None);
    assert!(ready.playback.is_none());
    hashes.push(ready.hash);
    hashes.dedup();
    assert_eq!(hashes.len(), 1, "what is stored depends on the rate");

    let far = NonZeroU32::new(1000);
    let error = studio.try_freeze_for(far, |_| {}).result.unwrap_err();
    assert!(matches!(error, FreezeError::Audio(_)), "{error:?}");
    studio.close();
}
