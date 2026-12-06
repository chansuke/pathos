//! Setting parameters before the activation, in the real host process
//! (ADR 41).

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::cell::RefCell;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::Path;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, HostProgram, Offline, Status};
use pathos_plugin_ipc::block::{Event, EventKind, Frame, Transport};
use pathos_plugin_ipc::message::{BadMessage, MAX_ITEMS};
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_test_plugin::ports::NO_STATE;
use pathos_test_plugin::{
    ACTIVE_FLUSHES, CALLBACKS, DEFAULT_GAIN, FAULT, FAULT_CRASH, FILE_CALLS, FLUSHES, GAIN, ID,
    LATENCY, MAIN_QUEUE_CALLS, MAX_LATENCY, MISTAKES, NO_RANGE, OFFLINE, PARAMETER_COUNT,
    PROCESS_CALLS, REUSED, REVERSED_RANGE, TIMER_CALLS, WINDOW_API, WINDOW_AROUND,
    WINDOW_AROUND_SIZE, WINDOW_DESTROYS, WINDOW_SHOWN, WINDOW_SIZE, sample,
};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const RATE: u32 = 48_000;
const BLOCK: usize = 128;
const KEY: u8 = 60;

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

fn load() -> Host {
    load_plugin(ID)
}

/// A host with a plugin of the test file, whose home is a folder of the tests.
fn load_plugin(id: &str) -> Host {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, id, soon()).unwrap();
    host
}

fn value(host: &mut Host, id: u32) -> f64 {
    let parameters = host.parameters(soon()).unwrap();
    parameters.iter().find(|p| p.id == id).unwrap().value
}

fn refusal(result: Result<(), HostError>) -> String {
    match result {
        Err(HostError::Refused(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// Renders one block with a note on its first frame, after `events`.
fn render(offline: &mut Offline, events: &[Event]) -> Vec<Frame> {
    let on = EventKind::NoteOn {
        note: 1,
        key: KEY,
        velocity: 1.0,
    };
    let on = Event { frame: 0, kind: on };
    let events = [events, &[on]].concat();
    let mut out = vec![[9.0; 2]; BLOCK];
    let cancel = Cancel::new().unwrap();
    offline
        .render(&events, START, &mut out, soon(), &cancel)
        .unwrap();
    out
}

/// Checks every frame of the block that `render` gives.
fn check(out: &[Frame], latency: usize, gain: f64) {
    for (frame, out) in out.iter().enumerate() {
        let left = match frame.checked_sub(latency) {
            Some(age) => sample(age as u64, RATE, KEY, 1.0, gain),
            None => 0.0,
        };
        assert_eq!(*out, [left, left * -0.5], "{frame}");
    }
}

/// The list says which parameters a host may not set, such as a count that
/// the plugin keeps, with the range, the default and the value of each.
#[test]
fn the_list_says_which_parameters_are_read_only() {
    let mut host = load();
    let parameters = host.parameters(soon()).unwrap();
    let read_only: Vec<_> = parameters.iter().filter(|it| it.read_only).collect();
    let ids: Vec<_> = read_only.iter().map(|it| it.id).collect();
    assert_eq!(
        ids,
        [
            CALLBACKS,
            OFFLINE,
            FLUSHES,
            PROCESS_CALLS,
            ACTIVE_FLUSHES,
            TIMER_CALLS,
            FILE_CALLS,
            MAIN_QUEUE_CALLS,
            MISTAKES,
            REUSED,
            WINDOW_API,
            WINDOW_SIZE,
            WINDOW_SHOWN,
            WINDOW_DESTROYS,
            WINDOW_AROUND,
            WINDOW_AROUND_SIZE
        ]
    );
    let gain = parameters.iter().find(|it| it.id == GAIN).unwrap();
    assert!(!gain.read_only);
    assert_eq!(gain.name, "Gain");
    let range = (gain.min, gain.max, gain.default, gain.value);
    assert_eq!(range, (0.0, 1.0, DEFAULT_GAIN, DEFAULT_GAIN));
}

#[test]
fn all_values_are_set_in_one_flush_after_the_state() {
    let mut host = load();
    host.set_parameters(&[(GAIN, 0.125), (LATENCY, 8.0)], soon())
        .unwrap();
    let state = host.save_state(soon()).unwrap();

    let mut host = load();
    host.load_state(state, soon()).unwrap();
    assert_eq!(value(&mut host, GAIN), 0.125);
    host.set_parameters(&[(GAIN, 0.5), (GAIN, 0.25)], soon())
        .unwrap();
    assert_eq!(value(&mut host, FLUSHES), 1.0);
    let (mut offline, latency) = host.offline(RATE, BLOCK as u32, soon()).unwrap();
    assert_eq!(latency, 8, "the state keeps what is not set");
    check(&render(&mut offline, &[]), 8, 0.25);
}

#[test]
fn a_latency_that_is_set_applies_from_the_first_frame() {
    let mut host = load();
    host.set_parameters(&[(LATENCY, 64.0)], soon()).unwrap();
    let (mut offline, latency) = host.offline(RATE, BLOCK as u32, soon()).unwrap();
    assert_eq!(latency, 64);
    check(&render(&mut offline, &[]), 64, DEFAULT_GAIN);

    // In the first block, it would be too late.
    let mut host = load();
    let (mut offline, latency) = host.offline(RATE, BLOCK as u32, soon()).unwrap();
    assert_eq!(latency, 0);
    let kind = EventKind::Parameter {
        id: LATENCY,
        value: 64.0,
    };
    let out = render(&mut offline, &[Event { frame: 0, kind }]);
    check(&out, 0, DEFAULT_GAIN);
    assert_eq!(host.latency(soon()).unwrap(), 0);
}

#[test]
fn one_value_that_cannot_be_set_is_refused_with_all_others() {
    let mut host = load();
    let outside = |value: &str| format!("parameter 1 cannot be {value}: it is from 0 to 1");
    let read_only = |id| format!("the plugin does not let a host set its parameter {id}");
    let unknown = |id| format!("the plugin has no parameter {id}");
    let no_range = |id| format!("the range of parameter {id} of the plugin is not valid");
    for ((id, bad), expected) in [
        ((GAIN, f64::NAN), outside("NaN")),
        ((GAIN, f64::INFINITY), outside("inf")),
        ((GAIN, f64::NEG_INFINITY), outside("-inf")),
        ((GAIN, 1.5), outside("1.5")),
        ((GAIN, -0.5), outside("-0.5")),
        ((999, 0.5), unknown(999)),
        ((u32::MAX, 0.5), unknown(u32::MAX)),
        ((OFFLINE, 1.0), read_only(OFFLINE)),
        ((CALLBACKS, 0.0), read_only(CALLBACKS)),
        ((NO_RANGE, 0.0), no_range(NO_RANGE)),
        ((REVERSED_RANGE, 0.0), no_range(REVERSED_RANGE)),
    ] {
        for values in [[(id, bad), (LATENCY, 8.0)], [(LATENCY, 8.0), (id, bad)]] {
            let refused = refusal(host.set_parameters(&values, soon()));
            assert_eq!(refused, expected);
        }
    }
    assert_eq!(value(&mut host, FLUSHES), 0.0, "the plugin got nothing");
    assert_eq!(value(&mut host, LATENCY), 0.0);

    let many = vec![(GAIN, 0.25); MAX_ITEMS + 1];
    let refused = host.set_parameters(&many, soon());
    assert!(
        matches!(refused, Err(HostError::TooLong(BadMessage::TooLong))),
        "{refused:?}"
    );
    assert_eq!(value(&mut host, FLUSHES), 0.0);
    host.set_parameters(&many[1..], soon()).unwrap();
    assert_eq!(value(&mut host, FLUSHES), 1.0);
    assert_eq!(value(&mut host, GAIN), 0.25);
}

/// An active plugin without blocks gets each group whole in one flush of its
/// audio thread, also a group larger than the host's queue, and the answer
/// comes once it has them. A group with one value that cannot be set is
/// refused whole.
#[test]
fn an_active_plugin_gets_every_group_whole_without_blocks() {
    let mut host = load();
    host.playback(RATE, BLOCK as u32, soon()).unwrap();
    let mut flushes = 0.0;
    for count in [0, 1, 1023, 1024, 1025, MAX_ITEMS] {
        let values: Vec<_> = (1..=count).map(|it| (GAIN, it as f64 / 65536.0)).collect();
        host.set_parameters(&values, soon()).unwrap();
        flushes += 1.0;
        assert_eq!(value(&mut host, ACTIVE_FLUSHES), flushes, "{count}");
        let gain = values.last().map_or(DEFAULT_GAIN, |(_, gain)| *gain);
        assert_eq!(value(&mut host, GAIN), gain, "{count}");
    }
    let refused = refusal(host.set_parameters(&[(GAIN, 0.75), (999, 0.5)], soon()));
    assert_eq!(refused, "the plugin has no parameter 999");
    assert_eq!(value(&mut host, ACTIVE_FLUSHES), flushes);
    assert_eq!(
        value(&mut host, FLUSHES),
        0.0,
        "the main thread flushed none"
    );
    assert_eq!(*host.check(Duration::ZERO), Status::Running);
}

/// A plugin that crashes after the first half of a group was sent does not
/// answer that the group was set.
#[test]
fn a_crash_while_a_group_is_set_is_not_answered_as_done() {
    let mut host = load();
    host.playback(RATE, BLOCK as u32, soon()).unwrap();
    let mut values = vec![(GAIN, 0.25); MAX_ITEMS];
    values[MAX_ITEMS / 2 + 1] = (FAULT, FAULT_CRASH);
    let result = host.set_parameters(&values, soon());
    assert!(
        matches!(result, Err(HostError::Ended(Status::Exited(_)))),
        "{result:?}"
    );
}

/// CLAP says that a host should not save and restore the values of a plugin
/// without the state extension. They are refused and not left out, so the
/// plugin does not play something else than the project says.
#[test]
fn values_are_not_restored_in_a_plugin_without_a_state() {
    let mut host = load_plugin(NO_STATE);
    let expected =
        "the plugin cannot save its state, so CLAP does not let a host restore its parameters";
    for values in [&[(GAIN, 0.25)][..], &[(GAIN, 0.25), (LATENCY, 8.0)]] {
        assert_eq!(refusal(host.set_parameters(values, soon())), expected);
    }
    assert_eq!(value(&mut host, FLUSHES), 0.0, "the plugin got nothing");
    assert_eq!(value(&mut host, GAIN), DEFAULT_GAIN);
    let refused = host.load_state(Vec::new(), soon());
    assert_eq!(refusal(refused), "the plugin has no state");

    // Without values it can be frozen, and it gets none while it is active.
    let (mut offline, latency) = host.offline(RATE, BLOCK as u32, soon()).unwrap();
    assert_eq!(latency, 0);
    assert_eq!(
        refusal(host.set_parameters(&[(GAIN, 0.25)], soon())),
        expected
    );
    check(&render(&mut offline, &[]), 0, DEFAULT_GAIN);
}

#[test]
fn the_number_of_parameters_of_a_plugin_is_limited() {
    const MOST: u32 = 1_000_000;
    for (count, works) in [(MOST, true), (MOST + 1, false), (u32::MAX, false)] {
        let mut host = load();
        let count = f64::from(count);
        host.set_parameters(&[(PARAMETER_COUNT, count)], soon())
            .unwrap();
        let set = host.set_parameters(&[(GAIN, 0.25)], soon());
        if works {
            set.unwrap();
            continue;
        }
        let expected =
            format!("the plugin has {count} parameters, and at most {MOST} are supported");
        assert_eq!(refusal(set), expected);
        assert_eq!(value(&mut host, GAIN), DEFAULT_GAIN);
    }
}

/// The largest value of a parameter, and a value in or near its range.
fn parameter() -> impl Strategy<Value = (u32, f64, f64)> {
    let parameter = prop_oneof![Just((GAIN, 1.0)), Just((LATENCY, f64::from(MAX_LATENCY))),];
    parameter.prop_flat_map(|(id, max)| {
        let value = prop_oneof![
            8 => 0.0..=max,
            1 => Just(max),
            1 => Just(0.0),
            1 => prop_oneof![Just(max.next_up()), Just(0f64.next_down())],
            1 => any::<f64>(),
        ];
        (Just(id), Just(max), value)
    })
}

#[test]
fn values_are_set_exactly_if_all_are_in_their_ranges() {
    let host = RefCell::new(load());
    let set = |parameters: Vec<(u32, f64, f64)>| {
        let mut host = host.borrow_mut();
        let values: Vec<_> = parameters.iter().map(|(id, _, set)| (*id, *set)).collect();
        let valid = parameters
            .iter()
            .all(|(_, max, set)| 0.0 <= *set && set <= max);
        let mut gain = value(&mut host, GAIN);
        let mut flushes = value(&mut host, FLUSHES);
        prop_assert_eq!(host.set_parameters(&values, soon()).is_ok(), valid);
        if valid {
            flushes += 1.0;
            let last = values.iter().rfind(|(id, _)| *id == GAIN);
            gain = last.map_or(gain, |(_, value)| *value);
        }
        prop_assert_eq!(value(&mut host, GAIN), gain);
        prop_assert_eq!(value(&mut host, FLUSHES), flushes);
        Ok(())
    };
    let parameters = prop::collection::vec(parameter(), 1..4);
    TestRunner::default().run(&parameters, set).unwrap();
}
