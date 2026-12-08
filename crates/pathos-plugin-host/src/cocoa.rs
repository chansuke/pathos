//! The host's own Cocoa window, in which a plugin embeds its view, and the
//! events of the process's application (ADR 41). This is the only code of
//! the host that talks to the window server on macOS, and all of it runs on
//! the process's main thread, which CLAP names for the GUI there.
//!
//! The application starts only when the user opens the first window, and
//! only if the process is in a login session of the window server; a freeze
//! or a test without a window never starts it. From then on the main loop
//! waits in its queue of events (`wait`), and each round handles a limited
//! number of them (`events`), as for X11. AppKit's own `run` is not entered:
//! it would keep the main thread until it stops, while the host's loop has
//! to answer its requests and call its timers between the events. The pipe
//! that wakes the main loop and the files of the plugin end that wait with
//! an event of the application (`wake`). Since `run` would also drain an
//! autorelease pool for each event, each round of the main loop has a pool
//! of its own (`main_loop::round`).

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clack_extensions::gui::{GuiSize, Window};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSResponder, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CFDictionary, CFRetained};
use objc2_foundation::{
    NSDate, NSDefaultRunLoopMode, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSRunLoopMode, NSSize, NSString,
};

use crate::window::{Event, LARGEST, SMALLEST, Screens};

/// The key code of Escape.
const ESCAPE: u16 = 53;

/// The subtype of the event that wakes the main loop, which no other event
/// of the application has with [`WAKE_DATA`].
const WAKE_SUBTYPE: i16 = 0x7061;
const WAKE_DATA: isize = 0x7061_7468;

/// The longest wait at once. The main thread then waits again.
const LONGEST: Duration = Duration::from_secs(3600);

/// Whether the application has started, which only the main thread does.
static STARTED: AtomicBool = AtomicBool::new(false);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    /// Apple's CoreGraphics: the current login session of the window
    /// server, or null if the caller is not in one or the window server is
    /// disabled. The caller releases it.
    fn CGSessionCopyCurrentDictionary() -> Option<NonNull<CFDictionary>>;
}

/// Whether the process can reach the window server.
fn in_a_session() -> bool {
    // SAFETY: it takes nothing, and returns an owned dictionary or null.
    let session = unsafe { CGSessionCopyCurrentDictionary() };
    // SAFETY: the dictionary is owned, and is released once.
    session
        .map(|it| unsafe { CFRetained::from_raw(it) })
        .is_some()
}

fn main_thread() -> Result<MainThreadMarker, String> {
    MainThreadMarker::new().ok_or_else(|| "a window opens only on the main thread".to_owned())
}

fn default_mode() -> &'static NSRunLoopMode {
    // SAFETY: Foundation sets the constant before any code runs, and never
    // changes it.
    unsafe { NSDefaultRunLoopMode }
}

/// Starts the application, once, as an accessory without a menu or an icon
/// in the Dock, so that its windows get events.
pub fn prepare() -> Result<(), String> {
    let mtm = main_thread()?;
    if STARTED.load(Ordering::Relaxed) {
        return Ok(());
    }
    if !in_a_session() {
        return Err(
            "no window server is reachable: the host is not in a login session of macOS".to_owned(),
        );
    }
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    STARTED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Whether the application has started, so the main loop waits for its
/// events.
pub fn started() -> bool {
    STARTED.load(Ordering::Relaxed)
}

/// Waits in the run loop's default mode, as the application waits for an
/// event, until one is in its queue or `limit` passes. It takes none, and
/// what the run loop has to run meanwhile runs.
pub fn wait(limit: Option<Duration>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let until = match limit {
        Some(limit) => NSDate::dateWithTimeIntervalSinceNow(limit.min(LONGEST).as_secs_f64()),
        None => NSDate::distantFuture(),
    };
    let app = NSApplication::sharedApplication(mtm);
    let _ = app.nextEventMatchingMask_untilDate_inMode_dequeue(
        NSEventMask::Any,
        Some(&until),
        default_mode(),
        false,
    );
}

/// Ends a [`wait`] with an event, once the application has started. Only the
/// main thread's run loop calls this.
pub fn wake() {
    let Some(mtm) = MainThreadMarker::new().filter(|_| started()) else {
        return;
    };
    let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined,
        NSPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(),
        0.0,
        0,
        None,
        WAKE_SUBTYPE,
        WAKE_DATA,
        0,
    );
    if let Some(event) = event {
        NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
    }
}

fn is_wake(event: &NSEvent) -> bool {
    event.r#type() == NSEventType::ApplicationDefined
        && event.subtype().0 == WAKE_SUBTYPE
        && event.data1() == WAKE_DATA
}

/// What the user did with the host's window, which its delegate keeps until
/// the main loop looks.
#[derive(Default)]
struct Asked {
    close: std::cell::Cell<bool>,
    resized: std::cell::Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no rule for a subclass that this breaks, and
    // `Delegate` does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Asked]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSWindowDelegate for Delegate {
        /// The close button only asks; the main loop closes the window
        /// after it has destroyed the plugin's.
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            self.ivars().close.set(true);
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.ivars().resized.set(true);
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Asked::default());
        // SAFETY: `init` is the initializer of NSObject.
        unsafe { msg_send![super(this), init] }
    }
}

fn ns_size(size: GuiSize) -> NSSize {
    NSSize::new(f64::from(size.width), f64::from(size.height))
}

/// A window of the host, whose content view the plugin's view goes into. It
/// is closed and released when it is dropped.
pub struct HostWindow {
    window: Retained<NSWindow>,
    delegate: Retained<Delegate>,
}

impl HostWindow {
    /// A window with the title and the size of its content, which is not
    /// shown yet. It can be resized if `resizable`. The application has
    /// started (`prepare`).
    pub fn open(
        _screens: &Screens,
        title: &str,
        size: GuiSize,
        resizable: bool,
    ) -> Result<Self, String> {
        let mtm = main_thread()?;
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), ns_size(size));
        // SAFETY: a new window, with a rectangle, a style and a kind of
        // buffer that AppKit has.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: the host keeps the window until it is dropped, so closing
        // it must not release it.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(title));
        let delegate = Delegate::new(mtm);
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        let host = Self { window, delegate };
        host.limit(size, resizable)?;
        host.window.center();
        Ok(host)
    }

    /// The content view, as CLAP gives it to the plugin as its parent.
    pub fn parent(&self) -> Window<'static, '_> {
        let view = self.window.contentView();
        let view = view.map_or(std::ptr::null_mut(), |view| {
            Retained::as_ptr(&view).cast_mut()
        });
        // SAFETY: the content view is the window's, which keeps it as long
        // as the window lives, and the window lives as long as `self`.
        unsafe { Window::from_cocoa_nsview(view.cast::<c_void>()) }
    }

    /// Shows the window in front, and makes the application active, so that
    /// it takes the keys.
    pub fn show(&self) {
        self.window.makeKeyAndOrderFront(None);
        let mtm = self.window.mtm();
        #[expect(
            deprecated,
            reason = "`activate` needs macOS 14, and this works on every macOS that Rust supports"
        )]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    }

    pub fn hide(&self) {
        self.window.orderOut(None);
    }

    pub fn resize(&self, size: GuiSize) {
        self.window.setContentSize(ns_size(size));
    }

    /// Whether the user can resize the window, and to at most what.
    pub fn limit(&self, size: GuiSize, resizable: bool) -> Result<(), String> {
        let mut style = self.window.styleMask();
        style.set(NSWindowStyleMask::Resizable, resizable);
        self.window.setStyleMask(style);
        let (smallest, largest) = if resizable {
            let side = |length| GuiSize {
                width: length,
                height: length,
            };
            (side(SMALLEST), side(LARGEST))
        } else {
            (size, size)
        };
        self.window.setContentMinSize(ns_size(smallest));
        self.window.setContentMaxSize(ns_size(largest));
        Ok(())
    }

    /// AppKit has done each call by its return.
    pub fn sync(&self) -> Result<(), String> {
        Ok(())
    }

    /// The size of its content.
    fn size(&self) -> GuiSize {
        let content = self
            .window
            .contentRectForFrameRect(self.window.frame())
            .size;
        let side = |length: f64| length.round().clamp(0.0, f64::from(u32::MAX)) as u32;
        GuiSize {
            width: side(content.width),
            height: side(content.height),
        }
    }

    /// Whether `event` is Escape pressed in the window while nothing in it
    /// takes the keys, which closes it as the close button does. A view of
    /// the plugin that takes the keys gets its Escape.
    fn is_escape(&self, event: &NSEvent) -> bool {
        if event.r#type() != NSEventType::KeyDown
            || event.keyCode() != ESCAPE
            || event.windowNumber() != self.window.windowNumber()
        {
            return false;
        }
        let Some(responder) = self.window.firstResponder() else {
            return true;
        };
        let window: &NSResponder = &self.window;
        let content = self.window.contentView();
        let content = content.as_deref().map(|view| -> &NSResponder { view });
        std::ptr::eq(&*responder, window) || content.is_some_and(|it| std::ptr::eq(&*responder, it))
    }

    /// What the delegate kept since the last look.
    fn asked(&self) -> Vec<Event> {
        let asked = self.delegate.ivars();
        let mut events = Vec::new();
        if asked.close.take() {
            events.push(Event::Close);
        }
        if asked.resized.take() {
            events.push(Event::Resized(self.size()));
        }
        events
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        self.window.setDelegate(None);
        self.window.close();
    }
}

/// Handles at most `limit` events of the application, and returns what
/// happened to `window` and whether more may wait. Escape in `window` closes
/// it; every other event goes where AppKit sends it, also to a window that a
/// plugin floats. Without the application there are none.
pub fn events(window: Option<&mut HostWindow>, limit: usize) -> (Vec<Event>, bool) {
    let mut events = Vec::new();
    let Some(mtm) = MainThreadMarker::new().filter(|_| started()) else {
        return (events, false);
    };
    let app = NSApplication::sharedApplication(mtm);
    let past = NSDate::distantPast();
    let mut more = true;
    for _ in 0..limit {
        let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&past),
            default_mode(),
            true,
        );
        let Some(event) = event else {
            more = false;
            break;
        };
        if is_wake(&event) {
            continue;
        }
        if window.as_deref().is_some_and(|it| it.is_escape(&event)) {
            events.push(Event::Close);
            continue;
        }
        app.sendEvent(&event);
    }
    app.updateWindows();
    if let Some(window) = window {
        events.extend(window.asked());
    }
    (events, more)
}

/// The main loop waits for no file of a Cocoa window: its events end the
/// wait.
pub fn fd(_window: Option<&HostWindow>) -> Option<std::os::fd::BorrowedFd<'_>> {
    None
}
