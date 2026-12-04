//! What the plugin hears about the song, in the real host process (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::cell::RefCell;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::Path;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostProgram, OfflineError, Played};
use pathos_plugin_ipc::block::{Frame, Transport};
use pathos_plugin_ipc::ring::Taken;
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_test_plugin::song::{WORDS, heard};
use pathos_test_plugin::{ID, SONG};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

/// The smallest block in which the plugin can play all that it hears.
const SHORTEST: usize = WORDS * size_of::<u64>();
const LONGEST: usize = 512;

// The flags of CLAP's transport.
const HAS_TEMPO: u64 = 1;
const HAS_BEATS: u64 = 2;
const HAS_SECONDS: u64 = 4;
const HAS_TIME_SIGNATURE: u64 = 8;
const IS_PLAYING: u64 = 16;

/// Long enough for a busy machine. Only a failure waits for all of it.
fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(15))
}

/// A host whose plugin plays what it hears about the song.
fn load() -> Host {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, ID, soon()).unwrap();
    host.set_parameters(&[(SONG, 1.0)], soon()).unwrap();
    host
}

fn words(out: &[Frame]) -> [u64; WORDS] {
    heard(out.iter().map(|[left, _]| *left))
}

/// What the CLAP headers require: positions with 31 bits after the binary
/// point, and a bar of four beats of which the first has the number 0.
fn expected(song: Transport) -> [u64; WORDS] {
    let fixed = |position: f64| (position * 2f64.powi(31)).round() as u64;
    let beats = fixed(song.beats);
    let bar = beats / (4 << 31);
    let playing = if song.playing { IS_PLAYING } else { 0 };
    let flags = HAS_TEMPO | HAS_BEATS | HAS_SECONDS | HAS_TIME_SIGNATURE | playing;
    let (seconds, tempo) = (fixed(song.seconds), song.tempo.to_bits());
    let bar_start = bar * (4 << 31);
    [
        1, 0, flags, beats, seconds, tempo, 0, 0, 0, 0, 0, bar_start, bar, 4, 4,
    ]
}

fn position() -> impl Strategy<Value = f64> {
    let end = 2f64.powi(32);
    // Just before a bar, the fixed-point number can be in the next one.
    let near_a_bar = (0..1000u32, -2i32..=2)
        .prop_map(|(bar, steps)| (f64::from(4 * bar) + f64::from(steps) * 2f64.powi(-33)).abs());
    prop_oneof![
        4 => 0.0..2000.0,
        2 => near_a_bar,
        1 => 0.0..end,
        1 => Just(end.next_down()),
    ]
}

#[test]
fn each_offline_block_has_the_song_at_its_first_frame() {
    let mut host = load();
    let (offline, _) = host.offline(48_000, LONGEST as u32, soon()).unwrap();
    let offline = RefCell::new(offline);
    let cancel = Cancel::new().unwrap();
    let song = (position(), position(), 1.0..1000.0, any::<bool>()).prop_map(
        |(beats, seconds, tempo, playing)| Transport {
            beats,
            seconds,
            tempo,
            playing,
        },
    );
    let render = |(song, frames)| {
        let mut out = vec![[9.0; 2]; frames];
        let mut offline = offline.borrow_mut();
        offline
            .render(&[], song, &mut out, soon(), &cancel)
            .unwrap();
        prop_assert_eq!(words(&out), expected(song));
        Ok(())
    };
    let blocks = (song, SHORTEST..=LONGEST);
    TestRunner::default().run(&blocks, render).unwrap();
}

#[test]
fn a_song_that_is_not_valid_is_not_sent_and_the_next_block_can_follow() {
    let mut host = load();
    let (mut offline, _) = host.offline(48_000, LONGEST as u32, soon()).unwrap();
    let cancel = Cancel::new().unwrap();
    let mut out = [[9.0; 2]; SHORTEST];
    let song = Transport {
        beats: 5.0,
        seconds: 2.5,
        tempo: 120.0,
        playing: true,
    };
    for bad in [
        Transport {
            beats: -1.0,
            ..song
        },
        Transport {
            seconds: f64::NAN,
            ..song
        },
        Transport { tempo: 0.0, ..song },
    ] {
        let invalid = offline.render(&[], bad, &mut out, soon(), &cancel);
        assert!(matches!(invalid, Err(OfflineError::Invalid)), "{invalid:?}");
        offline
            .render(&[], song, &mut out, soon(), &cancel)
            .unwrap();
        assert_eq!(words(&out), expected(song));
    }
}

#[test]
fn playback_still_says_nothing_about_the_song() {
    let mut host = load();
    let (mut playback, _) = host.playback(48_000, LONGEST as u32, soon()).unwrap();
    let mut out = [[9.0; 2]; SHORTEST];
    playback.exchange(&[], false, &mut out);
    for _ in 0..3 {
        assert!(playback.wait_until_ready(soon()).unwrap());
        match playback.exchange(&[], false, &mut out) {
            Played::Exchanged(exchanged) => assert_eq!(exchanged.taken, Taken::Sound),
            Played::Ended => panic!("the host has ended"),
        }
        assert_eq!(words(&out), [0; WORDS]);
    }
}
