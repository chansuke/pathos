//! The main loop of the real host with the test plugin (ADR 41): timers and
//! files of the plugin, the main queue on macOS, and that requests, a
//! freeze, playback and the timeout of a request still work while the
//! plugin keeps the loop busy. The tests wait for events up to a deadline,
//! and never for a time.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, HostProgram, Playback, Status};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::message::Change;
use pathos_plugin_ipc::ring::{Played, Taken};
use pathos_plugin_ipc::wait::{Cancel, Deadline, pipe};
use pathos_test_plugin::{
    BUSY, CALLBACKS, DEFAULT_GAIN, FILE_CALLS, FILES, ID, MISTAKES, REUSED, TIMER_CALLS, TIMERS,
    TIMERS_CHECK, TIMERS_HANG, sample,
};

const RATE: u32 = 48_000;
const BLOCK: usize = 128;

const START: Transport = Transport {
    beats: 0.0,
    seconds: 0.0,
    tempo: 120.0,
    playing: true,
};

/// Long enough for a busy machine. Only a failure waits for all of it.
fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(15))
}

fn load() -> Host {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin: PathBuf = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, ID, soon()).unwrap();
    host
}

fn value(host: &mut Host, id: u32) -> f64 {
    let parameters = host.parameters(soon()).unwrap();
    parameters.iter().find(|p| p.id == id).unwrap().value
}

/// Starts a check of the plugin on the host's main thread.
fn start(host: &mut Host, id: u32, value: f64) {
    host.set_parameters(&[(id, value)], soon()).unwrap();
}

/// Waits until the plugin says that its state changed, which it does once a
/// check is done, and returns what the host did wrong. It sends nothing
/// meanwhile, since a request would wake the host's main loop.
fn wait_for_the_check(host: &mut Host) -> u32 {
    let (wake, _waker) = pipe().unwrap();
    let deadline = soon();
    while !host.take_news().changes.contains(&Change::Other) {
        if deadline.has_passed() {
            let mistakes = value(host, MISTAKES);
            panic!("the check did not end; mistakes {mistakes}");
        }
        let (_, status) = host.wait_and_check(&wake, Duration::from_secs(1)).unwrap();
        assert_eq!(*status, Status::Running);
    }
    value(host, MISTAKES) as u32
}

fn note(frame: u32, on: bool) -> Event {
    let kind = if on {
        EventKind::NoteOn {
            note: 1,
            key: 60,
            velocity: 1.0,
        }
    } else {
        EventKind::NoteOff { note: 1, key: 60 }
    };
    Event { frame, kind }
}

/// The frames of one note from `start` to `end` with the default gain.
fn expected(frames: usize, start: u64, end: u64) -> Vec<Frame> {
    let frame = |frame: u64| {
        if !(start..end).contains(&frame) {
            return [0.0; 2];
        }
        let left = sample(frame - start, RATE, 60, 1.0, DEFAULT_GAIN);
        [left, left * -0.5]
    };
    (0..frames as u64).map(frame).collect()
}

/// Two timers due at once: the first removes the second, so it is not
/// called, and itself, and adds one with a period that is too short, which
/// is called three times. Each call is on the main thread, and no
/// identifier comes twice.
#[test]
fn timers_are_called_on_the_main_thread_and_changes_in_a_call_hold() {
    let mut host = load();
    start(&mut host, TIMERS, TIMERS_CHECK);
    assert_eq!(wait_for_the_check(&mut host), 0);
    assert_eq!(value(&mut host, TIMER_CALLS), 4.0);
    host.shut_down(soon());
}

/// A file always ready for a write, a reader that gets a byte, a number that
/// is closed and taken by a new pipe after the host found an event of the
/// old one, and a number that is closed while it is registered.
#[test]
fn files_are_told_of_their_events_on_the_main_thread_and_never_after_a_change() {
    let mut host = load();
    start(&mut host, FILES, 1.0);
    assert_eq!(wait_for_the_check(&mut host), 0);
    assert_eq!(value(&mut host, REUSED), 1.0, "the number was taken again");
    // Three for the writer, one for the new reader, one for the closed one.
    assert_eq!(value(&mut host, FILE_CALLS), 5.0);
    assert_eq!(value(&mut host, MISTAKES), 0.0, "nothing after the check");
    host.shut_down(soon());
}

/// A file that is always ready keeps the loop busy, but the timers, the
/// requests and the blocks of a freeze still come.
#[test]
fn a_busy_file_leaves_room_for_timers_requests_and_a_freeze() {
    let mut host = load();
    start(&mut host, BUSY, 1.0);
    assert_eq!(wait_for_the_check(&mut host), 0, "a timer was called");
    let (mut offline, latency) = host.offline(RATE, BLOCK as u32, soon()).unwrap();
    assert_eq!(latency, 0);
    let cancel = Cancel::new().unwrap();
    let mut out = vec![[9.0; 2]; 8 * BLOCK];
    let events = [note(5, true), note(3 * BLOCK as u32 + 7, false)];
    for (index, block) in out.chunks_mut(BLOCK).enumerate() {
        let events = match index {
            0 => &events[..1],
            3 => &events[1..],
            _ => &[],
        };
        let events: Vec<_> = events
            .iter()
            .map(|event| Event {
                frame: event.frame % BLOCK as u32,
                ..*event
            })
            .collect();
        offline
            .render(&events, START, block, soon(), &cancel)
            .unwrap();
    }
    assert_eq!(out, expected(8 * BLOCK, 5, 3 * BLOCK as u64 + 7));
    assert!(value(&mut host, FILE_CALLS) > 1.0);
    assert_eq!(value(&mut host, MISTAKES), 0.0);
    assert_eq!(
        value(&mut host, CALLBACKS),
        1.0,
        "the main thread calls back"
    );
    host.shut_down(soon());
}

/// The same for playback, which the app's audio thread does not wait for.
#[test]
fn playback_sounds_while_a_file_is_busy() {
    let mut host = load();
    start(&mut host, BUSY, 1.0);
    assert_eq!(wait_for_the_check(&mut host), 0);
    let (mut playback, _) = host.playback(RATE, BLOCK as u32, soon()).unwrap();
    let mut heard = Vec::new();
    for index in 0..6 {
        let events = if index == 0 {
            vec![note(3, true)]
        } else {
            vec![]
        };
        if index > 0 {
            assert!(playback.wait_until_ready(soon()).unwrap(), "not done");
        }
        let mut out = vec![[9.0; 2]; BLOCK];
        let played = playback.exchange(&events, None, false, &mut out);
        let Played::Exchanged(exchanged) = played else {
            panic!("the host has ended");
        };
        let expected = if index == 0 {
            Taken::Nothing
        } else {
            Taken::Sound
        };
        assert_eq!(exchanged.taken, expected, "{index}");
        heard.extend(out);
    }
    assert_eq!(heard, expected(6 * BLOCK, BLOCK as u64 + 3, u64::MAX));
    finish(&mut host, &mut playback);
}

fn finish(host: &mut Host, playback: &mut Playback) {
    assert!(playback.wait_until_ready(soon()).unwrap());
    assert_eq!(value(host, MISTAKES), 0.0);
    host.shut_down(soon());
}

/// A plugin whose timer hangs leaves the next request without an answer,
/// and the app ends its host at the request's deadline.
#[test]
fn a_timer_that_hangs_ends_the_host_at_the_deadline_of_a_request() {
    let mut host = load();
    start(&mut host, TIMERS, TIMERS_HANG);
    let deadline = soon();
    let short = || Deadline::after(Duration::from_millis(200));
    let hangs = std::iter::repeat_with(|| host.parameters(short()))
        .take_while(|_| !deadline.has_passed())
        .find_map(Result::err);
    assert!(
        matches!(hangs, Some(HostError::Ended(Status::Hung))),
        "{hangs:?}"
    );
}

/// What a plugin puts on the main queue runs on the main thread while the
/// host waits, without a request.
#[cfg(target_os = "macos")]
#[test]
fn work_on_the_main_queue_runs_on_the_main_thread() {
    use pathos_test_plugin::{MAIN_QUEUE, MAIN_QUEUE_CALLS};

    let mut host = load();
    start(&mut host, MAIN_QUEUE, 1.0);
    assert_eq!(wait_for_the_check(&mut host), 0);
    assert_eq!(value(&mut host, MAIN_QUEUE_CALLS), 1.0);
    host.shut_down(soon());
}
