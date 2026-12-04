//! Cancelling a request while the host or its plugin hangs (ADR 41). The host
//! starts through a script, so that its standard error is a pipe with a name.
//! What hangs starts another process and says there that it hangs. The pipe
//! closes only once both processes have ended.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, HostProgram, Status};
use pathos_plugin_ipc::wait::{Cancel, Deadline};
use pathos_test_plugin::HANGS;
use pathos_test_plugin::ports::HANGS_ON_LOAD;

const LIMIT: Duration = Duration::from_secs(15);

fn soon() -> Deadline {
    Deadline::after(LIMIT)
}

/// The script, which starts `host`, or hangs itself if that is empty. The
/// thread cancels once something hangs and then reports that the pipe closed.
fn program(name: &str, host: &str, cancel: &Cancel) -> (HostProgram, Receiver<()>) {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let home = folder.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let errors = folder.join(format!("{name}-{}", std::process::id()));
    let made = Command::new("mkfifo").arg(&errors).status().unwrap();
    assert!(made.success());

    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/start-host.sh");
    let program = HostProgram::new(script)
        .env("HOME", home)
        .env("PATHOS_HOST", host)
        .env("PATHOS_HANGS", HANGS)
        .env("PATHOS_ERRORS", &errors);
    let (closes, closed) = mpsc::channel();
    let cancel = cancel.clone();
    thread::spawn(move || {
        let lines = BufReader::new(File::open(&errors).unwrap()).lines();
        std::fs::remove_file(&errors).unwrap();
        for line in lines.map_while(Result::ok) {
            if line == HANGS {
                cancel.cancel();
            }
        }
        closes.send(())
    });
    (program, closed)
}

fn check<T>(result: Result<T, HostError>, closed: &Receiver<()>) {
    match result {
        Err(HostError::Ended(Status::Cancelled)) => {}
        other => panic!("{:?}", other.map(|_| ())),
    }
    closed.recv_timeout(LIMIT).expect("a process still runs");
}

/// The start runs on another thread, so that the test ends at its deadline
/// even if the start never looks at the deadline.
#[test]
fn a_cancel_ends_a_host_that_hangs_at_its_start() {
    let cancel = Cancel::new().unwrap();
    let (program, closed) = program("start", "", &cancel);
    let (ends, ended) = mpsc::channel();
    thread::spawn(move || {
        let started = Host::start_cancellable(program, cancel, soon());
        ends.send(started.map(|_| ()))
    });
    let started = ended.recv_timeout(LIMIT).expect("the start did not end");
    check(started, &closed);
}

#[test]
fn a_cancel_ends_a_host_whose_plugin_hangs_as_it_is_loaded() {
    let cancel = Cancel::new().unwrap();
    let binary = env!("CARGO_BIN_EXE_pathos-plugin-host");
    let (program, closed) = program("load", binary, &cancel);
    let mut host = Host::start_cancellable(program, cancel, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin: PathBuf = std::env::current_exe().unwrap().with_file_name(name);
    check(host.load(&plugin, HANGS_ON_LOAD, soon()), &closed);
    assert_eq!(*host.check(Duration::ZERO), Status::Cancelled);
    assert_eq!(host.process_id(), None);
}
