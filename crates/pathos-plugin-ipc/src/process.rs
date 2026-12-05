//! Starting the host's process with the files it inherits, and ending it
//! together with everything it started.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};

use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus, getpgrp, getpid, kill_current_process_group,
    kill_process, kill_process_group, waitid,
};

use crate::channel::Channel;
use crate::memory::SharedRing;
use crate::message::VERSION;
use crate::wait::{Sleeper, Waker};

/// The number of files that a host inherits.
const FILES: usize = 5;

/// What a host gets from the app, in the order of its arguments, which are
/// the version and the numbers of the files.
#[derive(Debug)]
pub struct Inherited<File> {
    pub control: File,
    pub memory: File,
    /// Wakes the host's audio thread.
    pub sleeper: File,
    /// The other end of `sleeper`, with which the host's main thread wakes
    /// its audio thread.
    pub waker: File,
    /// Tells the app that a block is done.
    pub done: File,
}

/// The same, in the host, ready to use.
pub struct HostEnds {
    pub control: Channel,
    pub ring: SharedRing,
    pub sleeper: Sleeper,
    pub waker: Waker,
    pub done: Waker,
}

/// A host's process, which leads a process group of its own. Dropping it
/// ends every process of the group and reaps the host.
#[derive(Debug)]
pub(crate) struct Process {
    child: Child,
    ended: Option<ExitStatus>,
}

impl Process {
    /// Starts `command` with `files`. Its standard input is empty and what it
    /// prints to the standard output is dropped, since the app may use its own.
    pub fn start(command: &mut Command, files: &Inherited<BorrowedFd<'_>>) -> io::Result<Self> {
        let files = [
            files.control,
            files.memory,
            files.sleeper,
            files.waker,
            files.done,
        ]
        .map(|file| file.as_raw_fd());
        command
            .arg(VERSION.to_string())
            .args(files.map(|file| file.to_string()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0);
        // Only the new process keeps its copies of the files open, so
        // another program that the app starts does not get them.
        let keep_open = move || {
            for file in files {
                // SAFETY: the caller of `start` borrows these files until
                // `spawn` has returned, and the new process has copies.
                let file = unsafe { BorrowedFd::borrow_raw(file) };
                fcntl_setfd(file, FdFlags::empty())?;
            }
            Ok(())
        };
        // SAFETY: the closure runs in a process with one thread, between
        // `fork` and `exec`. It makes only system calls that are safe there,
        // and it takes no lock and allocates nothing.
        unsafe { command.pre_exec(keep_open) };
        let child = command.spawn()?;
        Ok(Self { child, ended: None })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    fn pid(&self) -> Option<Pid> {
        i32::try_from(self.child.id()).ok().and_then(Pid::from_raw)
    }

    /// Whether the process has exited. It does not reap it, so that its
    /// number, which is also that of its group, stays in use until
    /// [`end`](Self::end).
    pub fn has_exited(&self) -> io::Result<bool> {
        if self.ended.is_some() {
            return Ok(true);
        }
        let Some(pid) = self.pid() else {
            return Ok(false);
        };
        let options = WaitIdOptions::EXITED
            .union(WaitIdOptions::NOHANG)
            .union(WaitIdOptions::NOWAIT);
        Ok(waitid(WaitId::Pid(pid), options)?.is_some_and(|status| is_exit(&status)))
    }

    /// Kills every process of the group and reaps the host. The status is
    /// the host's own if it had exited before.
    pub fn end(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.ended {
            return Ok(status);
        }
        if let Some(pid) = self.pid() {
            // It fails when no process is left to kill. The host has not
            // been reaped, so the number cannot be that of another group.
            let _ = kill_process_group(pid, Signal::KILL);
        }
        let status = self.child.wait()?;
        self.ended = Some(status);
        Ok(status)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // A drop cannot report an error, and nothing else can end it.
        let _ = self.end();
    }
}

/// Whether a process with this status has exited. `waitid` on macOS reports a
/// stopped process too, even if it is asked only for those that have exited:
/// in its kernel, `WSTOPPED` is a mask that has the bit of `WEXITED`.
fn is_exit(status: &WaitIdStatus) -> bool {
    status.exited() || status.killed() || status.dumped()
}

/// Opens what the app passed to this process, in a host. `arguments` are
/// those after the name of the program. Call it once, before anything else
/// opens a file.
pub fn inherit(arguments: impl Iterator<Item = OsString>) -> io::Result<HostEnds> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
    let numbers: Option<Vec<i32>> = arguments.map(|text| text.to_str()?.parse().ok()).collect();
    let numbers = numbers.ok_or_else(|| invalid("an argument is not a number"))?;
    let Some((&version, files)) = numbers.split_first() else {
        return Err(invalid("pathos starts this program; it is of no use alone"));
    };
    if version != i32::from(VERSION) {
        return Err(invalid("the app and the host have different versions"));
    }
    let files: [RawFd; FILES] = files
        .try_into()
        .map_err(|_| invalid("the number of files is wrong"))?;
    let mut sorted = files;
    sorted.sort_unstable();
    // The first three are the standard input, output and error.
    if sorted[0] < 3 || sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("the numbers of the files are wrong"));
    }
    for file in files {
        // SAFETY: the number is not negative, and the borrow ends before
        // anything can close the file. If it is not open, the calls fail.
        let file = unsafe { BorrowedFd::borrow_raw(file) };
        // A program that a plugin starts must not keep the files open.
        fcntl_setfd(file, fcntl_getfd(file)?.union(FdFlags::CLOEXEC))?;
    }
    // SAFETY: each file is open, as the calls above have shown. The app
    // opened it for this process alone, each number occurs once, and this
    // function is called once and first, so nothing else owns the file.
    let [control, memory, sleeper, waker, done] =
        files.map(|file| unsafe { OwnedFd::from_raw_fd(file) });
    Ok(HostEnds {
        control: control.try_into()?,
        ring: SharedRing::map(memory)?,
        sleeper: sleeper.into(),
        waker: waker.into(),
        done: done.into(),
    })
}

/// Ends this process at once, in a host whose app is gone, together with what
/// the plugin started. It runs no code of the plugin, which may hang.
pub fn end_now() -> ! {
    if getpgrp() == getpid() {
        let _ = kill_current_process_group(Signal::KILL);
    }
    let _ = kill_process(getpid(), Signal::KILL);
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    /// Runs a script until it exits or stops, and leaves it to be reaped.
    fn run(script: &str) -> (Process, WaitIdStatus) {
        let mut command = Command::new("sh");
        let child = command.args(["-c", script]).process_group(0).spawn();
        let process = Process {
            child: child.unwrap(),
            ended: None,
        };
        let pid = process.pid().unwrap();
        let options = WaitIdOptions::EXITED
            .union(WaitIdOptions::STOPPED)
            .union(WaitIdOptions::NOWAIT);
        let (sender, receiver) = mpsc::channel();
        // On macOS a status holds a pointer, so it cannot be sent to another
        // thread. `NOWAIT` keeps it, so it is read again here.
        thread::spawn(move || sender.send(waitid(WaitId::Pid(pid), options).is_ok()));
        let waited = receiver.recv_timeout(Duration::from_secs(30));
        assert!(waited.expect("it neither exits nor stops"));
        let options = options.union(WaitIdOptions::NOHANG);
        let status = waitid(WaitId::Pid(pid), options).unwrap();
        (process, status.expect("the status is kept"))
    }

    #[test]
    fn a_stopped_process_has_not_exited() {
        let (process, status) = run("kill -STOP $$");
        assert!(status.stopped(), "{status:?}");
        // Linux does not report it to `has_exited`, so this checks the rule
        // there too.
        assert!(!is_exit(&status), "{status:?}");
        assert!(!process.has_exited().unwrap(), "{status:?}");
    }

    #[test]
    fn a_process_that_exits_or_is_killed_has_exited() {
        for script in ["exit 3", "kill -KILL $$"] {
            let (process, status) = run(script);
            assert!(process.has_exited().unwrap(), "{script}: {status:?}");
        }
    }
}
