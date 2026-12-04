//! What the plugin hears about the song, in the real host process (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::cell::RefCell;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::Path;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostProgram, OfflineError};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::{Played, Taken};
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_test_plugin::song::{WORDS, heard};
use pathos_test_plugin::{FAULT, FAULT_FAILED, FAULT_FRAME, ID, PROCESS_CALLS, SONG};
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
    load_that(true)
}

/// A host whose plugin plays what it hears about the song, or only its
/// notes.
fn load_that(plays_song: bool) -> Host {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, ID, soon()).unwrap();
    let song = f64::from(u8::from(plays_song));
    host.set_parameters(&[(SONG, song)], soon()).unwrap();
    host
}

fn process_calls(host: &mut Host) -> f64 {
    let parameters = host.parameters(soon()).unwrap();
    let calls = parameters
        .iter()
        .find(|parameter| parameter.id == PROCESS_CALLS);
    calls.unwrap().value
}

fn song_at(frame: usize, song: Transport) -> Event {
    Event {
        frame: frame as u32,
        kind: EventKind::Song(song),
    }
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

fn transport() -> impl Strategy<Value = Transport> {
    (position(), position(), 1.0..1000.0, any::<bool>()).prop_map(
        |(beats, seconds, tempo, playing)| Transport {
            beats,
            seconds,
            tempo,
            playing,
        },
    )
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
    let song = transport();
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
    playback.exchange(&[], None, false, &mut out);
    for _ in 0..3 {
        assert!(playback.wait_until_ready(soon()).unwrap());
        match playback.exchange(&[], None, false, &mut out) {
            Played::Exchanged(exchanged) => assert_eq!(exchanged.taken, Taken::Sound),
            Played::Ended => panic!("the host has ended"),
        }
        assert_eq!(words(&out), [0; WORDS]);
    }
}

/// A block that the plugin plays in calls of `length` frames, each with a
/// song after the first: whether the block has a song at its first frame,
/// and the length of the first call.
type Calls = (Transport, Option<Transport>, usize, Vec<(Transport, usize)>);

#[test]
fn each_call_has_its_own_song_at_its_first_frame() {
    let mut host = load();
    // Four calls of at most 220 frames.
    let (offline, _) = host.offline(48_000, 1024, soon()).unwrap();
    let (host, offline) = (RefCell::new(host), RefCell::new(offline));
    let cancel = Cancel::new().unwrap();
    let length = || SHORTEST..=SHORTEST + 100;
    let calls = (
        transport(),
        prop::option::of(transport()),
        length(),
        prop::collection::vec((transport(), length()), 0..4),
    );
    let render = |(block, first, length, later): Calls| {
        let mut events = Vec::from_iter(first.map(|song| song_at(0, song)));
        let mut starts = vec![(0, first.unwrap_or(block))];
        let mut end = length;
        for (song, length) in later {
            events.push(song_at(end, song));
            starts.push((end, song));
            end += length;
        }
        let before = process_calls(&mut host.borrow_mut());
        let mut out = vec![[9.0; 2]; end];
        let mut offline = offline.borrow_mut();
        offline
            .render(&events, block, &mut out, soon(), &cancel)
            .unwrap();
        for (start, song) in &starts {
            prop_assert_eq!(words(&out[*start..]), expected(*song), "at {}", start);
        }
        let calls = process_calls(&mut host.borrow_mut()) - before;
        prop_assert_eq!(calls, starts.len() as f64);
        Ok(())
    };
    TestRunner::default().run(&calls, render).unwrap();
}

#[test]
fn a_song_at_the_last_frame_has_a_call_of_one_frame() {
    let mut host = load();
    let (mut offline, _) = host.offline(48_000, LONGEST as u32, soon()).unwrap();
    let song = Transport {
        beats: 8.0,
        seconds: 4.0,
        tempo: 120.0,
        playing: true,
    };
    let last = Transport {
        beats: 9.0,
        playing: false,
        ..song
    };
    let before = process_calls(&mut host);
    let mut out = [[9.0; 2]; LONGEST];
    let events = [song_at(LONGEST - 1, last)];
    let cancel = Cancel::new().unwrap();
    offline
        .render(&events, song, &mut out, soon(), &cancel)
        .unwrap();
    assert_eq!(words(&out), expected(song));
    // The plugin plays the first byte of what it hears: that it has a song.
    assert_eq!(out[LONGEST - 1][0], 1.0);
    assert_eq!(process_calls(&mut host), before + 2.0);
}

/// The frame, the key, whether it is a note-on and the velocity of each note,
/// and the frames of the songs.
type Notes = (Vec<(u32, u8, bool, f64)>, std::collections::BTreeSet<usize>);

/// The plugin's notes and its time do not depend on where the calls begin,
/// so the sound is the same as with no songs in the blocks.
#[test]
fn notes_sound_the_same_in_calls_of_any_length() {
    let mut hosts = [load_that(false), load_that(false)];
    let [split, whole] = hosts
        .each_mut()
        .map(|host| host.offline(48_000, LONGEST as u32, soon()).unwrap().0);
    let (split, whole) = (RefCell::new(split), RefCell::new(whole));
    let cancel = Cancel::new().unwrap();
    let note = (0..LONGEST as u32, 50..70u8, any::<bool>(), 0.0..=1.0f64);
    let blocks = (
        prop::collection::vec(note, 0..20),
        prop::collection::btree_set(0..LONGEST, 0..8),
    );
    let next_note = std::cell::Cell::new(0);
    let render = |(notes, songs): Notes| {
        let mut notes: Vec<_> = notes
            .into_iter()
            .map(|(frame, key, on, velocity)| {
                next_note.set(next_note.get() + 1);
                let note = next_note.get();
                let kind = if on {
                    EventKind::NoteOn {
                        note,
                        key,
                        velocity,
                    }
                } else {
                    EventKind::NoteOff {
                        note: note - 1,
                        key,
                    }
                };
                Event { frame, kind }
            })
            .collect();
        notes.sort_by_key(|event| event.frame);
        let song = Transport {
            beats: 0.0,
            seconds: 0.0,
            tempo: 120.0,
            playing: true,
        };
        let mut events: Vec<_> = songs.iter().map(|frame| song_at(*frame, song)).collect();
        events.extend(&notes);
        // A song comes first at its frame.
        events.sort_by_key(|event| (event.frame, !matches!(event.kind, EventKind::Song(_))));
        let mut out = [[9.0; 2]; 2].map(|_| vec![[9.0; 2]; LONGEST]);
        let [split_out, whole_out] = &mut out;
        split
            .borrow_mut()
            .render(&events, song, split_out, soon(), &cancel)
            .unwrap();
        whole
            .borrow_mut()
            .render(&notes, song, whole_out, soon(), &cancel)
            .unwrap();
        let bits = |out: &[Frame]| -> Vec<[u32; 2]> {
            out.iter().map(|frame| frame.map(f32::to_bits)).collect()
        };
        prop_assert_eq!(bits(split_out), bits(whole_out));
        Ok(())
    };
    TestRunner::default().run(&blocks, render).unwrap();
}

/// The plugin fails in one call. The sound of the calls before it is not
/// played either.
#[test]
fn a_call_that_fails_fails_its_whole_block() {
    for fault in [100.0, 300.0, 511.0] {
        let mut host = load_that(false);
        let values = [(FAULT, FAULT_FAILED), (FAULT_FRAME, fault)];
        host.set_parameters(&values, soon()).unwrap();
        let (mut offline, _) = host.offline(48_000, LONGEST as u32, soon()).unwrap();
        let song = Transport {
            beats: 0.0,
            seconds: 0.0,
            tempo: 120.0,
            playing: true,
        };
        let on = Event {
            frame: 0,
            kind: EventKind::NoteOn {
                note: 1,
                key: 60,
                velocity: 1.0,
            },
        };
        let events = [on, song_at(200, song), song_at(511, song)];
        let mut out = [[9.0; 2]; LONGEST];
        let cancel = Cancel::new().unwrap();
        let failed = offline.render(&events, song, &mut out, soon(), &cancel);
        assert!(
            matches!(failed, Err(OfflineError::Failed)),
            "{fault}: {failed:?}"
        );
        assert_eq!(out, [[0.0; 2]; LONGEST], "{fault}");
    }
}
