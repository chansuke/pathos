//! A CLAP instrument whose samples a test can compute, and which crashes,
//! hangs, runs late or fails when a parameter asks for it. It also prints to
//! the standard output, as some plugins do. Its file has a plugin for each
//! layout of audio ports in [`ports`], and they are the same but for those.
//! It is never shipped.

pub mod main_loop;
pub mod ports;
pub mod song;
pub mod window;

use std::cell::{Cell, RefCell};
use std::ffi::CStr;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

use clack_extensions::audio_ports::{
    AudioPortInfoWriter, AudioPortRescanFlags, HostAudioPorts, PluginAudioPorts,
    PluginAudioPortsImpl,
};
use clack_extensions::gui::PluginGui;
use clack_extensions::latency::{HostLatency, PluginLatency, PluginLatencyImpl};
use clack_extensions::note_ports::{
    NoteDialect, NoteDialects, NotePortInfo, NotePortInfoWriter, PluginNotePorts,
    PluginNotePortsImpl,
};
use clack_extensions::params::{
    HostParams, ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, ParamRescanFlags,
    PluginAudioProcessorParams, PluginMainThreadParams, PluginParams,
};
use clack_extensions::posix_fd::PluginPosixFd;
use clack_extensions::render::{PluginRender, PluginRenderImpl, RenderMode};
use clack_extensions::state::{HostState, PluginState, PluginStateImpl};
use clack_extensions::timer::PluginTimer;
use clack_plugin::entry::prelude::*;
use clack_plugin::events::event_types::{
    ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent,
};
use clack_plugin::events::spaces::CoreEventSpace;
use clack_plugin::events::{Event, EventFlags, Match, Pckn, UnknownEvent};
use clack_plugin::prelude::*;
use clack_plugin::stream::{InputStream, OutputStream};
use clack_plugin::utils::Cookie;

use crate::main_loop::{Checks, Counts, MAIN_QUEUE_RUNS};
use crate::ports::{LAYOUTS, Layout, Offline, layout};

pub const ID: &str = "pathos.test-plugin";
pub const NAME: &str = "pathos test plugin";

/// The names of a file that crashes or hangs when a host opens it. The test
/// makes a copy with the name, so it changes no environment.
pub const CRASH_FILE: &str = "crash.clap";
pub const HANG_FILE: &str = "hang.clap";

/// How loud the notes are, from 0 to 1.
pub const GAIN: u32 = 1;
/// The latency in frames. A change takes effect after a restart, for which
/// the plugin asks.
pub const LATENCY: u32 = 2;
/// What goes wrong, which is one of the `FAULT_` values. It happens in the
/// block in which the parameter is set. If it is set before the activation,
/// it happens in the block with the frame [`FAULT_FRAME`]. In a flush while
/// the plugin is active, a crash or a hang happens at once, and the others
/// do not happen.
pub const FAULT: u32 = 3;
/// How often the host called `on_main_thread`. The plugin asks for it when
/// it starts. It cannot be set.
pub const CALLBACKS: u32 = 4;
/// 1 when the host said that it renders offline. It cannot be set.
pub const OFFLINE: u32 = 5;
/// The layout of the audio ports, as an index of [`LAYOUTS`]. A change takes
/// effect when the plugin is deactivated, for which it asks.
pub const PORTS: u32 = 6;
/// The same, but the change takes effect while the plugin is active, which
/// CLAP forbids. The plugin asks for its main thread, and tells the host
/// there.
pub const PORTS_NOW: u32 = 7;
/// How often the host flushed the parameters while the plugin was inactive.
/// It cannot be set.
pub const FLUSHES: u32 = 8;
/// How many parameters the plugin says that it has. It describes only those
/// that are here.
pub const PARAMETER_COUNT: u32 = 9;
/// Their ranges are not valid: the largest value is not a number, or is less
/// than the smallest one.
pub const NO_RANGE: u32 = 10;
pub const REVERSED_RANGE: u32 = 11;
/// If it is 1, the left channel of each block starts with the samples from
/// which [`song::heard`] reads what the host says about the song.
pub const SONG: u32 = 12;
/// A frame, counted from the last reset.
pub const FAULT_FRAME: u32 = 13;
/// Where the plugin hangs before its first block, which is one of the
/// `HANG_IN_` values.
pub const HANG: u32 = 14;
/// From the first of these frames up to the second one, the plugin plays
/// [`DRONE`] without a note. They are counted from the last reset, and the
/// sound comes later by the latency.
pub const DRONE_START: u32 = 15;
pub const DRONE_END: u32 = 16;
/// The bytes that a save writes after the plugin's own, all zero.
pub const STATE_EXTRA: u32 = 17;
/// Those bytes are written in parts of at most this many bytes, or of
/// [`STATE_PART_LENGTH`] if it is 0.
pub const STATE_PART: u32 = 18;
/// If it is 1, a save goes on after a write fails, and says that it saved.
pub const STATE_IGNORES_ERRORS: u32 = 19;
/// How often the host called the plugin's process. It cannot be set.
pub const PROCESS_CALLS: u32 = 20;
/// How often the host flushed the parameters while the plugin was active.
/// It cannot be set.
pub const ACTIVE_FLUSHES: u32 = 21;
/// What the plugin reports about its parameters in its next block or flush
/// while it is active, as if a user had changed it in its window: one of the
/// `GESTURE_` values. Activated with one set, it asks for a flush, so it
/// reports before its first block.
pub const GESTURE: u32 = 22;
/// If it is 1, each save ends with the number of saves before it, so that
/// two saves of the same settings differ, as some plugins' do.
pub const STATE_COUNTS: u32 = 23;
/// Set in a flush on the main thread, it starts timers there: one of the
/// `TIMERS_` values. [`main_loop`] says what each check does.
pub const TIMERS: u32 = 24;
/// The same, at 1, starts the check of files.
pub const FILES: u32 = 25;
/// The same, at 1, watches a file that is always ready for a write, and
/// starts a timer that says when it is first called.
pub const BUSY: u32 = 26;
/// The same, at 1, puts work on the main queue, on macOS only.
pub const MAIN_QUEUE: u32 = 27;
/// How often the host called a timer, and how often it told of a file. They
/// cannot be set.
pub const TIMER_CALLS: u32 = 28;
pub const FILE_CALLS: u32 = 29;
/// How often the work on the main queue ran on the main thread. It cannot be
/// set.
pub const MAIN_QUEUE_CALLS: u32 = 30;
/// What the host did wrong in a check, as `main_loop::MISTAKE_` bits, or in
/// a call of the window, as [`window::MISTAKE_WINDOW`]. It cannot be set.
pub const MISTAKES: u32 = 31;
/// 1 once the check of files has registered a closed number again. It
/// cannot be set.
pub const REUSED: u32 = 32;
/// The `window::WINDOW_` bits that say how the window of the plugin
/// behaves. [`window`] says what each does.
pub const WINDOW: u32 = 33;
/// The kind of the last window that was created, as a `window::API_` value,
/// its size as [`window::packed`] gives it, whether it is shown, and how
/// often a window was destroyed. They cannot be set.
pub const WINDOW_API: u32 = 34;
pub const WINDOW_SIZE: u32 = 35;
pub const WINDOW_SHOWN: u32 = 36;
pub const WINDOW_DESTROYS: u32 = 37;
/// On macOS, what the plugin sees of the window that holds its view, as
/// `window::AROUND_` bits, and the size of its content as
/// [`window::packed`] gives it. They cannot be set.
pub const WINDOW_AROUND: u32 = 38;
pub const WINDOW_AROUND_SIZE: u32 = 39;
/// Set, it makes the plugin act on that window as a user would, on its main
/// thread: one of the `window::ACT_` values, or a size that
/// [`window::packed`] gives, to resize it to. In the main-thread callback
/// after the one in which it acted, it says that its state changed, so a
/// test knows that the host has handled what it did.
pub const WINDOW_ACT: u32 = 40;

pub const DEFAULT_GAIN: f64 = 0.5;
pub const MAX_LATENCY: u32 = 4096;

pub const FAULT_CRASH: f64 = 1.0;
pub const FAULT_HANG: f64 = 2.0;
/// The block is done only once the state is saved. Each save lets one late
/// block go on, also one that has not begun to wait.
pub const FAULT_LATE: f64 = 3.0;
/// The block holds a sample that is not a number.
pub const FAULT_NOT_FINITE: f64 = 4.0;
/// Processing the block fails.
pub const FAULT_FAILED: f64 = 5.0;
/// The block is done, and the main thread hangs after it. It first starts
/// another process and prints [`HANGS`].
pub const FAULT_HANG_MAIN: f64 = 6.0;
pub const HANGS: &str = "the plugin hangs";

/// The plugin changes to the ports of [`ports::INPUTS`] while it is active,
/// as with [`PORTS_NOW`]. The block is done once the host was told.
pub const FAULT_PORTS: f64 = 7.0;

/// The gain that a gesture sets.
pub const GESTURE_GAIN: f64 = 0.25;
/// The start of a gesture on the gain, its value and its end.
pub const GESTURE_CLEAN: f64 = 1.0;
/// The same without a value: the gain is set before the end.
pub const GESTURE_NO_VALUE: f64 = 2.0;
/// A value of the gain with CLAP's flag `DONT_RECORD`.
pub const GESTURE_NOT_RECORDED: f64 = 3.0;
/// A value of the read-only parameter [`PROCESS_CALLS`], as a meter has, and
/// one of the gain for one key only.
pub const GESTURE_IGNORED: f64 = 4.0;
/// Values that are not valid: the gain above its range, the gain as a NaN,
/// and a parameter that the plugin does not have.
pub const GESTURE_INVALID: f64 = 5.0;
/// [`FLOOD`] values of [`PROCESS_CALLS`].
pub const GESTURE_FLOOD: f64 = 6.0;
/// On its main thread, the plugin says that its state changed.
pub const GESTURE_MARK: f64 = 7.0;
/// On its main thread, the plugin says that the values, or only the texts,
/// of its parameters changed.
pub const GESTURE_RESCAN_VALUES: f64 = 8.0;
pub const GESTURE_RESCAN_TEXT: f64 = 9.0;
/// The parameter that a gesture names but the plugin does not have.
pub const UNKNOWN: u32 = 999;
/// More outputs than a host is likely to hold at once.
pub const FLOOD: usize = 4096;

/// Two timers due at once, of which the first removes the second and itself
/// and adds one with a period that is too short.
pub const TIMERS_CHECK: f64 = 1.0;
/// A timer that hangs when it is called.
pub const TIMERS_HANG: f64 = 2.0;

/// In the flush of the parameters while the plugin is inactive, and in the
/// activation.
pub const HANG_IN_FLUSH: f64 = 1.0;
pub const HANG_IN_ACTIVATION: f64 = 2.0;

/// The longest part of the extra bytes of a state.
pub const STATE_PART_LENGTH: usize = 1 << 16;

/// What the left channel gets for a drone; the right one gets minus half.
pub const DRONE: f32 = 0.125;

/// The plugin crashes or hangs as it loads a state with these first bytes.
pub const STATE_CRASHES: &[u8; 8] = b"crashes!";
pub const STATE_HANGS: &[u8; 8] = b"it hangs";

/// What a note adds to the left channel, `age` frames after it starts; the
/// right channel gets minus half of it. It is a ramp that starts again every
/// millisecond. A note stops on the frame of its note-off.
pub fn sample(age: u64, rate: u32, key: u8, velocity: f64, gain: f64) -> f32 {
    let period = u64::from(rate / 1000).max(1);
    let ramp = (age % period + 1) as f64 / period as f64;
    (ramp * gain * velocity * f64::from(key + 1) / 1024.0) as f32
}

/// Each parameter: its identifier, name, largest value and whether the host
/// cannot set it. The smallest value is always 0.
const PARAMETERS: [(u32, &str, f64, bool); 40] = [
    (GAIN, "Gain", 1.0, false),
    (LATENCY, "Latency", MAX_LATENCY as f64, false),
    (FAULT, "Fault", FAULT_PORTS, false),
    (CALLBACKS, "Callbacks", u32::MAX as f64, true),
    (OFFLINE, "Offline", 1.0, true),
    (PORTS, "Ports", (LAYOUTS.len() - 1) as f64, false),
    (PORTS_NOW, "Ports now", (LAYOUTS.len() - 1) as f64, false),
    (FLUSHES, "Flushes", u32::MAX as f64, true),
    (PARAMETER_COUNT, "Parameter count", u32::MAX as f64, false),
    (NO_RANGE, "No range", f64::NAN, false),
    (REVERSED_RANGE, "Reversed range", -1.0, false),
    (SONG, "Song", 1.0, false),
    (FAULT_FRAME, "Fault frame", u32::MAX as f64, false),
    (HANG, "Hang", HANG_IN_ACTIVATION, false),
    (DRONE_START, "Drone start", u32::MAX as f64, false),
    (DRONE_END, "Drone end", u32::MAX as f64, false),
    (STATE_EXTRA, "State extra", u32::MAX as f64, false),
    (STATE_PART, "State part", STATE_PART_LENGTH as f64, false),
    (STATE_IGNORES_ERRORS, "State ignores errors", 1.0, false),
    (PROCESS_CALLS, "Process calls", u32::MAX as f64, true),
    (ACTIVE_FLUSHES, "Active flushes", u32::MAX as f64, true),
    (GESTURE, "Gesture", GESTURE_RESCAN_TEXT, false),
    (STATE_COUNTS, "State counts", 1.0, false),
    (TIMERS, "Timers", TIMERS_HANG, false),
    (FILES, "Files", 1.0, false),
    (BUSY, "Busy", 1.0, false),
    (MAIN_QUEUE, "Main queue", 1.0, false),
    (TIMER_CALLS, "Timer calls", u32::MAX as f64, true),
    (FILE_CALLS, "File calls", u32::MAX as f64, true),
    (MAIN_QUEUE_CALLS, "Main queue calls", u32::MAX as f64, true),
    (MISTAKES, "Mistakes", u32::MAX as f64, true),
    (REUSED, "Reused", 1.0, true),
    (WINDOW, "Window", window::WINDOW_ALL as f64, false),
    (WINDOW_API, "Window API", window::API_COCOA_FLOATING, true),
    (WINDOW_SIZE, "Window size", u32::MAX as f64 * 65536.0, true),
    (WINDOW_SHOWN, "Window shown", 1.0, true),
    (WINDOW_DESTROYS, "Window destroys", u32::MAX as f64, true),
    (
        WINDOW_AROUND,
        "Window around",
        window::AROUND_ALL as f64,
        true,
    ),
    (
        WINDOW_AROUND_SIZE,
        "Window around size",
        u32::MAX as f64 * 65536.0,
        true,
    ),
    (WINDOW_ACT, "Window act", u32::MAX as f64 * 65536.0, false),
];

pub struct TestPlugin;

pub struct Shared<'a> {
    host: HostSharedHandle<'a>,
    gain: AtomicU64,
    latency: AtomicU32,
    callbacks: AtomicU32,
    process_calls: AtomicU32,
    offline: AtomicU32,
    flushes: AtomicU32,
    active_flushes: AtomicU32,
    parameter_count: AtomicU32,
    has_state: bool,
    plays_song: AtomicBool,
    /// The bits of a fault that was set before the activation, or 0.
    fault: AtomicU64,
    fault_frame: AtomicU32,
    /// Whether the activation hangs.
    hang_activation: AtomicBool,
    drone_start: AtomicU32,
    drone_end: AtomicU32,
    state_extra: AtomicU32,
    state_part: AtomicU32,
    state_ignores_errors: AtomicBool,
    state_counts: AtomicBool,
    /// The saves so far.
    saves_made: AtomicU64,
    /// The layout that the main thread changes to.
    next_layout: AtomicU32,
    /// Whether the next `on_main_thread` changes the layout.
    change_now: AtomicBool,
    /// Whether it has changed the layout.
    changed: AtomicBool,
    /// Whether the next `on_main_thread` hangs.
    hang_main: AtomicBool,
    /// The gesture to report on the audio thread, and then on the main
    /// thread, as the value of [`GESTURE`], or 0.
    gesture: AtomicU32,
    on_main: AtomicU32,
    /// The value of [`WINDOW`].
    window: AtomicU32,
    /// The bits of the value of [`WINDOW_ACT`] to act on in the next
    /// main-thread callback, or 0.
    act: AtomicU64,
    /// Whether the next main-thread callback says that it acted.
    acted: AtomicBool,
    /// The saves that have not let a late block go on.
    saves: Mutex<u64>,
    saved: Condvar,
    /// The host's main thread, which creates the plugin.
    main: usize,
    counts: Counts,
}

impl Shared<'_> {
    fn gain(&self) -> f64 {
        f64::from_bits(self.gain.load(Ordering::Relaxed))
    }

    /// Sets a parameter, except the fault, and returns the fault if it is
    /// that one.
    fn set(&self, id: u32, value: f64) -> Option<f64> {
        match id {
            GAIN => self.gain.store(value.to_bits(), Ordering::Relaxed),
            LATENCY => {
                let latency = value as u32;
                if self.latency.swap(latency, Ordering::Relaxed) != latency {
                    self.host.request_restart();
                }
            }
            PORTS => {
                let layout = value as u32;
                if self.next_layout.swap(layout, Ordering::Relaxed) != layout {
                    self.host.request_restart();
                }
            }
            PORTS_NOW => {
                self.next_layout.store(value as u32, Ordering::Relaxed);
                self.change_now.store(true, Ordering::Release);
                self.host.request_callback();
            }
            PARAMETER_COUNT => self.parameter_count.store(value as u32, Ordering::Relaxed),
            SONG => self.plays_song.store(value == 1.0, Ordering::Relaxed),
            FAULT_FRAME => self.fault_frame.store(value as u32, Ordering::Relaxed),
            HANG if value == HANG_IN_FLUSH => hang(),
            HANG => self
                .hang_activation
                .store(value == HANG_IN_ACTIVATION, Ordering::Relaxed),
            DRONE_START => self.drone_start.store(value as u32, Ordering::Relaxed),
            DRONE_END => self.drone_end.store(value as u32, Ordering::Relaxed),
            STATE_EXTRA => self.state_extra.store(value as u32, Ordering::Relaxed),
            STATE_PART => self.state_part.store(value as u32, Ordering::Relaxed),
            STATE_IGNORES_ERRORS => self
                .state_ignores_errors
                .store(value == 1.0, Ordering::Relaxed),
            STATE_COUNTS => self.state_counts.store(value == 1.0, Ordering::Relaxed),
            GESTURE => self.gesture.store(value as u32, Ordering::Relaxed),
            WINDOW => self.window.store(value as u32, Ordering::Relaxed),
            // Set in a flush on any thread, it is done on the main thread.
            WINDOW_ACT if value != 0.0 => {
                self.act.store(value.to_bits(), Ordering::Release);
                self.host.request_callback();
            }
            FAULT => return Some(value),
            _ => {}
        }
        None
    }

    fn wait_for_a_save(&self) {
        let saves = self.saves.lock().unwrap_or_else(PoisonError::into_inner);
        let mut saves = self
            .saved
            .wait_while(saves, |saves| *saves == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *saves -= 1;
    }

    /// Reports the gesture that was asked for, on the audio thread. What is
    /// for the main thread is done there.
    fn report(&self, output: &mut OutputEvents) {
        let gesture = f64::from(self.gesture.swap(0, Ordering::Relaxed));
        let gain = ClapId::new(GAIN);
        let value = |id, value| ParamValueEvent::new(0, ClapId::new(id), Pckn::match_all(), value);
        // After an event that does not fit, the rest are not sent, as a
        // plugin may do. The host must survive it.
        let mut push = |event: &dyn AsRef<UnknownEvent>| output.try_push(event).is_ok();
        let _all_sent = match gesture {
            GESTURE_CLEAN | GESTURE_NO_VALUE => {
                self.gain.store(GESTURE_GAIN.to_bits(), Ordering::Relaxed);
                push(&ParamGestureBeginEvent::new(0, gain))
                    && (gesture == GESTURE_NO_VALUE || push(&value(GAIN, GESTURE_GAIN)))
                    && push(&ParamGestureEndEvent::new(0, gain))
            }
            GESTURE_NOT_RECORDED => {
                let mut event = value(GAIN, 0.75);
                event.header_mut().set_flags(EventFlags::DONT_RECORD);
                push(&event)
            }
            GESTURE_IGNORED => {
                let one_key = Pckn::new(0u16, 0u16, 60u16, Match::All);
                push(&value(PROCESS_CALLS, 1.0))
                    && push(&ParamValueEvent::new(0, gain, one_key, 0.75))
            }
            GESTURE_INVALID => {
                push(&value(GAIN, 2.0))
                    && push(&value(GAIN, f64::NAN))
                    && push(&value(UNKNOWN, 0.5))
            }
            GESTURE_FLOOD => (0..FLOOD).all(|count| push(&value(PROCESS_CALLS, count as f64))),
            GESTURE_MARK | GESTURE_RESCAN_VALUES | GESTURE_RESCAN_TEXT => {
                self.on_main.store(gesture as u32, Ordering::Relaxed);
                self.host.request_callback();
                true
            }
            _ => true,
        };
    }
}

impl<'a> PluginShared<'a> for Shared<'a> {}

pub struct MainThread<'a> {
    host: HostMainThreadHandle<'a>,
    shared: &'a Shared<'a>,
    /// The latency since the last activation.
    active_latency: AtomicU32,
    layout: Cell<usize>,
    is_active: Cell<bool>,
    checks: RefCell<Checks>,
    windows: window::Windows,
}

impl Drop for MainThread<'_> {
    /// CLAP requires that a host destroys the window before the plugin. A
    /// host that does not ends with an error, after it has made the file of
    /// [`window::destroyed_with_window`] in its `HOME`, which a test that
    /// only sees the process end can look for.
    fn drop(&mut self) {
        if self.windows.gui.borrow().is_some() {
            eprintln!("the plugin was destroyed with its window");
            #[expect(
                clippy::disallowed_methods,
                reason = "the test gives the host its HOME, and this is only read as the process ends"
            )]
            if let Some(home) = std::env::var_os("HOME") {
                let file = window::destroyed_with_window(Path::new(&home), std::process::id());
                let _ = std::fs::write(file, b"");
            }
            std::process::abort();
        }
    }
}

impl MainThread<'_> {
    fn layout(&self) -> &'static Layout {
        const { &LAYOUTS }
            .get(self.layout.get())
            .unwrap_or(const { &LAYOUTS[0] })
    }

    /// Changes to the next layout and tells the host, if it is another one.
    fn change_layout(&self) {
        let next = self.shared.next_layout.load(Ordering::Relaxed) as usize;
        if self.layout.replace(next) != next {
            self.tell_the_host_about_the_ports();
        }
    }

    fn tell_the_host_about_the_ports(&self) {
        let flags = AudioPortRescanFlags::LIST;
        if let Some(extension) = self.host.shared().get_extension::<HostAudioPorts>()
            && extension.is_rescan_flag_supported(&self.host, flags)
        {
            extension.rescan(&self.host, flags);
        }
    }
}

/// Hangs after it has started another process, which must not outlive the
/// host, and has printed [`HANGS`] to the standard error.
fn hang() -> ! {
    let _child = std::process::Command::new("sleep").arg("600").spawn();
    eprintln!("{HANGS}");
    loop {
        std::thread::park();
    }
}

impl<'a> PluginMainThread<'a, Shared<'a>> for MainThread<'a> {
    fn on_main_thread(&self) {
        self.shared.callbacks.fetch_add(1, Ordering::Relaxed);
        if self.shared.change_now.swap(false, Ordering::AcqRel) {
            self.change_layout();
            self.shared.changed.store(true, Ordering::Release);
        }
        if self.shared.hang_main.load(Ordering::Acquire) {
            hang();
        }
        if self.shared.acted.swap(false, Ordering::AcqRel) {
            self.acted();
        }
        let act = self.shared.act.swap(0, Ordering::AcqRel);
        if act != 0 {
            self.act(f64::from_bits(act));
            self.shared.acted.store(true, Ordering::Release);
            self.host.shared().request_callback();
        }
        let host = self.host.shared();
        match f64::from(self.shared.on_main.swap(0, Ordering::Relaxed)) {
            GESTURE_MARK => {
                if let Some(state) = host.get_extension::<HostState>() {
                    state.mark_dirty(&self.host);
                }
            }
            gesture @ (GESTURE_RESCAN_VALUES | GESTURE_RESCAN_TEXT) => {
                let flags = if gesture == GESTURE_RESCAN_VALUES {
                    ParamRescanFlags::VALUES
                } else {
                    ParamRescanFlags::TEXT
                };
                if let Some(params) = host.get_extension::<HostParams>() {
                    params.rescan(&self.host, flags);
                }
            }
            _ => {}
        }
    }
}

impl Plugin for TestPlugin {
    type AudioProcessor<'a> = Processor<'a>;
    type Shared<'a> = Shared<'a>;
    type MainThread<'a> = MainThread<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, shared: Option<&Shared<'_>>) {
        builder
            .register::<PluginAudioPorts>()
            .register::<PluginLatency>()
            .register::<PluginNotePorts>()
            .register::<PluginParams>()
            .register::<PluginGui>()
            .register::<PluginPosixFd>()
            .register::<PluginRender>()
            .register::<PluginTimer>();
        if shared.is_none_or(|shared| shared.has_state) {
            builder.register::<PluginState>();
        }
    }
}

/// The file, with a plugin for each layout.
pub struct TestEntry(PluginFactoryWrapper<Factory>);

impl Entry for TestEntry {
    fn new(plugin_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
        let path = plugin_path.and_then(|path| path.to_str().ok());
        match path.and_then(|path| Path::new(path).file_name()?.to_str()) {
            Some(CRASH_FILE) => std::process::abort(),
            Some(HANG_FILE) => hang(),
            _ => {}
        }
        let descriptors = const { &LAYOUTS }.iter().map(descriptor);
        Ok(Self(PluginFactoryWrapper::new(Factory(
            descriptors.collect(),
        ))))
    }

    fn declare_factories<'a>(&'a self, builder: &mut EntryFactories<'a>) {
        builder.register_factory(&self.0);
    }
}

/// It lives as long as the process, as the file does.
fn descriptor(layout: &Layout) -> &'static PluginDescriptor {
    let features = layout.features.unwrap_or_default().iter().copied();
    let descriptor = PluginDescriptor::new(layout.id, NAME).with_features(features);
    let descriptor: &PluginDescriptor = Box::leak(Box::new(descriptor));
    if layout.features.is_some() {
        return descriptor;
    }
    let mut raw = *descriptor.as_raw();
    raw.features = std::ptr::null();
    // SAFETY: the list of features may be null. All other fields are those of
    // a descriptor that is never freed, and neither is this one.
    unsafe { PluginDescriptor::from_raw(Box::leak(Box::new(raw))) }
}

/// The descriptors, in the order of [`LAYOUTS`].
struct Factory(Vec<&'static PluginDescriptor>);

impl PluginFactoryImpl for Factory {
    fn plugin_count(&self) -> u32 {
        self.0.len() as u32
    }

    fn plugin_descriptor(&self, index: u32) -> Option<&PluginDescriptor> {
        self.0.get(index as usize).copied()
    }

    fn create_plugin<'a>(
        &'a self,
        host_info: HostInfo<'a>,
        plugin_id: &CStr,
    ) -> Option<PluginInstance<'a>> {
        let mut descriptors = self.0.iter().enumerate();
        let (layout, descriptor) =
            descriptors.find(|(_, descriptor)| descriptor.id() == Some(plugin_id))?;
        if LAYOUTS.get(layout).is_some_and(|layout| layout.hangs) {
            hang();
        }
        Some(PluginInstance::new::<TestPlugin>(
            host_info,
            descriptor,
            move |host| Ok(new_shared(host, layout)),
            move |host, shared| {
                Ok(MainThread {
                    host,
                    shared,
                    active_latency: AtomicU32::new(0),
                    layout: Cell::new(layout),
                    is_active: Cell::new(false),
                    checks: RefCell::default(),
                    windows: window::Windows::default(),
                })
            },
        ))
    }
}

fn new_shared(host: HostSharedHandle<'_>, layout: usize) -> Shared<'_> {
    println!("a plugin prints \u{0} to the standard output");
    host.request_callback();
    Shared {
        host,
        gain: AtomicU64::new(DEFAULT_GAIN.to_bits()),
        latency: AtomicU32::new(0),
        callbacks: AtomicU32::new(0),
        process_calls: AtomicU32::new(0),
        offline: AtomicU32::new(0),
        flushes: AtomicU32::new(0),
        active_flushes: AtomicU32::new(0),
        parameter_count: AtomicU32::new(PARAMETERS.len() as u32),
        has_state: LAYOUTS.get(layout).is_none_or(|layout| layout.has_state),
        plays_song: AtomicBool::new(false),
        fault: AtomicU64::new(0),
        fault_frame: AtomicU32::new(0),
        hang_activation: AtomicBool::new(false),
        drone_start: AtomicU32::new(0),
        drone_end: AtomicU32::new(0),
        state_extra: AtomicU32::new(0),
        state_part: AtomicU32::new(0),
        state_ignores_errors: AtomicBool::new(false),
        state_counts: AtomicBool::new(false),
        saves_made: AtomicU64::new(0),
        next_layout: AtomicU32::new(layout as u32),
        change_now: AtomicBool::new(false),
        changed: AtomicBool::new(false),
        hang_main: AtomicBool::new(false),
        gesture: AtomicU32::new(0),
        on_main: AtomicU32::new(0),
        window: AtomicU32::new(0),
        act: AtomicU64::new(0),
        acted: AtomicBool::new(false),
        saves: Mutex::new(0),
        saved: Condvar::new(),
        main: main_loop::this_thread(),
        counts: Counts::default(),
    }
}

#[derive(Clone, Copy)]
struct Voice {
    key: u8,
    note: Option<u32>,
    velocity: f64,
    age: u64,
}

pub struct Processor<'a> {
    shared: &'a Shared<'a>,
    rate: u32,
    /// The end of the last block since the last reset.
    end: u64,
    /// The frames since the last reset.
    frame: u64,
    /// The layout after the activation.
    layout: &'static Layout,
    voices: Vec<Voice>,
    /// The frames that are delayed by the latency, as a ring.
    delayed: Vec<[f32; 2]>,
    position: usize,
}

impl Processor<'_> {
    /// Handles an event, and returns the fault that it asks for.
    fn handle(&mut self, event: &UnknownEvent) -> Option<f64> {
        match event.as_core_event()? {
            CoreEventSpace::NoteOn(on) => {
                if self.voices.len() < self.voices.capacity() {
                    self.voices.push(Voice {
                        key: u8::try_from(*on.key().as_specific()?).ok()?,
                        note: on.note_id().into_specific(),
                        velocity: on.velocity(),
                        age: 0,
                    });
                }
                None
            }
            CoreEventSpace::NoteOff(off) => {
                let (key, note) = (off.key(), off.note_id());
                self.voices.retain(|voice| {
                    let same_note = voice.note.is_none_or(|id| note.matches(id));
                    !(key.matches(u16::from(voice.key)) && same_note)
                });
                None
            }
            CoreEventSpace::ParamValue(change) => {
                self.shared.set(change.param_id()?.get(), change.value())
            }
            _ => None,
        }
    }

    fn next_frame(&mut self) -> [f32; 2] {
        let gain = self.shared.gain();
        let mut left = 0.0;
        for voice in &mut self.voices {
            left += sample(voice.age, self.rate, voice.key, voice.velocity, gain);
            voice.age += 1;
        }
        let drone = [&self.shared.drone_start, &self.shared.drone_end]
            .map(|frame| frame.load(Ordering::Relaxed).into());
        if (drone[0]..drone[1]).contains(&self.frame) {
            left += DRONE;
        }
        self.frame += 1;
        let frame = [left, left * -0.5];
        let length = self.delayed.len();
        let Some(delayed) = self.delayed.get_mut(self.position) else {
            return frame;
        };
        self.position = (self.position + 1) % length;
        std::mem::replace(delayed, frame)
    }
}

impl<'a> PluginAudioProcessor<'a, Shared<'a>, MainThread<'a>> for Processor<'a> {
    fn activate(
        _host: HostAudioProcessorHandle<'a>,
        main_thread: &MainThread<'a>,
        shared: &'a Shared<'a>,
        config: PluginAudioConfiguration,
    ) -> Result<Self, PluginError> {
        if shared.hang_activation.load(Ordering::Relaxed) {
            hang();
        }
        let latency = shared.latency.load(Ordering::Relaxed);
        if main_thread.active_latency.swap(latency, Ordering::Relaxed) != latency
            && let Some(extension) = main_thread.host.shared().get_extension::<HostLatency>()
        {
            extension.changed(&main_thread.host);
        }
        if let Some(id) = main_thread.layout().becomes {
            let next = layout(id);
            shared.next_layout.store(next as u32, Ordering::Relaxed);
            main_thread.layout.set(next);
            main_thread.tell_the_host_about_the_ports();
        }
        if let Some(id) = main_thread.layout().becomes_later {
            shared.set(PORTS_NOW, layout(id) as f64);
        }
        if shared.gesture.load(Ordering::Relaxed) != 0
            && let Some(params) = main_thread.host.shared().get_extension::<HostParams>()
        {
            params.request_flush(&main_thread.host.shared());
        }
        main_thread.is_active.set(true);
        Ok(Self {
            shared,
            end: 0,
            frame: 0,
            layout: main_thread.layout(),
            rate: config.sample_rate as u32,
            voices: Vec::with_capacity(256),
            delayed: vec![[0.0; 2]; latency as usize],
            position: 0,
        })
    }

    /// An allowed change of the ports happens here.
    fn deactivate(self, main_thread: &MainThread<'a>) {
        main_thread.is_active.set(false);
        main_thread.change_layout();
    }

    fn process(
        &mut self,
        process: Process,
        mut audio: Audio,
        events: Events,
    ) -> Result<ProcessStatus, PluginError> {
        println!("a plugin prints while it processes");
        self.shared.process_calls.fetch_add(1, Ordering::Relaxed);
        let frames = audio.frames_count() as usize;
        let main = self.layout.main();
        let mut add = ports::check(&mut audio, self.layout);
        match process.steady_time {
            Some(time) if time >= self.end => self.end = time + frames as u64,
            _ => add += ports::WRONG_TIME,
        }
        let mut port = audio
            .output_port(main)
            .ok_or(PluginError::Message("no output"))?;
        let mut channels = port
            .channels()?
            .into_f32()
            .ok_or(PluginError::Message("no 32-bit output"))?;
        let mut fault = None;
        let frame: u64 = self.shared.fault_frame.load(Ordering::Relaxed).into();
        if (self.frame..self.frame + frames as u64).contains(&frame) {
            let set_before = self.shared.fault.swap(0, Ordering::Relaxed);
            fault = (set_before != 0).then(|| f64::from_bits(set_before));
        }
        for batch in events.input.batch() {
            for event in batch.events() {
                fault = self.handle(event).or(fault);
            }
            let end = batch.next_batch_first_sample().unwrap_or(frames);
            for index in batch.first_sample()..end.min(frames) {
                let frame = self.next_frame();
                for (channel, sample) in channels.iter_mut().zip(frame) {
                    channel[index] = sample + add;
                }
            }
        }
        self.shared.report(events.output);
        if self.shared.plays_song.load(Ordering::Relaxed)
            && let Some(left) = channels.iter_mut().next()
        {
            let samples = song::samples(song::words(process.transport));
            for (place, sample) in left.iter_mut().zip(samples) {
                *place = sample;
            }
        }
        match fault {
            Some(FAULT_CRASH) => std::process::abort(),
            Some(FAULT_HANG) => hang(),
            Some(FAULT_PORTS) => {
                self.shared.changed.store(false, Ordering::Release);
                self.shared.set(PORTS_NOW, layout(ports::INPUTS) as f64);
                while !self.shared.changed.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
            Some(FAULT_LATE) => self.shared.wait_for_a_save(),
            Some(FAULT_HANG_MAIN) => {
                self.shared.hang_main.store(true, Ordering::Release);
                self.shared.host.request_callback();
            }
            Some(FAULT_NOT_FINITE) => {
                for channel in channels.iter_mut() {
                    channel[frames - 1] = f32::NAN;
                }
            }
            Some(FAULT_FAILED) => return Err(PluginError::Message("asked to fail")),
            _ => {}
        }
        ports::fill_the_others(&mut audio, main)
            .ok_or(PluginError::Message("a port is not 32-bit"))?;
        Ok(ProcessStatus::Continue)
    }

    fn reset(&mut self) {
        self.end = 0;
        self.frame = 0;
        self.voices.clear();
        self.delayed.fill([0.0; 2]);
        self.position = 0;
    }
}

/// CLAP lets a host read the ports only while the plugin is inactive. While it
/// is active, it says that it has none.
impl PluginAudioPortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        if self.is_active.get() {
            return 0;
        }
        self.layout().ports(is_input).len() as u32
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        self.layout().describe(index, is_input, writer);
    }
}

impl PluginNotePortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        u32::from(is_input && self.layout().takes_notes)
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut NotePortInfoWriter) {
        if index == 0 && is_input {
            writer.set(&NotePortInfo {
                id: ClapId::new(0),
                name: b"Notes",
                supported_dialects: NoteDialects::CLAP,
                preferred_dialect: Some(NoteDialect::Clap),
            });
        }
    }
}

impl PluginLatencyImpl for MainThread<'_> {
    fn get(&self) -> u32 {
        self.active_latency.load(Ordering::Relaxed)
    }
}

impl PluginRenderImpl for MainThread<'_> {
    fn has_hard_realtime_requirement(&self) -> bool {
        self.layout().offline == Offline::RealTimeOnly
    }

    fn set(&self, mode: RenderMode) -> Result<(), PluginError> {
        if mode == RenderMode::Offline && self.layout().offline != Offline::Works {
            return Err(PluginError::Message("asked to refuse"));
        }
        let offline = u32::from(mode == RenderMode::Offline);
        self.shared.offline.store(offline, Ordering::Relaxed);
        Ok(())
    }
}

impl MainThread<'_> {
    /// Writes the state, and then the extra zeros in parts.
    fn write_state(&self, output: &mut OutputStream) -> std::io::Result<()> {
        output.write_all(&self.shared.gain().to_le_bytes())?;
        let latency = self.shared.latency.load(Ordering::Relaxed);
        output.write_all(&latency.to_le_bytes())?;
        let layout = self.shared.next_layout.load(Ordering::Relaxed);
        output.write_all(&layout.to_le_bytes())?;
        let saves = self.shared.saves_made.fetch_add(1, Ordering::Relaxed);
        if self.shared.state_counts.load(Ordering::Relaxed) {
            output.write_all(&saves.to_le_bytes())?;
        }
        static ZEROS: [u8; STATE_PART_LENGTH] = [0; STATE_PART_LENGTH];
        let part = match self.shared.state_part.load(Ordering::Relaxed) as usize {
            0 => STATE_PART_LENGTH,
            part => part.min(STATE_PART_LENGTH),
        };
        let mut extra = self.shared.state_extra.load(Ordering::Relaxed) as usize;
        let ignores_errors = self.shared.state_ignores_errors.load(Ordering::Relaxed);
        while extra > 0 {
            let length = part.min(extra);
            match output.write_all(&ZEROS[..length]) {
                Err(_) if ignores_errors => {}
                written => written?,
            }
            extra -= length;
        }
        Ok(())
    }
}

impl PluginStateImpl for MainThread<'_> {
    fn save(&self, output: &mut OutputStream) -> Result<(), PluginError> {
        self.write_state(output)?;
        let mut saves = self
            .shared
            .saves
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *saves += 1;
        self.shared.saved.notify_all();
        Ok(())
    }

    fn load(&self, input: &mut InputStream) -> Result<(), PluginError> {
        let mut gain = [0; 8];
        let mut latency = [0; 4];
        let mut layout = [0; 4];
        input.read_exact(&mut gain)?;
        match &gain {
            STATE_CRASHES => std::process::abort(),
            STATE_HANGS => hang(),
            _ => {}
        }
        input.read_exact(&mut latency)?;
        input.read_exact(&mut layout)?;
        self.shared.set(GAIN, f64::from_le_bytes(gain));
        let latency = u32::from_le_bytes(latency).min(MAX_LATENCY);
        self.shared.set(LATENCY, f64::from(latency));
        self.shared
            .set(PORTS, f64::from(u32::from_le_bytes(layout)));
        if !self.is_active.get() {
            self.change_layout();
        }
        Ok(())
    }
}

impl PluginMainThreadParams for MainThread<'_> {
    fn count(&self) -> u32 {
        self.shared.parameter_count.load(Ordering::Relaxed)
    }

    fn get_info(&self, index: u32, info: &mut ParamInfoWriter) {
        if let Some(&(id, name, max_value, read_only)) = PARAMETERS.get(index as usize) {
            info.set(&ParamInfo {
                id: ClapId::new(id),
                flags: if read_only {
                    ParamInfoFlags::IS_READONLY
                } else {
                    ParamInfoFlags::IS_AUTOMATABLE
                },
                cookie: Cookie::empty(),
                name: name.as_bytes(),
                module: b"",
                min_value: 0.0,
                max_value,
                default_value: if id == GAIN { DEFAULT_GAIN } else { 0.0 },
            });
        }
    }

    fn get_value(&self, id: ClapId) -> Option<f64> {
        let shared = self.shared;
        let count = |value: &AtomicU32| f64::from(value.load(Ordering::Relaxed));
        match id.get() {
            GAIN => Some(shared.gain()),
            LATENCY => Some(count(&shared.latency)),
            FAULT | HANG | GESTURE | TIMERS | FILES | BUSY | MAIN_QUEUE => Some(0.0),
            TIMER_CALLS => Some(count(&shared.counts.timer_calls)),
            FILE_CALLS => Some(count(&shared.counts.file_calls)),
            MAIN_QUEUE_CALLS => Some(count(&MAIN_QUEUE_RUNS)),
            MISTAKES => Some(shared.counts.mistakes().into()),
            REUSED => Some(count(&shared.counts.reused)),
            WINDOW => Some(count(&shared.window)),
            WINDOW_API => Some(self.windows.api.get()),
            WINDOW_SIZE => Some(self.windows.size.get()),
            WINDOW_SHOWN => Some(f64::from(u8::from(self.windows.shown.get()))),
            WINDOW_DESTROYS => Some(f64::from(self.windows.destroys.get())),
            WINDOW_AROUND => Some(f64::from(self.around())),
            WINDOW_AROUND_SIZE => Some(self.around_size()),
            WINDOW_ACT => Some(0.0),
            FAULT_FRAME => Some(count(&shared.fault_frame)),
            DRONE_START => Some(count(&shared.drone_start)),
            DRONE_END => Some(count(&shared.drone_end)),
            STATE_EXTRA => Some(count(&shared.state_extra)),
            STATE_PART => Some(count(&shared.state_part)),
            STATE_IGNORES_ERRORS => Some(f64::from(u8::from(
                shared.state_ignores_errors.load(Ordering::Relaxed),
            ))),
            STATE_COUNTS => Some(f64::from(u8::from(
                shared.state_counts.load(Ordering::Relaxed),
            ))),
            CALLBACKS => Some(count(&shared.callbacks)),
            PROCESS_CALLS => Some(count(&shared.process_calls)),
            OFFLINE => Some(count(&shared.offline)),
            FLUSHES => Some(count(&shared.flushes)),
            ACTIVE_FLUSHES => Some(count(&shared.active_flushes)),
            PARAMETER_COUNT => Some(count(&shared.parameter_count)),
            SONG => Some(f64::from(u8::from(
                shared.plays_song.load(Ordering::Relaxed),
            ))),
            NO_RANGE | REVERSED_RANGE => Some(0.0),
            PORTS | PORTS_NOW => Some(self.layout.get() as f64),
            _ => None,
        }
    }

    fn value_to_text(
        &self,
        _id: ClapId,
        value: f64,
        writer: &mut ParamDisplayWriter,
    ) -> std::fmt::Result {
        write!(writer, "{value}")
    }

    fn text_to_value(&self, _id: ClapId, text: &CStr) -> Option<f64> {
        text.to_str().ok()?.parse().ok()
    }

    fn flush(&self, input: &InputEvents, _output: &mut OutputEvents) {
        self.shared.flushes.fetch_add(1, Ordering::Relaxed);
        for event in input {
            if let Some(CoreEventSpace::ParamValue(change)) = event.as_core_event()
                && let Some(id) = change.param_id()
            {
                let fault = self.shared.set(id.get(), change.value());
                if let Some(fault) = fault {
                    self.shared.fault.store(fault.to_bits(), Ordering::Relaxed);
                }
                match (id.get(), change.value()) {
                    (_, 0.0) => {}
                    (TIMERS, value) => self.start_timers(value),
                    (FILES, _) => self.start_files(),
                    (BUSY, _) => self.start_busy(),
                    (MAIN_QUEUE, _) => self.start_main_queue(),
                    _ => {}
                }
            }
        }
    }
}

impl PluginAudioProcessorParams for Processor<'_> {
    fn flush(&mut self, input: &InputEvents, output: &mut OutputEvents) {
        self.shared.active_flushes.fetch_add(1, Ordering::Relaxed);
        for event in input {
            match self.handle(event) {
                Some(FAULT_CRASH) => std::process::abort(),
                Some(FAULT_HANG) => hang(),
                _ => {}
            }
        }
        self.shared.report(output);
    }
}

clack_export_entry!(TestEntry);
