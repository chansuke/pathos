//! The limit on the state that a plugin saves, in the real host process
//! (ADR 41). It holds while the plugin writes, and a plugin that ignores a
//! failed write still gets no state.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::Path;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, HostProgram};
use pathos_plugin_ipc::message::MAX_BODY;
use pathos_plugin_ipc::wait::Deadline;
use pathos_test_plugin::{ID, STATE_EXTRA, STATE_IGNORES_ERRORS, STATE_PART};

/// The bytes of the test plugin's own state, before the extra ones.
const OWN: usize = 16;

/// Long enough for a busy machine. Only a failure waits for all of it.
fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(30))
}

fn load() -> Host {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host")).env("HOME", home);
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, ID, soon()).unwrap();
    host
}

/// Saves a state with `extra` bytes after the plugin's own, written in parts
/// of `part` bytes.
fn save(host: &mut Host, extra: usize, part: usize, ignores_errors: bool) -> Result<usize, String> {
    let values = [
        (STATE_EXTRA, extra as f64),
        (STATE_PART, part as f64),
        (STATE_IGNORES_ERRORS, f64::from(u8::from(ignores_errors))),
    ];
    host.set_parameters(&values, soon()).unwrap();
    match host.save_state(soon()) {
        Ok(state) => Ok(state.len()),
        Err(HostError::Refused(reason)) => Err(reason),
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn a_state_is_kept_up_to_the_limit_and_refused_after_it() {
    let mut host = load();
    let too_large = Err("the state of the plugin is too large".to_owned());
    let at_most = MAX_BODY - OWN;
    for (extra, part, ignores_errors, expected) in [
        (0, 0, false, Ok(OWN)),
        (1, 0, false, Ok(OWN + 1)),
        (1000, 1, false, Ok(OWN + 1000)),
        (at_most, 0, false, Ok(MAX_BODY)),
        (at_most + 1, 0, false, too_large.clone()),
        (at_most + 1, 7, false, too_large.clone()),
        // The plugin says that it saved, but a write failed.
        (at_most + 1, 0, true, too_large.clone()),
        (at_most + 1000, 1000, true, too_large.clone()),
    ] {
        let saved = save(&mut host, extra, part, ignores_errors);
        assert_eq!(saved, expected, "{extra} bytes in parts of {part}");
    }
    // The host goes on.
    assert_eq!(save(&mut host, 0, 0, false), Ok(OWN));
}
