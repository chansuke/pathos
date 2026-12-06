//! Hosts that a test watches to find out whether a process is left. They
//! start through a script, so that their standard error is a pipe with a
//! name. Whatever a host starts has the same one, so the pipe closes only
//! once all of these processes and the test have closed it.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use pathos_plugin_ipc::app::HostProgram;
use pathos_test_plugin::HANGS;

/// Only a failure waits for all of it.
const LIMIT: Duration = Duration::from_secs(15);

pub struct Watched {
    pipe: PathBuf,
    /// Keeps the pipe open between the hosts.
    open: File,
    closed: Receiver<()>,
}

impl Watched {
    /// `on_hang` runs each time that something says that it hangs. The name
    /// is that of the test.
    pub fn new(name: &str, on_hang: impl Fn() + Send + 'static) -> Self {
        let pipe = folder().join(format!("errors-{name}-{}", std::process::id()));
        let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        let (closes, closed) = mpsc::channel();
        let errors = pipe.clone();
        thread::spawn(move || {
            let lines = BufReader::new(File::open(&errors).unwrap()).split(b'\n');
            for line in lines.map_while(Result::ok) {
                if line == HANGS.as_bytes() {
                    on_hang();
                }
            }
            closes.send(())
        });
        // This waits until the thread has opened the other end.
        let open = OpenOptions::new().write(true).open(&pipe).unwrap();
        Self { pipe, open, closed }
    }

    /// A program that starts `host`, or that hangs itself if that is empty.
    /// All of its folders are those of the tests, and not the user's.
    pub fn program(&self, host: &str) -> HostProgram {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/start-host.sh");
        let home = folder().join("home");
        let program = HostProgram::new(script)
            .env("HOME", &home)
            .env("CLAP_PATH", home.join("no-plugins"))
            // No window of a plugin opens on the desktop's display.
            .env("DISPLAY", "")
            .env("WAYLAND_DISPLAY", "")
            .env("PATHOS_HOST", host)
            .env("PATHOS_HANGS", HANGS)
            .env("PATHOS_ERRORS", &self.pipe);
        ["CONFIG", "DATA", "CACHE", "STATE"]
            .into_iter()
            .fold(program, |program, name| {
                let folder = home.join(name.to_lowercase());
                std::fs::create_dir_all(&folder).unwrap();
                program.env(format!("XDG_{name}_HOME"), folder)
            })
    }

    /// Checks that every process has ended that a host was or has started.
    pub fn check_that_all_ended(self) {
        drop(self.open);
        let closed = self.closed.recv_timeout(LIMIT);
        std::fs::remove_file(&self.pipe).unwrap();
        closed.expect("a process still runs");
    }
}

fn folder() -> &'static Path {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
}
