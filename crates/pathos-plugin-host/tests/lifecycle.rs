//! What is left after hosts and the app have ended (ADR 41). Only one test
//! runs here, since a file that another one opens would be counted.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, HostProgram, Status};
use pathos_plugin_ipc::block::{Event, EventKind};
use pathos_plugin_ipc::ring::Ring;
use pathos_plugin_ipc::wait::Deadline;
use pathos_test_plugin::{FAULT, FAULT_HANG_MAIN, HANGS, ID};

const LIMIT: Duration = Duration::from_secs(15);

fn soon() -> Deadline {
    Deadline::after(LIMIT)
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

/// Makes the host's main thread hang, in the plugin.
fn hang_the_main_thread(host: &mut Host) {
    let (mut playback, _) = host.playback(48_000, 64, soon()).unwrap();
    let fault = Event {
        frame: 0,
        kind: EventKind::Parameter {
            id: FAULT,
            value: FAULT_HANG_MAIN,
        },
    };
    playback.exchange(&[fault], None, false, &mut [[0.0; 2]; 64]);
    assert!(playback.wait_until_ready(soon()).unwrap());
    // Once a request gets no answer, the main thread hangs.
    let short = || Deadline::after(Duration::from_millis(200));
    let hangs = std::iter::repeat_with(|| host.parameters(short())).find_map(Result::err);
    assert!(matches!(hangs, Some(HostError::Ended(Status::Hung))));
}

fn open_files() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

/// Checks that this process has every page of the ring in memory, so that its
/// audio thread does not wait for one. The memory is rounded up, and nobody
/// uses what is after the ring. Linux says how much is in memory here.
fn the_ring_is_in_memory() {
    let Ok(maps) = std::fs::read_to_string("/proc/self/smaps") else {
        return;
    };
    let mut lines = maps.lines();
    assert!(lines.any(|line| line.contains("memfd:pathos-plugin ")));
    let resident = lines.find_map(|line| line.strip_prefix("Rss:")).unwrap();
    let kilobytes = resident.trim().strip_suffix(" kB").unwrap();
    let bytes = 1024 * kilobytes.parse::<usize>().unwrap();
    assert!(bytes >= size_of::<Ring>(), "{bytes}");
}

/// Whether the process exists, also if it has exited and was not reaped.
fn exists(process: u32) -> bool {
    let status = Command::new("kill")
        .args(["-0", &process.to_string()])
        .stderr(Stdio::null())
        .status();
    status.unwrap().success()
}

/// The part that the next test runs as the app. It starts a host, makes its
/// main thread hang and waits to be killed.
#[test]
#[ignore = "the other test of this file runs it as the app that is killed"]
fn the_app_that_is_killed() {
    let mut host = load();
    let (mut playback, _) = host.playback(48_000, 64, soon()).unwrap();
    let fault = Event {
        frame: 0,
        kind: EventKind::Parameter {
            id: FAULT,
            value: FAULT_HANG_MAIN,
        },
    };
    playback.exchange(&[fault], None, false, &mut [[0.0; 2]; 64]);
    assert!(playback.wait_until_ready(soon()).unwrap());
    loop {
        thread::park();
    }
}

/// Hosts that are stopped, shut down, killed for a hang
/// or restarted leave no process, open file or name of shared memory.
#[test]
fn nothing_is_left_behind_and_the_host_ends_when_the_app_dies() {
    let mut host = load();
    the_ring_is_in_memory();
    host.shut_down(soon());
    drop(host);
    let before = open_files();
    let mut processes = Vec::new();
    for round in 0..20 {
        let mut host = load();
        processes.extend(host.process_id());
        match round % 4 {
            0 => host.shut_down(soon()),
            1 => host.stop(),
            2 => {
                host.restart(soon()).unwrap();
                processes.extend(host.process_id());
            }
            _ => hang_the_main_thread(&mut host),
        }
        drop(host);
    }
    assert_eq!(processes.len(), 25);
    assert_eq!(open_files(), before);
    for process in processes {
        assert!(!exists(process), "process {process} is left");
    }
    // Linux lists the mapped memory of this process here.
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        assert!(!maps.contains("pathos-plugin ("), "memory is mapped");
    }
    if let Ok(names) = std::fs::read_dir("/dev/shm") {
        let names = names.map(|entry| entry.unwrap().file_name());
        let left = names.filter(|name| name.to_string_lossy().contains("pathos"));
        assert_eq!(left.count(), 0);
    }

    let mut app = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "the_app_that_is_killed",
            "--nocapture",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The host and the process that the plugin started have the same standard
    // error as the app. The plugin says there that the main thread hangs, and
    // it closes once all three have ended.
    let errors = BufReader::new(app.stderr.take().unwrap());
    let (sender, seen) = mpsc::channel();
    thread::spawn(move || {
        for line in errors.lines().map_while(Result::ok) {
            if line == HANGS {
                let _ = sender.send(HANGS);
            }
        }
        let _ = sender.send("closed");
    });
    let hangs = seen.recv_timeout(LIMIT);
    app.kill().unwrap();
    app.wait().unwrap();
    assert_eq!(hangs, Ok(HANGS));
    assert_eq!(
        seen.recv_timeout(LIMIT),
        Ok("closed"),
        "the host still runs"
    );
}
