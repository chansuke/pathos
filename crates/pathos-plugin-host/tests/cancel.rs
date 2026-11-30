//! Cancelling a request while the host or its plugin hangs (ADR 41). What
//! hangs starts another process and says that it hangs, and then the test
//! cancels.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

mod watched;

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::PathBuf;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, Status};
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_test_plugin::ports::HANGS_ON_LOAD;

use crate::watched::Watched;

fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(15))
}

fn cancelled_by_a_hang(name: &str) -> (Watched, Cancel) {
    let cancel = Cancel::new().unwrap();
    let other = cancel.clone();
    (Watched::new(name, move || other.cancel()), cancel)
}

fn check<T>(result: Result<T, HostError>) {
    match result {
        Err(HostError::Ended(Status::Cancelled)) => {}
        other => panic!("{:?}", other.map(|_| ())),
    }
}

#[test]
fn a_cancel_ends_a_host_that_hangs_at_its_start() {
    let (watched, cancel) = cancelled_by_a_hang("start");
    let program = watched.program("");
    check(Host::start_cancellable(program, cancel, soon()));
    watched.check_that_all_ended();
}

#[test]
fn a_cancel_ends_a_host_whose_plugin_hangs_as_it_is_loaded() {
    let (watched, cancel) = cancelled_by_a_hang("load");
    let program = watched.program(env!("CARGO_BIN_EXE_pathos-plugin-host"));
    let mut host = Host::start_cancellable(program, cancel, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin: PathBuf = std::env::current_exe().unwrap().with_file_name(name);
    check(host.load(&plugin, HANGS_ON_LOAD, soon()));
    watched.check_that_all_ended();
    assert_eq!(*host.check(Duration::ZERO), Status::Cancelled);
    assert_eq!(host.process_id(), None);
}
