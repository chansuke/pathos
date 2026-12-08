//! Plugins with other audio ports than one stereo output, in the real host
//! process (ADR 41). Each plugin fills its inputs and its other outputs with
//! loud values in every block. It changes the samples of its main output if
//! an input was not silent before that, if a buffer is missing or too many,
//! if two channels share samples, or if the time goes back.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pathos_plugin_ipc::app::{
    Host, HostError, HostProgram, Offline, OfflineError, Playback, Status,
};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::ring::{Played, Taken};
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_test_plugin::ports::{
    BECOMES_INPUTS, BECOMES_INPUTS_LATER, EFFECT, HANGS_ON_LOAD, INPUTS, LAYOUTS, MAIN_LATER,
    MONO_MAIN, MOST_CHANNELS, MOST_PORTS, NO_CHANNELS, NO_FLAG, NO_OUTPUT, NO_STATE, NOT_DESCRIBED,
    ONE_INPUT, OUTPUTS, REAL_TIME_ONLY, REFUSES_OFFLINE, RESTLESS, SURROUND, SURROUND_TYPE,
    TOO_MANY_CHANNELS, TOO_MANY_INPUTS, TOO_MANY_OUTPUTS, TOO_WIDE, WIDEST, layout,
};
use pathos_test_plugin::{
    DEFAULT_GAIN, FAULT, FAULT_FRAME, FAULT_PORTS, ID, PORTS, PORTS_NOW, sample,
};

const RATE: u32 = 48_000;
const KEY: u8 = 60;

const SUPPORTED: [&str; 11] = [
    ID,
    OUTPUTS,
    ONE_INPUT,
    INPUTS,
    MAIN_LATER,
    NO_FLAG,
    MONO_MAIN,
    MOST_PORTS,
    MOST_CHANNELS,
    BECOMES_INPUTS,
    BECOMES_INPUTS_LATER,
];

/// The start of a song, for tests whose plugin does not use it.
const START: Transport = Transport {
    beats: 0.0,
    seconds: 0.0,
    tempo: 120.0,
    playing: true,
};

/// Those that another test loads.
const ELSEWHERE: [&str; 5] = [
    NO_STATE,
    RESTLESS,
    REAL_TIME_ONLY,
    REFUSES_OFFLINE,
    HANGS_ON_LOAD,
];

/// Long enough for a busy machine. Only a failure waits for all of it.
fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(15))
}

fn plugin() -> PathBuf {
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    std::env::current_exe().unwrap().with_file_name(name)
}

/// A host whose home is a folder of the tests, and not the user's.
fn start() -> Host {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    Host::start(program, soon()).unwrap()
}

fn load(id: &str) -> Host {
    let mut host = start();
    host.load(&plugin(), id, soon()).unwrap();
    host
}

fn on() -> Event {
    let kind = EventKind::NoteOn {
        note: 1,
        key: KEY,
        velocity: 1.0,
    };
    Event { frame: 0, kind }
}

/// Sets the parameter to the layout.
fn change(parameter: u32, id: &str) -> Event {
    let kind = EventKind::Parameter {
        id: parameter,
        value: layout(id) as f64,
    };
    Event { frame: 0, kind }
}

/// The frame of the note, `age` frames after it starts.
fn expected(id: &str, age: usize) -> Frame {
    let left = sample(age as u64, RATE, KEY, 1.0, DEFAULT_GAIN);
    if id == MONO_MAIN {
        [left; 2]
    } else {
        [left, left * -0.5]
    }
}

fn render(offline: &mut Offline, events: &[Event], out: &mut [Frame]) -> Result<(), OfflineError> {
    offline.render(events, START, out, soon(), &Cancel::new().unwrap())
}

/// Exchanges a block once the block before it is done.
fn exchange(playback: &mut Playback, events: &[Event], frames: usize) -> (Taken, Vec<Frame>) {
    assert!(playback.wait_until_ready(soon()).unwrap(), "not done");
    send(playback, events, frames)
}

/// Exchanges a block at once, when no block is due or the one that is due
/// is done.
fn send(playback: &mut Playback, events: &[Event], frames: usize) -> (Taken, Vec<Frame>) {
    let mut out = vec![[9.0; 2]; frames];
    match playback.exchange(events, None, false, &mut out) {
        Played::Exchanged(exchanged) => {
            assert_eq!(exchanged.sent, Ok(()));
            (exchanged.taken, out)
        }
        Played::Ended => panic!("the host has ended"),
    }
}

/// Checks the note from its start, in three blocks.
fn check_playback(playback: &mut Playback, id: &str, frames: usize) {
    send(playback, &[on()], frames);
    for block in 0..3 {
        let (taken, out) = exchange(playback, &[], frames);
        assert_eq!(taken, Taken::Sound, "{id}");
        for (frame, out) in out.iter().enumerate() {
            let age = block * frames + frame;
            assert_eq!(*out, expected(id, age), "{id} {frames} {age}");
        }
    }
}

/// Waits until the host has restarted the plugin. Each answer gives the
/// host's main thread a turn, and it serves the plugin between two requests
/// that do not arrive together.
fn wait_for_restart(host: &mut Host) -> Result<(), HostError> {
    for _ in 0..100_000 {
        host.latency(soon())?;
        host.check(Duration::ZERO);
        if host.take_news().restarted.is_some() {
            return Ok(());
        }
    }
    panic!("the plugin is not restarted");
}

/// Checks that the host ends with a failure. A request that arrives while its
/// main thread exits makes the thread that reads requests kill the process,
/// so the failure is an exit status or a signal.
fn check_that_it_ends(host: &mut Host) {
    match wait_for_restart(host) {
        Err(HostError::Ended(Status::Exited(status))) => assert!(!status.success()),
        restarted => panic!("{restarted:?}"),
    }
}

#[test]
fn offline_gives_the_exact_main_output_of_every_layout_with_silent_inputs() {
    for id in SUPPORTED {
        for max_frames in [37, 128, 1024] {
            let mut host = load(id);
            let (mut offline, _) = host.offline(RATE, max_frames, soon()).unwrap();
            let mut age = 0;
            // Shorter blocks than the largest one, and longer ones after them.
            for frames in [1, 5, 37, 2, 128, 64, 1024, 1] {
                let mut out = vec![[9.0; 2]; frames.min(max_frames as usize)];
                let events = if age == 0 { &[on()][..] } else { &[] };
                render(&mut offline, events, &mut out).unwrap();
                for out in out {
                    assert_eq!(out, expected(id, age), "{id} {max_frames} {age}");
                    age += 1;
                }
            }
        }
    }
}

/// A song starts a call of the plugin's process, which gets its own frames of
/// every buffer. The last call has one frame.
#[test]
fn each_call_of_a_block_gets_its_frames_of_every_port() {
    let song = |frame| Event {
        frame,
        kind: EventKind::Song(START),
    };
    for id in SUPPORTED {
        let mut host = load(id);
        let (mut offline, _) = host.offline(RATE, 128, soon()).unwrap();
        let mut age = 0;
        for block in 0..2 {
            let events = [on(), song(1), song(37), song(127)];
            let events = if block == 0 {
                &events[..]
            } else {
                &events[1..]
            };
            let mut out = vec![[9.0; 2]; 128];
            render(&mut offline, events, &mut out).unwrap();
            for out in out {
                assert_eq!(out, expected(id, age), "{id} {age}");
                age += 1;
            }
        }
    }
}

/// The plugin changes its ports in the second of three calls, which CLAP
/// forbids, so the whole block fails, also its first call.
#[test]
fn a_change_of_the_ports_in_a_call_fails_its_whole_block() {
    let mut host = load(ID);
    let fault = [(FAULT, FAULT_PORTS), (FAULT_FRAME, 300.0)];
    host.set_parameters(&fault, soon()).unwrap();
    let (mut playback, _) = host.playback(RATE, 512, soon()).unwrap();
    let song = |frame| Event {
        frame,
        kind: EventKind::Song(START),
    };
    send(&mut playback, &[on(), song(200), song(400)], 512);
    let (taken, out) = exchange(&mut playback, &[], 512);
    assert_eq!(taken, Taken::Failed);
    assert_eq!(out, vec![[0.0; 2]; 512]);
}

#[test]
fn playback_gives_the_exact_main_output_of_every_layout_with_silent_inputs() {
    for id in SUPPORTED {
        for frames in [1, 64, 512] {
            let mut host = load(id);
            let (mut playback, _) = host.playback(RATE, frames as u32, soon()).unwrap();
            check_playback(&mut playback, id, frames);
        }
    }
}

#[test]
fn a_plugin_that_is_not_supported_is_refused_with_the_reason() {
    let memory = "the audio ports of the plugin need more than 64 MiB";
    let no_notes = "the plugin takes no notes, so it is not an instrument";
    let no_output = "the plugin has no audio output";
    let only = |what| {
        format!("only mono and stereo are supported, and the main output of this plugin has {what}")
    };
    let limit = |what: &str, limit| format!("{what}, and at most {limit} are supported");
    let cases = [
        (SURROUND, only("6 channels")),
        (SURROUND_TYPE, only("another type")),
        (NO_CHANNELS, only("0 channels")),
        (NO_OUTPUT, no_output.to_owned()),
        (
            NOT_DESCRIBED,
            "the plugin does not describe its audio output 2".to_owned(),
        ),
        (
            TOO_MANY_INPUTS,
            limit("the plugin has 257 audio inputs", 256),
        ),
        (
            TOO_MANY_OUTPUTS,
            limit("the plugin has 257 audio outputs", 256),
        ),
        (
            TOO_WIDE,
            limit("audio output 2 of the plugin has 65 channels", 64),
        ),
        (
            WIDEST,
            limit("audio input 1 of the plugin has 4294967295 channels", 64),
        ),
        (TOO_MANY_CHANNELS, memory.to_owned()),
        (EFFECT, no_notes.to_owned()),
    ];
    // Every plugin of the file is loaded by a test.
    let loaded = SUPPORTED.len() + cases.len() + ELSEWHERE.len();
    assert_eq!(loaded, LAYOUTS.len());
    let mut host = start();
    for (id, expected) in cases {
        match host.load(&plugin(), id, soon()) {
            Err(HostError::Refused(reason)) => assert_eq!(reason, expected, "{id}"),
            loaded => panic!("{id}: {loaded:?}"),
        }
    }
    // The host still loads another plugin.
    host.load(&plugin(), ID, soon()).unwrap();
}

#[test]
fn ports_that_change_before_the_activation_are_read_again() {
    let mut state = load(ID).save_state(soon()).unwrap();
    let place = state.len() - size_of::<u32>();
    let mut with_layout = |id| {
        let layout = u32::try_from(layout(id)).unwrap();
        state[place..].copy_from_slice(&layout.to_le_bytes());
        state.clone()
    };
    let mut host = load(ID);
    host.load_state(with_layout(MOST_PORTS), soon()).unwrap();
    let (mut playback, _) = host.playback(RATE, 64, soon()).unwrap();
    check_playback(&mut playback, MOST_PORTS, 64);

    let mut host = load(ID);
    host.load_state(with_layout(NO_OUTPUT), soon()).unwrap();
    match host.offline(RATE, 64, soon()) {
        Err(HostError::Refused(reason)) => assert_eq!(reason, "the plugin has no audio output"),
        activated => panic!("{:?}", activated.map(|_| ())),
    }
}

#[test]
fn a_plugin_that_always_changes_its_ports_during_the_activation_is_refused() {
    match load(RESTLESS).playback(RATE, 64, soon()) {
        Err(HostError::Refused(reason)) => assert_eq!(
            reason,
            "the plugin changes its audio ports each time that it is activated"
        ),
        activated => panic!("{:?}", activated.map(|_| ())),
    }
}

/// The first change happens while the plugin is inactive, as CLAP requires.
/// The second one breaks this rule, so the host restarts the plugin for it.
#[test]
fn ports_that_change_in_playback_are_read_again_at_a_restart() {
    for parameter in [PORTS, PORTS_NOW] {
        for id in [MONO_MAIN, INPUTS, MOST_PORTS] {
            let mut host = load(OUTPUTS);
            let (mut playback, _) = host.playback(RATE, 64, soon()).unwrap();
            send(&mut playback, &[change(parameter, id)], 64);
            assert!(playback.wait_until_ready(soon()).unwrap());
            wait_for_restart(&mut host).unwrap();
            check_playback(&mut playback, id, 64);
        }
    }
}

#[test]
fn ports_that_are_not_supported_after_a_restart_end_the_host() {
    let mut host = load(OUTPUTS);
    let (mut playback, _) = host.playback(RATE, 64, soon()).unwrap();
    send(&mut playback, &[change(PORTS, SURROUND)], 64);
    check_that_it_ends(&mut host);
}

#[test]
fn ports_that_change_in_a_freeze_fail_it() {
    let mut host = load(OUTPUTS);
    let (mut offline, _) = host.offline(RATE, 64, soon()).unwrap();
    let mut out = [[0.0; 2]; 64];
    render(&mut offline, &[change(PORTS_NOW, INPUTS)], &mut out).unwrap();
    // A block can be done before the plugin gets its main thread.
    let error = std::iter::repeat_with(|| render(&mut offline, &[], &mut out))
        .take(100_000)
        .find_map(Result::err);
    let error = error.unwrap();
    assert!(
        matches!(error, OfflineError::Failed | OfflineError::Ended),
        "{error:?}"
    );
    check_that_it_ends(&mut host);
}
