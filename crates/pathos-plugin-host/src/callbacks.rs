//! What the plugin may ask of the host. Each request only sets a flag and
//! wakes the main thread, so it is safe on any thread, as CLAP requires, and
//! nothing calls back into the plugin from within its own call.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, Thread};

use clack_extensions::audio_ports::{AudioPortRescanFlags, HostAudioPorts, HostAudioPortsImpl};
use clack_extensions::latency::{HostLatency, HostLatencyImpl};
use clack_extensions::note_ports::{
    HostNotePorts, HostNotePortsImpl, NoteDialects, NotePortRescanFlags,
};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags,
};
use clack_extensions::state::{HostState, HostStateImpl};
use clack_extensions::thread_check::{HostThreadCheck, HostThreadCheckImpl};
use clack_host::prelude::*;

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
    main: Thread,
    /// To call `on_main_thread`.
    pub callback: AtomicBool,
    /// To be deactivated and activated again.
    pub restart: AtomicBool,
    /// To flush its parameters.
    pub flush: AtomicBool,
    /// Whether its audio ports changed since the host began to read them.
    pub ports_changed: AtomicBool,
    pub parameters_changed: AtomicBool,
    pub state_changed: AtomicBool,
}

impl Asked {
    /// The thread that calls this is the plugin's main thread.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            main: thread::current(),
            callback: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            flush: AtomicBool::new(false),
            ports_changed: AtomicBool::new(false),
            parameters_changed: AtomicBool::new(false),
            state_changed: AtomicBool::new(false),
        })
    }

    fn set(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        self.main.unpark();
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

impl HostThreadCheckImpl for Shared {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.0.main.id()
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
}

impl MainThreadHandler<'_> for MainThread {}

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
    fn rescan(&self, _flags: ParamRescanFlags) {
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
            .register::<HostLatency>()
            .register::<HostNotePorts>()
            .register::<HostParams>()
            .register::<HostState>()
            .register::<HostThreadCheck>();
    }
}
