//! The app's side with the real host process and the test plugin (ADR 41).
//! The tests wait for events up to a deadline, and never for a time.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use pathos_plugin_ipc::app::{
    CHECK_EVERY, HANG, Host, HostError, HostProgram, Offline, OfflineError, Playback, RESTART,
    Status,
};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::message::VERSION;
use pathos_plugin_ipc::ring::{NotSent, Played, SLOTS, Taken};
use pathos_plugin_ipc::wait::{Cancel, Deadline, pipe};
use pathos_test_plugin::ports::{
    EFFECT, LAYOUTS, MONO_MAIN, NO_FLAG, OUTPUTS, REAL_TIME_ONLY, REFUSES_OFFLINE,
};
use pathos_test_plugin::{
    CALLBACKS, DEFAULT_GAIN, FAULT, FAULT_CRASH, FAULT_FAILED, FAULT_HANG, FAULT_LATE,
    FAULT_NOT_FINITE, GAIN, HANG_IN_ACTIVATION, ID, LATENCY, NAME, OFFLINE, sample,
};

const RATE: u32 = 48_000;
const BLOCK: usize = 128;
const SIGNAL_KILL: i32 = 9;
const SIGNAL_ABORT: i32 = 6;

/// The start of a song, for tests whose plugin does not use it.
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

/// The test plugin. Cargo builds it beside the tests, as their dependency.
fn plugin() -> PathBuf {
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    std::env::current_exe().unwrap().with_file_name(name)
}

/// Starts a host. If the first one does not start, none will, so every test
/// fails at once instead of waiting for its own.
fn start() -> Host {
    static FIRST_STARTS: OnceLock<bool> = OnceLock::new();
    assert!(
        FIRST_STARTS.get_or_init(|| start_one().is_ok()),
        "no host starts"
    );
    start_one().unwrap()
}

/// A host whose home is a folder of the tests, and not the user's.
fn start_one() -> Result<Host, HostError> {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    Host::start(program, soon())
}

fn load() -> Host {
    let mut host = start();
    host.load(&plugin(), ID, soon()).unwrap();
    host
}

/// Activates the plugin for playback. Only a block can then set its
/// parameters, so a request to set them shows that it is active.
fn play() -> (Host, Playback) {
    let mut host = load();
    let (playback, _) = host.playback(RATE, BLOCK as u32, soon()).unwrap();
    let set = host.set_parameters(&[], soon());
    assert!(matches!(set, Err(HostError::Refused(_))), "{set:?}");
    (host, playback)
}

fn on(frame: u32, note: u32, key: u8) -> Event {
    let kind = EventKind::NoteOn {
        note,
        key,
        velocity: 1.0,
    };
    Event { frame, kind }
}

fn off(frame: u32, note: u32, key: u8) -> Event {
    let kind = EventKind::NoteOff { note, key };
    Event { frame, kind }
}

fn set(id: u32, value: f64) -> Event {
    let kind = EventKind::Parameter { id, value };
    Event { frame: 0, kind }
}

/// The frame of one note with the default gain, `age` frames after it starts.
fn expected(age: u64, rate: u32, key: u8) -> Frame {
    let left = sample(age, rate, key, 1.0, DEFAULT_GAIN);
    [left, left * -0.5]
}

fn value(host: &mut Host, id: u32) -> f64 {
    let parameters = host.parameters(soon()).unwrap();
    parameters.iter().find(|p| p.id == id).unwrap().value
}

/// Activates the plugin for freezing, and checks that the plugin is told.
fn freeze(host: &mut Host, rate: u32, block: usize) -> (Offline, u32) {
    let activated = host.offline(rate, block as u32, soon()).unwrap();
    assert_eq!(value(host, OFFLINE), 1.0, "the plugin is told");
    activated
}

/// Exchanges a block once the block before it is done.
fn exchange(playback: &mut Playback, events: &[Event]) -> (Played, Vec<Frame>) {
    assert!(playback.wait_until_ready(soon()).unwrap(), "not done");
    let mut out = vec![[9.0; 2]; BLOCK];
    (playback.exchange(events, None, false, &mut out), out)
}

/// Sends the first block, before which there is none to wait for, and
/// returns the silence that it gives.
fn send_first(playback: &mut Playback, events: &[Event]) -> Vec<Frame> {
    let mut out = vec![[9.0; 2]; BLOCK];
    match playback.exchange(events, None, false, &mut out) {
        Played::Exchanged(exchanged) => {
            assert_eq!((exchanged.taken, exchanged.sent), (Taken::Nothing, Ok(())));
        }
        Played::Ended => panic!("the host has ended"),
    }
    out
}

fn taken(played: Played) -> Taken {
    match played {
        Played::Exchanged(exchanged) => exchanged.taken,
        Played::Ended => panic!("the host has ended"),
    }
}

/// Kills a process that this one started. A wrong number is refused, since
/// `kill` takes 0 for the whole group of this process.
fn kill_child(id: u32) {
    let id = id.to_string();
    let run = |program: &str, arguments: &[&str]| {
        let output = std::process::Command::new(program).args(arguments).output();
        output.unwrap()
    };
    let parent = run("ps", &["-o", "ppid=", "-p", &id]);
    let parent = String::from_utf8(parent.stdout).unwrap();
    assert!(id != "0" && id != "1", "not a child");
    assert_eq!(parent.trim(), std::process::id().to_string(), "not a child");
    assert!(run("kill", &["-KILL", &id]).status.success());
}

/// Checks the host until it does not run any more. The time that it is told
/// has passed is always zero, so this never finds a hang.
fn wait_for_end(host: &mut Host) -> Status {
    // The app's end of the channel is ready once the host has exited, which
    // a request that waits for an answer notices.
    let request = host.parameters(soon());
    assert!(matches!(request, Err(HostError::Ended(_))), "{request:?}");
    host.check(Duration::ZERO).clone()
}

/// Renders all of `frames` in blocks of `block` frames, each with the events
/// that fall in it.
fn render(offline: &mut Offline, events: &[Event], frames: usize, block: usize) -> Vec<Frame> {
    let cancel = Cancel::new().unwrap();
    let mut out = vec![[9.0; 2]; frames];
    for (index, out) in out.chunks_mut(block).enumerate() {
        let start = (index * block) as u32;
        let end = start + out.len() as u32;
        let events: Vec<_> = events
            .iter()
            .filter(|event| (start..end).contains(&event.frame))
            .map(|event| Event {
                frame: event.frame - start,
                ..*event
            })
            .collect();
        offline
            .render(&events, START, out, soon(), &cancel)
            .unwrap();
    }
    out
}

#[test]
fn offline_gives_every_expected_sample_for_all_block_sizes_and_rates() {
    const FRAMES: usize = 3000;
    for rate in [44_100, 48_000, 96_000] {
        for block in [1, 37, 128, 1024] {
            let mut host = load();
            let (mut offline, latency) = freeze(&mut host, rate, block);
            assert_eq!(latency, 0);
            let events = [
                on(5, 1, 60),
                on(700, 2, 72),
                off(1501, 1, 60),
                off(2222, 2, 72),
            ];
            let out = render(&mut offline, &events, FRAMES, block);
            for (frame, out) in (0u64..).zip(&out) {
                let mut left = 0.0;
                for (start, end, key) in [(5, 1501, 60), (700, 2222, 72)] {
                    if (start..end).contains(&frame) {
                        left += sample(frame - start, rate, key, 1.0, DEFAULT_GAIN);
                    }
                }
                assert_eq!(*out, [left, left * -0.5], "{rate} {block} {frame}");
            }
            host.shut_down(soon());
        }
    }
}

#[test]
fn a_plugin_that_does_not_render_offline_is_refused_only_for_a_freeze() {
    for (id, expected) in [
        (
            REAL_TIME_ONLY,
            "the plugin works only in real time, so it cannot be frozen",
        ),
        (
            REFUSES_OFFLINE,
            "the plugin refuses to render offline, so it cannot be frozen",
        ),
    ] {
        let mut host = start();
        host.load(&plugin(), id, soon()).unwrap();
        match host.offline(RATE, BLOCK as u32, soon()) {
            Err(HostError::Refused(reason)) => assert_eq!(reason, expected),
            other => panic!("{id}: {:?}", other.map(|_| ())),
        }
        let latency = host.latency(soon());
        assert!(matches!(latency, Err(HostError::Refused(_))), "{latency:?}");

        let mut host = start();
        host.load(&plugin(), id, soon()).unwrap();
        host.playback(RATE, BLOCK as u32, soon()).unwrap();
    }
}

#[test]
fn playback_gives_the_expected_samples_one_block_late() {
    let (_host, mut playback) = play();
    let blocks = [
        vec![on(3, 1, 60)],
        vec![],
        vec![off(100, 1, 60)],
        vec![],
        vec![],
    ];
    let mut heard = send_first(&mut playback, &blocks[0]);
    for events in &blocks[1..] {
        let (played, out) = exchange(&mut playback, events);
        assert_eq!(taken(played), Taken::Sound);
        heard.extend(out);
    }
    for (frame, heard) in (0u64..).zip(&heard) {
        let start = BLOCK as u64 + 3;
        let end = 3 * BLOCK as u64 + 100;
        let expected = if (start..end).contains(&frame) {
            expected(frame - start, RATE, 60)
        } else {
            [0.0; 2]
        };
        assert_eq!(*heard, expected, "{frame}");
    }
}

#[test]
fn a_seek_resets_the_plugin_and_drops_the_block_that_is_due() {
    let (_host, mut playback) = play();
    send_first(&mut playback, &[on(0, 1, 60)]);
    assert!(playback.wait_until_ready(soon()).unwrap());
    let mut out = [[9.0; 2]; BLOCK];
    let played = playback.exchange(&[], None, true, &mut out);
    assert_eq!((taken(played), out), (Taken::Nothing, [[0.0; 2]; BLOCK]));
    let (played, out) = exchange(&mut playback, &[]);
    assert_eq!(taken(played), Taken::Sound);
    assert_eq!(out, [[0.0; 2]; BLOCK], "the note does not sound any more");
}

#[test]
fn the_plugins_of_a_file_are_listed_and_bad_files_are_errors() {
    let mut host = start();
    let plugins = host.list(&plugin(), soon()).unwrap();
    let found: Vec<_> = plugins.iter().map(|p| (&p.id[..], &p.name[..])).collect();
    let expected: Vec<_> = LAYOUTS.iter().map(|layout| (layout.id, NAME)).collect();
    assert_eq!(found, expected);
    assert_eq!(found[0], (ID, NAME));
    // These have no list of features, an empty one, features with other
    // names that hold the word, and another feature.
    let others = [OUTPUTS, NO_FLAG, MONO_MAIN, EFFECT];
    for plugin in &plugins {
        let expected = !others.contains(&&plugin.id[..]);
        assert_eq!(plugin.instrument, expected, "{}", plugin.id);
    }

    let not_a_plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    for file in [Path::new("/nonexistent/a.clap"), &not_a_plugin] {
        let listed = host.list(file, soon());
        assert!(matches!(listed, Err(HostError::Refused(_))), "{listed:?}");
        let loaded = host.load(file, ID, soon());
        assert!(matches!(loaded, Err(HostError::Refused(_))), "{loaded:?}");
    }
    let other = host.load(&plugin(), "another.plugin", soon());
    assert!(matches!(other, Err(HostError::Refused(_))), "{other:?}");
    let early = host.save_state(soon());
    assert!(matches!(early, Err(HostError::Refused(_))), "{early:?}");
    host.load(&plugin(), ID, soon()).unwrap();
    assert_eq!(*host.check(Duration::ZERO), Status::Running);
}

/// The numbers stand for files that this test does not pass on, so the host
/// fails in any case. What it says shows which check stopped it.
#[test]
fn a_host_that_is_not_started_by_the_app_says_so_and_fails() {
    let version = VERSION.to_string();
    let other = (VERSION + 1).to_string();
    let wrong = "numbers of the files are wrong";
    let cases: [(&[&str], &str); 7] = [
        (&[], "of no use alone"),
        (&["a"], "not a number"),
        (&[&other, "3", "4", "5", "6", "7"], "different versions"),
        (&[&version, "3", "4", "5", "6"], "number of files is wrong"),
        (&[&version, "2", "900", "901", "902", "903"], wrong),
        (&[&version, "900", "901", "901", "902", "903"], wrong),
        (&[&version, "3", "900", "901", "902", "903"], "os error"),
    ];
    for (arguments, expected) in cases {
        let host = std::process::Command::new(env!("CARGO_BIN_EXE_pathos-plugin-host"))
            .args(arguments)
            .output()
            .unwrap();
        let said = String::from_utf8(host.stderr).unwrap();
        assert!(
            !host.status.success() && said.contains(expected),
            "{arguments:?}: {said}"
        );
    }
}

#[test]
fn the_host_calls_the_plugin_back_on_its_main_thread() {
    let mut host = load();
    host.playback(RATE, BLOCK as u32, soon()).unwrap();
    assert_eq!(value(&mut host, CALLBACKS), 1.0);
}

#[test]
fn the_state_and_the_parameters_survive_a_restart() {
    let (mut host, mut playback) = play();
    let first = host.process_id().unwrap();
    send_first(&mut playback, &[set(GAIN, 0.25)]);
    assert!(playback.wait_until_ready(soon()).unwrap());
    assert_eq!(value(&mut host, GAIN), 0.25);
    let state = host.save_state(soon()).unwrap();

    host.restart(soon()).unwrap();
    assert_ne!(host.process_id(), Some(first));
    assert_eq!(value(&mut host, GAIN), 0.25);
    assert_eq!(host.save_state(soon()).unwrap(), state);
    let mut out = [[9.0; 2]; BLOCK];
    let played = playback.exchange(&[on(0, 1, 60)], None, false, &mut out);
    assert_eq!((played, out), (Played::Ended, [[0.0; 2]; BLOCK]));
}

/// The host says that it restarts before the plugin is activated again,
/// which here never ends. Blocks then wait only up to the limit of a
/// restart. The time is given, not waited for.
#[test]
fn an_announced_restart_may_take_longer_than_a_hang() {
    let (mut host, mut playback) = play();
    let hangs = set(pathos_test_plugin::HANG, HANG_IN_ACTIVATION);
    send_first(&mut playback, &[hangs, set(LATENCY, 64.0)]);
    let (sleeper, _waker) = pipe().unwrap();
    let deadline = soon();
    while !host.is_restarting() {
        assert!(!deadline.has_passed(), "no restart was announced");
        let (_, status) = host.wait_and_check(&sleeper, CHECK_EVERY).unwrap();
        assert_eq!(*status, Status::Running);
    }
    exchange(&mut playback, &[]);
    assert_eq!(*host.check(HANG * 2), Status::Running, "a block waits");
    assert_eq!(*host.check(RESTART), Status::Hung);
    assert_eq!(host.process_id(), None);
}

#[test]
fn a_change_of_latency_restarts_the_plugin_and_is_reported() {
    let (mut host, mut playback) = play();
    send_first(&mut playback, &[set(LATENCY, 64.0)]);
    assert!(playback.wait_until_ready(soon()).unwrap());
    // The plugin asked for the restart while it did the block. Each answer
    // gives the host's main thread a turn, and it serves the plugin between
    // two requests that do not arrive together.
    let deadline = std::iter::repeat_with(|| host.latency(soon()).unwrap());
    assert!(deadline.take(100_000).any(|latency| latency == 64));
    host.check(Duration::ZERO);
    assert_eq!(host.take_news().restarted, Some(64));

    // The sound is late by the latency, on top of the block.
    exchange(&mut playback, &[on(0, 1, 60)]);
    let (_, out) = exchange(&mut playback, &[]);
    assert_eq!(out[63], [0.0; 2]);
    assert_eq!(out[64], expected(0, RATE, 60));

    // A state with a latency applies before the first block of a freeze.
    let state = host.save_state(soon()).unwrap();
    let mut host = load();
    host.load_state(state, soon()).unwrap();
    let (mut offline, latency) = freeze(&mut host, RATE, BLOCK);
    assert_eq!(latency, 64);
    let out = render(&mut offline, &[on(0, 1, 60)], BLOCK, BLOCK);
    assert_eq!((out[63], out[64]), ([0.0; 2], expected(0, RATE, 60)));
}

#[test]
fn a_host_that_is_killed_leaves_silence_and_a_new_one_sounds() {
    let (mut host, mut playback) = play();
    send_first(&mut playback, &[on(0, 1, 60)]);
    kill_child(host.process_id().unwrap());
    let mut out = [[9.0; 2]; BLOCK];
    for _ in 0..2 * SLOTS {
        playback.exchange(&[], None, false, &mut out);
    }
    assert_eq!(out, [[0.0; 2]; BLOCK]);
    match wait_for_end(&mut host) {
        Status::Exited(status) => assert_eq!(status.signal(), Some(SIGNAL_KILL)),
        status => panic!("{status}"),
    }
    assert_eq!(host.process_id(), None);
    assert_eq!(playback.exchange(&[], None, false, &mut out), Played::Ended);

    host.restart(soon()).unwrap();
    let (mut playback, _) = host.playback(RATE, BLOCK as u32, soon()).unwrap();
    send_first(&mut playback, &[on(0, 1, 60)]);
    let (_, out) = exchange(&mut playback, &[]);
    assert_eq!(out[0], expected(0, RATE, 60));
}

#[test]
fn a_plugin_that_crashes_ends_only_its_host() {
    let (mut host, mut playback) = play();
    send_first(&mut playback, &[set(FAULT, FAULT_CRASH)]);
    // The host can still answer until the crash, which closes its pipe.
    assert!(!playback.wait_until_ready(soon()).unwrap());
    match wait_for_end(&mut host) {
        Status::Exited(status) => assert_eq!(status.signal(), Some(SIGNAL_ABORT)),
        status => panic!("{status}"),
    }
}

#[test]
fn a_hang_gives_silence_and_the_host_is_ended() {
    let (mut host, mut playback) = play();
    send_first(&mut playback, &[set(FAULT, FAULT_HANG)]);
    let mut out = [[9.0; 2]; BLOCK];
    for sent in 1..2 * SLOTS {
        let Played::Exchanged(exchanged) = playback.exchange(&[], None, false, &mut out) else {
            panic!("the host has ended");
        };
        assert_ne!(exchanged.taken, Taken::Sound);
        assert_eq!(out, [[0.0; 2]; BLOCK]);
        let full = sent >= SLOTS;
        assert_eq!(
            exchanged.sent,
            if full { Err(NotSent::Full) } else { Ok(()) }
        );
    }
    assert_eq!(*host.check(HANG / 2), Status::Running);
    assert_eq!(*host.check(HANG / 2), Status::Hung);
    assert_eq!(host.process_id(), None);
}

#[test]
fn a_late_block_is_silence_and_no_block_is_played_out_of_place() {
    let (mut host, mut playback) = play();
    send_first(&mut playback, &[on(0, 1, 60)]);
    let (_, out) = exchange(&mut playback, &[set(FAULT, FAULT_LATE)]);
    assert_eq!(out[0], expected(0, RATE, 60));
    let mut out = [[9.0; 2]; BLOCK];
    for _ in 0..2 {
        let played = playback.exchange(&[], None, false, &mut out);
        assert_eq!((taken(played), out), (Taken::Late, [[0.0; 2]; BLOCK]));
    }
    // Saving the state lets the late block go on.
    host.save_state(soon()).unwrap();
    let (played, out) = exchange(&mut playback, &[]);
    assert_eq!(taken(played), Taken::Sound);
    // The block that is due is the fourth. The second and the third were late.
    assert_eq!(out[0], expected(3 * BLOCK as u64, RATE, 60));
}

#[test]
fn a_full_ring_loses_no_note_off() {
    let (mut host, mut playback) = play();
    send_first(&mut playback, &[on(0, 1, 60)]);
    exchange(&mut playback, &[set(FAULT, FAULT_LATE)]);
    let mut out = [[9.0; 2]; BLOCK];
    for _ in 1..SLOTS {
        playback.exchange(&[], None, false, &mut out);
    }
    let Played::Exchanged(lost) = playback.exchange(&[off(0, 1, 60)], None, false, &mut out) else {
        panic!("the host has ended");
    };
    assert_eq!(lost.sent, Err(NotSent::Full));
    host.save_state(soon()).unwrap();
    // The host does the blocks in the ring. Then a block can be sent, and it
    // stops the note before anything else.
    let sent = std::iter::repeat_with(|| {
        host.latency(soon()).unwrap();
        playback.exchange(&[], None, false, &mut out)
    })
    .take(100_000)
    .any(|played| matches!(played, Played::Exchanged(exchanged) if exchanged.sent.is_ok()));
    assert!(sent);
    let (played, out) = exchange(&mut playback, &[]);
    assert_eq!(
        (taken(played), &out[..]),
        (Taken::Sound, &[[0.0; 2]; BLOCK][..])
    );
}

#[test]
fn a_failed_block_and_one_that_is_not_finite_are_silence_and_reported() {
    let (_host, mut playback) = play();
    send_first(&mut playback, &[on(0, 1, 60)]);
    for (fault, expected) in [
        (FAULT_NOT_FINITE, Taken::NotFinite),
        (FAULT_FAILED, Taken::Failed),
    ] {
        exchange(&mut playback, &[set(FAULT, fault)]);
        let (played, out) = exchange(&mut playback, &[]);
        assert_eq!(taken(played), expected);
        assert_eq!(out, [[0.0; 2]; BLOCK]);
        let (played, out) = exchange(&mut playback, &[]);
        assert_eq!(taken(played), Taken::Sound);
        assert_ne!(out[0], [0.0; 2], "the plugin goes on");
    }
}

#[test]
fn offline_gives_an_error_for_a_crash_a_hang_a_cancel_and_a_failure() {
    let cancelled = Cancel::new().unwrap();
    cancelled.cancel();
    let goes_on = Cancel::new().unwrap();
    let short = || Deadline::after(Duration::from_millis(50));
    type IsExpected = fn(&OfflineError) -> bool;
    let cases: [(f64, Deadline, &Cancel, IsExpected); 5] = [
        (FAULT_CRASH, soon(), &goes_on, |e| {
            matches!(e, OfflineError::Ended)
        }),
        (FAULT_HANG, short(), &goes_on, |e| {
            matches!(e, OfflineError::TimedOut)
        }),
        (FAULT_HANG, soon(), &cancelled, |e| {
            matches!(e, OfflineError::Cancelled)
        }),
        (FAULT_FAILED, soon(), &goes_on, |e| {
            matches!(e, OfflineError::Failed)
        }),
        (FAULT_NOT_FINITE, soon(), &goes_on, |e| {
            matches!(e, OfflineError::NotFinite)
        }),
    ];
    for (fault, deadline, cancel, is_expected) in cases {
        let mut host = load();
        let (mut offline, _) = freeze(&mut host, RATE, BLOCK);
        let mut out = [[9.0; 2]; BLOCK];
        let mut too_long = [[0.0; 2]; BLOCK + 1];
        let invalid = offline.render(&[], START, &mut too_long, soon(), &goes_on);
        assert!(matches!(invalid, Err(OfflineError::Invalid)), "{invalid:?}");
        offline
            .render(&[], START, &mut out, soon(), &goes_on)
            .unwrap();
        let error = offline.render(&[set(FAULT, fault)], START, &mut out, deadline, cancel);
        let error = error.unwrap_err();
        assert!(is_expected(&error), "{fault}: {error:?}");
        let after = offline.render(&[], START, &mut out, soon(), &goes_on);
        assert!(
            matches!(after, Err(OfflineError::AfterAnError)),
            "{after:?}"
        );
    }
}

#[test]
fn a_host_is_activated_once_in_each_run() {
    let (mut host, _playback) = play();
    let again = host.offline(RATE, BLOCK as u32, soon());
    assert!(matches!(again, Err(HostError::WrongState(_))));
    let mut host = load();
    for (rate, frames) in [(0, 128), (RATE, 0), (RATE, u32::MAX)] {
        let refused = host.playback(rate, frames, soon());
        assert!(matches!(refused, Err(HostError::WrongState(_))));
    }
    host.playback(RATE, 128, soon()).unwrap();
}
