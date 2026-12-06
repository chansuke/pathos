//! What the plugin may ask of the host. Each request only sets a flag and
//! wakes the main thread, so it is safe on any thread, as CLAP requires, and
//! nothing calls back into the plugin from within its own call. Timers and
//! files are registered only on the main thread, which calls them.

use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread::{self, ThreadId};

use clack_extensions::audio_ports::{AudioPortRescanFlags, HostAudioPorts, HostAudioPortsImpl};
use clack_extensions::gui::{GuiSize, HostGui, HostGuiImpl};
use clack_extensions::latency::{HostLatency, HostLatencyImpl};
use clack_extensions::note_ports::{
    HostNotePorts, HostNotePortsImpl, NoteDialects, NotePortRescanFlags,
};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags,
};
use clack_extensions::posix_fd::{FdFlags, HostPosixFd, HostPosixFdImpl};
use clack_extensions::state::{HostState, HostStateImpl};
use clack_extensions::thread_check::{HostThreadCheck, HostThreadCheckImpl};
use clack_extensions::timer::{HostTimer, HostTimerImpl, TimerId};
use clack_host::prelude::*;
use pathos_plugin_ipc::wait::Waker;

use crate::files::{self, Files};
use crate::main_loop::now;
use crate::timers::Timers;
use crate::window;

thread_local! {
    static IS_AUDIO_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as the plugin's audio thread.
pub fn become_audio_thread() {
    IS_AUDIO_THREAD.set(true);
}

/// What the plugin has asked for and the main thread has not handled.
#[derive(Debug)]
pub struct Asked {
    main: ThreadId,
    /// Wakes the main loop.
    waker: Waker,
    /// To call `on_main_thread`.
    pub callback: AtomicBool,
    /// To be deactivated and activated again.
    pub restart: AtomicBool,
    /// To flush its parameters.
    pub flush: AtomicBool,
    /// Whether its audio ports changed since the host began to read them.
    pub ports_changed: AtomicBool,
    /// Whether it rescanned its parameters.
    pub parameters_changed: AtomicBool,
    /// Whether it changed something that it did not report as a value.
    pub state_changed: AtomicBool,
    /// What it asked of its window.
    pub window: WindowAsked,
}

/// What the plugin asked of its window, which only the main thread does.
/// Each is the latest of its kind, so no request can fill a queue, and a
/// close is never lost.
#[derive(Debug, Default)]
pub struct WindowAsked {
    /// The size that it asked for, as `GuiSize::pack_to_u64`, or 0.
    pub size: AtomicU64,
    /// [`SHOW`] or [`HIDE`], whichever came last, or 0.
    pub visible: AtomicU8,
    /// Whether it can resize, or how, may have changed.
    pub hints: AtomicBool,
    /// [`HIDDEN`] if it closed its window, or [`DESTROYED`] if it destroyed
    /// it too, which wins.
    pub closed: AtomicU8,
}

pub const SHOW: u8 = 1;
pub const HIDE: u8 = 2;
pub const HIDDEN: u8 = 1;
pub const DESTROYED: u8 = 2;

impl WindowAsked {
    /// Forgets what was asked of a window before the next one.
    pub fn clear(&self) {
        self.size.store(0, Ordering::Release);
        self.visible.store(0, Ordering::Release);
        self.hints.store(false, Ordering::Release);
        self.closed.store(0, Ordering::Release);
    }
}

impl Asked {
    /// The thread that calls this is the plugin's main thread, and `waker`
    /// wakes its loop.
    pub fn new(waker: Waker) -> Arc<Self> {
        Arc::new(Self {
            main: thread::current().id(),
            waker,
            callback: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            flush: AtomicBool::new(false),
            ports_changed: AtomicBool::new(false),
            parameters_changed: AtomicBool::new(false),
            state_changed: AtomicBool::new(false),
            window: WindowAsked::default(),
        })
    }

    fn set(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        self.wake_main();
    }

    /// Wakes the main thread, which then looks for work. Neither waits nor
    /// allocates, so the audio thread may call it.
    pub fn wake_main(&self) {
        self.waker.wake();
    }

    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main
    }
}

/// Whether a flag was set. It is not set any more.
pub fn take(flag: &AtomicBool) -> bool {
    flag.swap(false, Ordering::AcqRel)
}

/// The callbacks that any thread may make.
pub struct Shared(pub Arc<Asked>);

impl SharedHandler<'_> for Shared {
    fn request_restart(&self) {
        self.0.set(&self.0.restart);
    }

    /// The host processes every block and never lets the plugin sleep.
    fn request_process(&self) {}

    fn request_callback(&self) {
        self.0.set(&self.0.callback);
    }
}

impl HostParamsImplShared for Shared {
    fn request_flush(&self) {
        self.0.set(&self.0.flush);
    }
}

/// CLAP lets a plugin ask these on any thread, also inside another call, so
/// each is kept for the main thread, which does it after the call.
impl HostGuiImpl for Shared {
    fn resize_hints_changed(&self) {
        self.0.set(&self.0.window.hints);
    }

    fn request_resize(&self, size: GuiSize) -> Result<(), HostError> {
        let size = window::asked(size).ok_or(HostError::Message("the size is not valid"))?;
        self.0
            .window
            .size
            .store(size.pack_to_u64(), Ordering::Release);
        self.0.wake_main();
        Ok(())
    }

    fn request_show(&self) -> Result<(), HostError> {
        self.0.window.visible.store(SHOW, Ordering::Release);
        self.0.wake_main();
        Ok(())
    }

    fn request_hide(&self) -> Result<(), HostError> {
        self.0.window.visible.store(HIDE, Ordering::Release);
        self.0.wake_main();
        Ok(())
    }

    fn closed(&self, was_destroyed: bool) {
        let closed = if was_destroyed { DESTROYED } else { HIDDEN };
        self.0.window.closed.fetch_max(closed, Ordering::AcqRel);
        self.0.wake_main();
    }
}

impl HostThreadCheckImpl for Shared {
    fn is_main_thread(&self) -> bool {
        self.0.is_main_thread()
    }

    fn is_audio_thread(&self) -> bool {
        IS_AUDIO_THREAD.get()
    }
}

/// The callbacks that only the main thread may make.
pub struct MainThread {
    pub asked: Arc<Asked>,
    /// Whether the plugin is in its `activate`, the only time at which its
    /// latency may change.
    pub activating: Cell<bool>,
    pub timers: RefCell<Timers>,
    pub files: RefCell<Files>,
}

impl MainThread {
    pub fn new(asked: Arc<Asked>) -> Self {
        Self {
            asked,
            activating: false.into(),
            timers: RefCell::default(),
            files: RefCell::default(),
        }
    }

    /// Refuses a call that CLAP allows only on the main thread, on another
    /// one, since the lists are the main thread's.
    fn on_main_thread(&self) -> Result<(), HostError> {
        if self.asked.is_main_thread() {
            Ok(())
        } else {
            Err(HostError::Message("not on the main thread"))
        }
    }
}

fn done(done: bool, refused: &'static str) -> Result<(), HostError> {
    done.then_some(()).ok_or(HostError::Message(refused))
}

impl MainThreadHandler<'_> for MainThread {}

impl HostTimerImpl for MainThread {
    fn register_timer(&self, period_ms: u32) -> Result<TimerId, HostError> {
        self.on_main_thread()?;
        let id = self.timers.borrow_mut().register(period_ms, now());
        id.map(TimerId).ok_or(HostError::Message("too many timers"))
    }

    fn unregister_timer(&self, TimerId(id): TimerId) -> Result<(), HostError> {
        self.on_main_thread()?;
        done(self.timers.borrow_mut().unregister(id), "no such timer")
    }
}

impl HostPosixFdImpl for MainThread {
    fn register_fd(&self, fd: RawFd, flags: FdFlags) -> Result<(), HostError> {
        self.on_main_thread()?;
        let registered = self
            .files
            .borrow_mut()
            .register(fd, flags, files::is_open(fd));
        done(registered, "the file cannot be registered")
    }

    fn modify_fd(&self, fd: RawFd, flags: FdFlags) -> Result<(), HostError> {
        self.on_main_thread()?;
        done(self.files.borrow_mut().modify(fd, flags), "no such file")
    }

    fn unregister_fd(&self, fd: RawFd) -> Result<(), HostError> {
        self.on_main_thread()?;
        done(self.files.borrow_mut().unregister(fd), "no such file")
    }
}

impl HostLatencyImpl for MainThread {
    /// The host reads the latency after each activation, so a change during
    /// one needs nothing more. At any other time, it needs a restart.
    fn changed(&self) {
        if !self.activating.get() {
            self.asked.set(&self.asked.restart);
        }
    }
}

impl HostStateImpl for MainThread {
    fn mark_dirty(&self) {
        self.asked.set(&self.asked.state_changed);
    }
}

impl HostParamsImplMainThread for MainThread {
    /// Any rescan changes the list that the host keeps. One of the values,
    /// the ranges or the list may also change what the plugin plays, so it
    /// is a change of the state. CLAP lets a plugin rescan the whole list
    /// only while it is inactive, so an active one is started again.
    fn rescan(&self, flags: ParamRescanFlags) {
        let changes = ParamRescanFlags::VALUES | ParamRescanFlags::INFO | ParamRescanFlags::ALL;
        if flags.intersects(changes) {
            self.asked.set(&self.asked.state_changed);
        }
        if flags.requires_restart() {
            self.asked.set(&self.asked.restart);
        }
        self.asked.set(&self.asked.parameters_changed);
    }

    /// The host keeps nothing about a parameter that it could clear.
    fn clear(&self, _id: ClapId, _flags: ParamClearFlags) {}
}

/// The host reads the ports before each activation, and CLAP lets the plugin
/// change them only while it is inactive, so an allowed change needs nothing
/// more. The flag tells the host about any other one. Names are not used.
impl HostAudioPortsImpl for MainThread {
    fn is_rescan_flag_supported(&self, flag: AudioPortRescanFlags) -> bool {
        !flag.is_empty()
    }

    fn rescan(&self, flags: AudioPortRescanFlags) {
        if flags.requires_deactivate() {
            self.asked.set(&self.asked.ports_changed);
        }
    }
}

/// The host reads these ports before each activation too.
impl HostNotePortsImpl for MainThread {
    fn supported_dialects(&self) -> NoteDialects {
        NoteDialects::CLAP | NoteDialects::MIDI
    }

    fn rescan(&self, _flags: NotePortRescanFlags) {}
}

pub struct Callbacks;

impl HostHandlers for Callbacks {
    type Shared<'a> = Shared;
    type MainThread<'a> = MainThread;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Shared) {
        builder
            .register::<HostAudioPorts>()
            .register::<HostGui>()
            .register::<HostLatency>()
            .register::<HostNotePorts>()
            .register::<HostParams>()
            .register::<HostPosixFd>()
            .register::<HostState>()
            .register::<HostThreadCheck>()
            .register::<HostTimer>();
    }
}

/// The allocations and frees of the threads that are a plugin's audio thread.
#[cfg(test)]
pub mod allocations {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::AtomicUsize;

    use super::{IS_AUDIO_THREAD, Ordering};

    static COUNT: AtomicUsize = AtomicUsize::new(0);

    pub fn start_again() {
        COUNT.store(0, Ordering::SeqCst);
    }

    pub fn count() -> usize {
        COUNT.load(Ordering::SeqCst)
    }

    struct Counting;

    fn add() {
        // `try_with` because the allocator also runs while thread locals are
        // being torn down.
        if IS_AUDIO_THREAD.try_with(|is| is.get()).unwrap_or(false) {
            COUNT.fetch_add(1, Ordering::SeqCst);
        }
    }

    // SAFETY: it forwards every call to the system allocator.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            add();
            // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            add();
            // SAFETY: `pointer` came from this allocator, which is `System`'s.
            unsafe { System.dealloc(pointer, layout) }
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            add();
            // SAFETY: `pointer` came from this allocator, which is `System`'s.
            unsafe { System.realloc(pointer, layout, size) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsFd, AsRawFd};
    use std::time::Duration;

    use pathos_plugin_ipc::wait::{Sleeper, pipe};

    use super::*;

    fn woken(sleeper: &Sleeper) -> bool {
        let found = files::poll(sleeper.as_fd(), None, &[], Some(Duration::ZERO)).unwrap();
        found.woken && sleeper.sleep().unwrap()
    }

    #[test]
    fn each_request_and_a_wake_up_wake_the_main_loop() {
        let (main, sleeper) = main_thread();
        assert!(!woken(&sleeper));
        let shared = Shared(main.asked.clone());
        let requests: [(&dyn Fn(), &AtomicBool); 6] = [
            (&|| shared.request_restart(), &main.asked.restart),
            (&|| shared.request_callback(), &main.asked.callback),
            (&|| shared.request_flush(), &main.asked.flush),
            (
                &|| HostStateImpl::mark_dirty(&main),
                &main.asked.state_changed,
            ),
            (&|| HostLatencyImpl::changed(&main), &main.asked.restart),
            (
                &|| HostParamsImplMainThread::rescan(&main, ParamRescanFlags::TEXT),
                &main.asked.parameters_changed,
            ),
        ];
        for (index, (request, flag)) in requests.into_iter().enumerate() {
            request();
            assert!(take(flag), "{index}");
            assert!(woken(&sleeper), "{index}");
        }
        main.asked.wake_main();
        assert!(woken(&sleeper));
        assert!(!woken(&sleeper), "once");
    }

    #[test]
    fn timers_and_files_are_registered_only_on_the_main_thread() {
        let (main, _sleeper) = main_thread();
        let (reader, _writer) = std::io::pipe().unwrap();
        let fd = reader.as_raw_fd();
        let TimerId(id) = main.register_timer(33).unwrap();
        main.register_fd(fd, FdFlags::READ).unwrap();
        main.modify_fd(fd, FdFlags::WRITE).unwrap();
        assert!(main.register_fd(fd, FdFlags::READ).is_err());
        assert!(main.register_fd(-1, FdFlags::READ).is_err());

        let (_other_sleeper, waker) = pipe().unwrap();
        let elsewhere = std::thread::spawn(move || Asked::new(waker));
        let other = MainThread::new(elsewhere.join().unwrap());
        assert!(other.register_timer(33).is_err());
        assert!(other.unregister_timer(TimerId(id)).is_err());
        assert!(other.register_fd(fd, FdFlags::READ).is_err());
        assert!(other.timers.borrow().next_due().is_none());
        assert!(other.files.borrow().watching().list.is_empty());
        assert!(!Shared(other.asked.clone()).is_main_thread());
        assert!(Shared(main.asked.clone()).is_main_thread());

        main.unregister_timer(TimerId(id)).unwrap();
        assert!(main.unregister_timer(TimerId(id)).is_err());
        main.unregister_fd(fd).unwrap();
        assert!(main.unregister_fd(fd).is_err());
        assert!(main.modify_fd(fd, FdFlags::READ).is_err());
    }

    fn main_thread() -> (MainThread, Sleeper) {
        let (sleeper, waker) = pipe().unwrap();
        (MainThread::new(Asked::new(waker)), sleeper)
    }

    #[test]
    fn only_a_change_of_the_ports_that_needs_a_restart_is_kept() {
        let (main, _sleeper) = main_thread();
        let changed = || take(&main.asked.ports_changed);
        for flag in AudioPortRescanFlags::all().iter() {
            assert!(HostAudioPortsImpl::is_rescan_flag_supported(&main, flag));
            HostAudioPortsImpl::rescan(&main, flag);
            assert_eq!(changed(), flag != AudioPortRescanFlags::NAMES, "{flag:?}");
        }
        let unknown = AudioPortRescanFlags::empty();
        assert!(!HostAudioPortsImpl::is_rescan_flag_supported(
            &main, unknown
        ));
    }
}
