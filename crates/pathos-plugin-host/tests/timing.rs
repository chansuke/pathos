//! How long the exchange with a host takes (ADR 41). It measures this machine
//! and checks nothing, so it runs only when it is asked for:
//! `cargo test --release -p pathos-plugin-host --test timing -- --ignored --nocapture`.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::Path;
use std::time::{Duration, Instant};

use pathos_plugin_ipc::app::{Host, HostProgram};
use pathos_plugin_ipc::block::{Event, EventKind};
use pathos_plugin_ipc::wait::Deadline;
use pathos_test_plugin::ID;

const BLOCKS: usize = 20_000;

fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(60))
}

#[expect(
    clippy::disallowed_methods,
    reason = "this test measures how long calls take"
)]
fn now() -> Instant {
    Instant::now()
}

/// The median, the 99th percentile and the largest value.
fn summary(mut times: Vec<Duration>) -> String {
    times.sort_unstable();
    let at = |percent: usize| times[(times.len() - 1) * percent / 100];
    format!("median {:?}, p99 {:?}, max {:?}", at(50), at(99), at(100))
}

#[test]
#[ignore = "it measures the machine and checks nothing"]
fn the_time_of_an_exchange_and_of_a_result() {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin = std::env::current_exe().unwrap().with_file_name(name);
    for block in [128usize, 256] {
        let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host"));
        let mut host = Host::start(program.env("HOME", &home), soon()).unwrap();
        host.load(&plugin, ID, soon()).unwrap();
        let (mut playback, _) = host.playback(48_000, block as u32, soon()).unwrap();
        let note = Event {
            frame: 0,
            kind: EventKind::NoteOn {
                note: 1,
                key: 60,
                velocity: 1.0,
            },
        };
        let mut out = vec![[0.0; 2]; block];
        playback.exchange(&[note], None, false, &mut out);
        let mut exchanges = Vec::with_capacity(BLOCKS);
        let mut results = Vec::with_capacity(BLOCKS);
        for _ in 0..BLOCKS {
            assert!(playback.wait_until_ready(soon()).unwrap());
            let started = now();
            playback.exchange(&[], None, false, &mut out);
            exchanges.push(started.elapsed());
            assert!(playback.wait_until_ready(soon()).unwrap());
            results.push(started.elapsed());
        }
        println!("{block} frames, exchange: {}", summary(exchanges));
        println!("{block} frames, result ready: {}", summary(results));
    }
}
