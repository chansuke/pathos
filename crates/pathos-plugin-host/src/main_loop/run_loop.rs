//! The wait of the main thread on macOS. CLAP's `thread-check` header says
//! that there the main thread is the program's, which gets the GUI and the
//! timer events, so a plugin can use its run loop and its main queue. This
//! waits in that run loop, in its default mode, until the wake-up pipe or a
//! file of the plugin has an event or the limit passes; the main queue runs
//! meanwhile. What has an event is then found by `files::poll`, as on Linux.
//!
//! It opens no window and starts no `NSApplication`. Once the user has opened
//! a plugin's window, the application has started, and the wait is its wait
//! for an event (`cocoa::wait`), in the same mode, which an event of the
//! window server or of `cocoa::wake` ends; each source here wakes it so.

use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::ptr;
use std::time::Duration;

use clack_extensions::posix_fd::FdFlags;
use objc2_core_foundation::{
    CFFileDescriptor, CFFileDescriptorContext, CFOptionFlags, CFRetained, CFRunLoop, CFRunLoopMode,
    CFRunLoopSource, kCFFileDescriptorReadCallBack, kCFFileDescriptorWriteCallBack,
    kCFRunLoopDefaultMode,
};

use crate::files::Watching;

/// The longest wait at once. The main thread then waits again.
const LONGEST: Duration = Duration::from_secs(3600);

fn default_mode() -> Option<&'static CFRunLoopMode> {
    // SAFETY: Core Foundation sets the constant before any code runs, and
    // never changes it.
    unsafe { kCFRunLoopDefaultMode }
}

/// Ends the run of the loop, which then returns, since it returns once it
/// has handled a source; the application's wait for an event needs one.
unsafe extern "C-unwind" fn woke(_: *mut CFFileDescriptor, _: CFOptionFlags, _: *mut c_void) {
    crate::cocoa::wake();
}

/// A number in the run loop of the thread that made it, until it is dropped.
struct Source {
    descriptor: CFRetained<CFFileDescriptor>,
    source: CFRetained<CFRunLoopSource>,
    run_loop: CFRetained<CFRunLoop>,
}

impl Source {
    fn new(fd: RawFd, run_loop: &CFRetained<CFRunLoop>) -> Option<Self> {
        let context = CFFileDescriptorContext {
            version: 0,
            info: ptr::null_mut(),
            retain: None,
            release: None,
            copyDescription: None,
        };
        // SAFETY: `woke` does nothing with its arguments, the context has no
        // information and is copied, and invalidating the descriptor does
        // not close `fd`.
        let descriptor = unsafe { CFFileDescriptor::new(None, fd, false, Some(woke), &context) }?;
        let source = CFFileDescriptor::new_run_loop_source(None, Some(&descriptor), 0)?;
        run_loop.add_source(Some(&source), default_mode());
        Some(Self {
            descriptor,
            source,
            run_loop: run_loop.clone(),
        })
    }

    /// Ends the next run of the loop when the number is ready for `events`,
    /// once.
    fn listen(&self, events: CFOptionFlags) {
        if events != 0 {
            self.descriptor.enable_call_backs(events);
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.run_loop
            .remove_source(Some(&self.source), default_mode());
        self.descriptor.invalidate();
    }
}

/// What the run loop listens for. It has no event for an error alone, which
/// the look after a wait finds.
fn events(flags: FdFlags) -> CFOptionFlags {
    let mut events = 0;
    if flags.contains(FdFlags::READ) {
        events |= kCFFileDescriptorReadCallBack;
    }
    if flags.contains(FdFlags::WRITE) {
        events |= kCFFileDescriptorWriteCallBack;
    }
    events
}

pub struct RunLoop {
    run_loop: CFRetained<CFRunLoop>,
    wake: Source,
    /// For each registration, in its order. A number that is not open has
    /// none, and the look after the next wait finds it.
    files: Vec<Option<Source>>,
    version: Option<u64>,
}

impl RunLoop {
    /// The run loop of this thread, which ends a wait when `wake` has bytes.
    pub fn new(wake: BorrowedFd<'_>) -> io::Result<Self> {
        let run_loop = CFRunLoop::current().ok_or_else(|| io::Error::other("no run loop"))?;
        let wake = Source::new(wake.as_raw_fd(), &run_loop)
            .ok_or_else(|| io::Error::other("the run loop cannot watch the wake-up pipe"))?;
        Ok(Self {
            run_loop,
            wake,
            files: Vec::new(),
            version: None,
        })
    }

    /// Runs the loop until the wake-up pipe or a file in `watching` has an
    /// event, or `limit` passes. The old sources go before new ones are
    /// made, so a number that the plugin closed and opened again is watched
    /// as the new one.
    pub fn wait(&mut self, watching: &Watching, limit: Option<Duration>) {
        if self.version != Some(watching.version) {
            self.files.clear();
            let run_loop = &self.run_loop;
            let sources = watching.list.iter().map(|w| Source::new(w.fd, run_loop));
            self.files.extend(sources);
            self.version = Some(watching.version);
        }
        self.wake.listen(kCFFileDescriptorReadCallBack);
        for (watched, source) in watching.list.iter().zip(&self.files) {
            if let Some(source) = source {
                source.listen(events(watched.flags));
            }
        }
        if crate::cocoa::started() {
            crate::cocoa::wait(limit);
            return;
        }
        let seconds = limit.map_or(LONGEST, |limit| limit.min(LONGEST));
        CFRunLoop::run_in_mode(default_mode(), seconds.as_secs_f64(), true);
    }
}
