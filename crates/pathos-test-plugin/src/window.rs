//! A small window of the plugin, for the tests of the host's plugin windows
//! (ADR 41), which opens only when a test asks for it. On Linux it supports
//! X11, embedded in the host's window or floating, and Wayland, floating, as
//! [`WINDOW`](crate::WINDOW) allows. Its X11 window is real, on the display
//! that the host's environment names, and the plugin watches its connection
//! as a file of CLAP's `posix-fd-support`, as real plugins do. Its Wayland
//! window is only said to open, since no test has a Wayland server. On macOS
//! it supports Cocoa, embedded or floating, with a real view.
//!
//! A click in the X11 window changes the plugin as a user would: the left
//! button makes a gesture on the gain, which the plugin reports in its next
//! block or flush, and the right one marks its state as changed. A left
//! click in the Cocoa view makes the gesture in the plugin's next
//! main-thread callback. Each call that CLAP does not allow, such as one
//! after `destroy`, or a call of Cocoa that is not on the process's main
//! thread, is kept in [`MISTAKES`](crate::MISTAKES) as [`MISTAKE_WINDOW`].
//!
//! A test on macOS cannot look at the windows of another process, so the
//! plugin says what it sees of the window that holds its view in
//! [`WINDOW_AROUND`](crate::WINDOW_AROUND), and acts on it as a user would
//! when [`WINDOW_ACT`](crate::WINDOW_ACT) asks.

use std::cell::Cell;
use std::os::fd::RawFd;
use std::sync::atomic::Ordering;

use clack_extensions::gui::{
    AspectRatioStrategy, GuiApiType, GuiConfiguration, GuiResizeHints, GuiSize, HostGui,
    PluginGuiImpl, Window,
};
use clack_extensions::params::HostParams;
use clack_extensions::state::HostState;
use clack_plugin::prelude::*;

use crate::MainThread;

/// A call of the window that CLAP does not allow, or one on another thread.
pub const MISTAKE_WINDOW: u32 = 1 << 9;

/// Bits of [`WINDOW`](crate::WINDOW). The window cannot be resized.
pub const WINDOW_FIXED: u32 = 1 << 0;
/// It refuses to be embedded, so it supports only floating windows.
pub const WINDOW_FLOATING_ONLY: u32 = 1 << 1;
/// Once a floating window is shown, the plugin says from another thread that
/// the user closed and destroyed it.
pub const WINDOW_CLOSES: u32 = 1 << 2;
/// While it is shown, the plugin asks for another size, and from another
/// thread asks the host to hide and then show it.
pub const WINDOW_ASKS: u32 = 1 << 3;
/// It supports no window at all.
pub const WINDOW_NONE: u32 = 1 << 4;
/// It marks its state as changed after each size that it takes and once it
/// is destroyed, so that a test can wait for these.
pub const WINDOW_TELLS: u32 = 1 << 5;
/// The largest value of [`WINDOW`](crate::WINDOW).
pub const WINDOW_ALL: u32 = (1 << 6) - 1;

/// The values of [`WINDOW_API`](crate::WINDOW_API).
pub const API_X11: f64 = 1.0;
pub const API_WAYLAND: f64 = 2.0;
pub const API_X11_FLOATING: f64 = 3.0;
pub const API_COCOA: f64 = 4.0;
pub const API_COCOA_FLOATING: f64 = 5.0;

/// The title that the tests give a window.
pub const TITLE: &str = "pathos test plugin - Track 2";

/// Bits of [`WINDOW_AROUND`](crate::WINDOW_AROUND), about the window that
/// last held the plugin's view: it is shown, has [`TITLE`], has a close
/// button, can be resized by the user, and holds the view now.
pub const AROUND_SHOWN: u32 = 1 << 0;
pub const AROUND_TITLED: u32 = 1 << 1;
pub const AROUND_CLOSABLE: u32 = 1 << 2;
pub const AROUND_RESIZABLE: u32 = 1 << 3;
pub const AROUND_HOLDS: u32 = 1 << 4;
pub const AROUND_ALL: u32 = (1 << 5) - 1;

/// Values of [`WINDOW_ACT`](crate::WINDOW_ACT): on macOS, click the close
/// button of the window, press Escape in it, or click in the plugin's view
/// with the left button. On any system, do nothing but say that the host has
/// had a round since.
pub const ACT_CLOSE: f64 = 1.0;
pub const ACT_ESCAPE: f64 = 2.0;
pub const ACT_CLICK: f64 = 3.0;
pub const ACT_SYNC: f64 = 4.0;
/// On any system, as the plugin's own window would, say from another thread
/// that it closed; or that it closed and was destroyed, and then that it
/// closed. A host must destroy it once, and tell the app once.
pub const ACT_CLOSED: f64 = 5.0;
pub const ACT_DESTROYED: f64 = 6.0;
/// On any system, ask the host for sizes that it must refuse, which is a
/// mistake if it takes one, and then for a valid size and, from another
/// thread, to hide the window. None of it is for a window opened later.
pub const ACT_ASK: f64 = 7.0;
/// A side over the largest that a host takes (ADR 41).
const TOO_LARGE: u32 = 16_385;

/// The file that the plugin of the process `pid` makes in `home` before it
/// ends the process, if the host destroyed it while its window was there.
pub fn destroyed_with_window(home: &std::path::Path, pid: u32) -> std::path::PathBuf {
    home.join(format!("pathos-test-plugin-destroyed-with-window-{pid}"))
}

/// The size that the window starts with.
pub const START: GuiSize = GuiSize {
    width: 300,
    height: 200,
};
/// The size that [`WINDOW_ASKS`] asks for.
pub const ASKED: GuiSize = GuiSize {
    width: 400,
    height: 300,
};
/// A resizable window adjusts each size down to a multiple of this.
pub const STEP: u32 = 10;
/// The widest size that it takes. It refuses a wider one.
pub const WIDEST: u32 = 800;

/// [`WINDOW_SIZE`](crate::WINDOW_SIZE) for `size`.
pub fn packed(size: GuiSize) -> f64 {
    f64::from(size.width) * 65536.0 + f64::from(size.height)
}

/// The window, from `create` to `destroy`.
pub struct Gui {
    api: f64,
    size: GuiSize,
    shown: bool,
    #[cfg(target_os = "linux")]
    x11: Option<x11::X11>,
    #[cfg(target_os = "macos")]
    cocoa: cocoa::Cocoa,
}

/// What the main thread keeps of the window.
#[derive(Default)]
pub struct Windows {
    pub gui: std::cell::RefCell<Option<Gui>>,
    /// The kind of the last window that was created, as an `API_` value.
    pub api: Cell<f64>,
    pub size: Cell<f64>,
    pub shown: Cell<bool>,
    pub destroys: Cell<u32>,
    /// The window that last held the plugin's view, which it keeps to look
    /// at after the view is gone.
    #[cfg(target_os = "macos")]
    pub around: std::cell::RefCell<Option<cocoa::Around>>,
}

impl MainThread<'_> {
    fn mode(&self) -> u32 {
        self.shared.window.load(Ordering::Relaxed)
    }

    fn window_mistake(&self) {
        self.counts().mistake(MISTAKE_WINDOW);
    }

    /// Checks the thread, and that a window exists.
    fn with_gui<T>(&self, call: impl FnOnce(&mut Gui) -> T) -> Option<T> {
        self.check_thread();
        let mut gui = self.windows.gui.borrow_mut();
        let Some(gui) = gui.as_mut() else {
            self.window_mistake();
            return None;
        };
        Some(call(gui))
    }

    fn tell(&self) {
        if self.mode() & WINDOW_TELLS != 0 {
            self.changed();
        }
    }

    fn keep(&self, gui: &Gui) {
        self.windows.size.set(packed(gui.size));
        self.windows.shown.set(gui.shown);
    }

    /// What a click with `button` in the window does.
    pub fn clicked(&self, button: u8) {
        let host = self.host.shared();
        match button {
            1 => {
                self.shared
                    .gesture
                    .store(crate::GESTURE_CLEAN as u32, Ordering::Relaxed);
                if let Some(params) = host.get_extension::<HostParams>() {
                    params.request_flush(&host);
                }
            }
            3 => {
                if let Some(state) = host.get_extension::<HostState>() {
                    state.mark_dirty(&self.host);
                }
            }
            _ => {}
        }
    }

    /// Tells the window of the events on its connection, if `fd` is that.
    /// Returns whether it was.
    pub fn window_file(&self, fd: RawFd) -> bool {
        #[cfg(target_os = "linux")]
        {
            let clicks = {
                let mut gui = self.windows.gui.borrow_mut();
                match gui.as_mut().and_then(|gui| gui.x11.as_mut()) {
                    Some(x11) if x11.fd() == fd => x11.clicks(),
                    _ => return false,
                }
            };
            for button in clicks {
                self.clicked(button);
            }
            true
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = fd;
            false
        }
    }

    /// Acts as [`WINDOW_ACT`] asks: as the plugin's window would towards the
    /// host, or, on macOS, as a user would on the window that holds the
    /// view. Elsewhere a user's act only says that the plugin acted.
    ///
    /// [`WINDOW_ACT`]: crate::WINDOW_ACT
    pub fn act(&self, act: f64) {
        self.check_thread();
        let host = self.host.shared();
        let gui = host.get_extension::<HostGui>();
        match (act, gui) {
            (ACT_SYNC, _) => return,
            (ACT_CLOSED | ACT_DESTROYED, Some(gui)) => {
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        if act == ACT_DESTROYED {
                            gui.closed(&host, true);
                        }
                        gui.closed(&host, false);
                    });
                });
                return;
            }
            (ACT_ASK, Some(gui)) => {
                let taken = gui.request_resize(&host, 0, 10).is_ok()
                    || gui.request_resize(&host, 10, TOO_LARGE).is_ok();
                if taken {
                    self.window_mistake();
                }
                let _ = gui.request_resize(&host, 10, 20);
                std::thread::scope(|scope| {
                    scope.spawn(|| gui.request_hide(&host).is_ok());
                });
                return;
            }
            (ACT_CLOSED | ACT_DESTROYED | ACT_ASK, None) => {
                self.window_mistake();
                return;
            }
            _ => {}
        }
        #[cfg(target_os = "macos")]
        {
            let around = self.windows.around.borrow();
            let gui = self.windows.gui.borrow();
            let view = gui.as_ref().map(|gui| &gui.cocoa);
            let acted = around.as_ref().is_some_and(|it| it.act(act, view));
            if !acted {
                self.window_mistake();
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = act;
    }

    /// Says that the plugin acted, in the main-thread callback after the one
    /// in which it did, once it has done what the clicks since asked.
    pub fn acted(&self) {
        #[cfg(target_os = "macos")]
        if cocoa::take_clicks() & (1 << 1) != 0 {
            self.clicked(1);
        }
        self.changed();
    }

    /// The `AROUND_` bits of the window that last held the view.
    pub fn around(&self) -> u32 {
        #[cfg(target_os = "macos")]
        {
            let around = self.windows.around.borrow();
            let gui = self.windows.gui.borrow();
            let view = gui.as_ref().map(|gui| &gui.cocoa);
            around.as_ref().map_or(0, |it| it.bits(view))
        }
        #[cfg(not(target_os = "macos"))]
        0
    }

    /// The size of the content of that window, as [`packed`] gives it.
    pub fn around_size(&self) -> f64 {
        #[cfg(target_os = "macos")]
        {
            let around = self.windows.around.borrow();
            around.as_ref().map_or(0.0, |it| packed(it.size()))
        }
        #[cfg(not(target_os = "macos"))]
        0.0
    }

    /// Asks the host for what [`WINDOW_ASKS`] and [`WINDOW_CLOSES`] say, in
    /// the call that shows the window and from another thread.
    fn ask(&self, floating: bool) {
        let host = self.host.shared();
        let Some(gui) = host.get_extension::<HostGui>() else {
            self.window_mistake();
            return;
        };
        let mode = self.mode();
        if mode & WINDOW_ASKS != 0 {
            let _ = gui.request_resize(&host, ASKED.width, ASKED.height);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let hidden = gui.request_hide(&host).is_ok();
                    let shown = gui.request_show(&host).is_ok();
                    hidden && shown
                });
            });
        }
        if floating && mode & WINDOW_CLOSES != 0 {
            std::thread::scope(|scope| {
                scope.spawn(|| gui.closed(&host, true));
            });
        }
    }
}

fn supports(mode: u32, configuration: GuiConfiguration) -> bool {
    if mode & WINDOW_NONE != 0 {
        return false;
    }
    let api = configuration.api_type;
    let embeds = configuration.is_floating || mode & WINDOW_FLOATING_ONLY == 0;
    if cfg!(target_os = "macos") {
        return api == GuiApiType::COCOA && embeds;
    }
    if !cfg!(target_os = "linux") {
        return false;
    }
    if api == GuiApiType::X11 {
        embeds
    } else {
        api == GuiApiType::WAYLAND && configuration.is_floating
    }
}

impl PluginGuiImpl for MainThread<'_> {
    fn is_api_supported(&self, configuration: GuiConfiguration) -> bool {
        self.check_thread();
        supports(self.mode(), configuration)
    }

    fn get_preferred_api(&self) -> Option<GuiConfiguration<'_>> {
        let floating = self.mode() & WINDOW_FLOATING_ONLY != 0;
        let api_type = if cfg!(target_os = "macos") {
            GuiApiType::COCOA
        } else {
            GuiApiType::X11
        };
        Some(GuiConfiguration {
            api_type,
            is_floating: floating,
        })
    }

    fn create(&self, configuration: GuiConfiguration) -> Result<(), PluginError> {
        self.check_thread();
        let mut gui = self.windows.gui.borrow_mut();
        if gui.is_some() || !supports(self.mode(), configuration) {
            self.window_mistake();
            return Err(PluginError::Message("cannot create the window"));
        }
        let floating = configuration.is_floating;
        let api_type = configuration.api_type;
        let api = if api_type == GuiApiType::X11 {
            if floating { API_X11_FLOATING } else { API_X11 }
        } else if api_type == GuiApiType::COCOA {
            if floating {
                API_COCOA_FLOATING
            } else {
                API_COCOA
            }
        } else {
            API_WAYLAND
        };
        let created = Gui {
            api,
            size: START,
            shown: false,
            #[cfg(target_os = "linux")]
            x11: if api == API_WAYLAND {
                None
            } else {
                Some(x11::X11::connect(self, floating, START)?)
            },
            #[cfg(target_os = "macos")]
            cocoa: cocoa::Cocoa::new(floating, START).ok_or_else(|| {
                self.window_mistake();
                PluginError::Message("Cocoa is not on this thread")
            })?,
        };
        #[cfg(target_os = "macos")]
        if floating {
            *self.windows.around.borrow_mut() = created.cocoa.floating();
        }
        self.windows.api.set(api);
        self.keep(&created);
        *gui = Some(created);
        Ok(())
    }

    fn destroy(&self) {
        let taken = self.with_gui(|_| ());
        if taken.is_none() {
            return;
        }
        let gui = self.windows.gui.borrow_mut().take();
        #[cfg(target_os = "linux")]
        if let Some(x11) = gui.and_then(|gui| gui.x11) {
            x11.close(self);
        }
        #[cfg(target_os = "macos")]
        if let Some(gui) = gui {
            gui.cocoa.close();
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = gui;
        self.windows.shown.set(false);
        self.windows.destroys.set(self.windows.destroys.get() + 1);
        self.tell();
    }

    /// X11 sizes are in pixels, so a host has nothing to scale.
    fn set_scale(&self, _scale: f64) -> Result<(), PluginError> {
        self.window_mistake();
        Err(PluginError::Message("no scale"))
    }

    fn get_size(&self) -> Option<GuiSize> {
        self.with_gui(|gui| gui.size)
    }

    fn can_resize(&self) -> bool {
        self.check_thread();
        self.mode() & WINDOW_FIXED == 0
    }

    fn get_resize_hints(&self) -> Option<GuiResizeHints> {
        let resizes = self.can_resize();
        Some(GuiResizeHints {
            can_resize_horizontally: resizes,
            can_resize_vertically: resizes,
            strategy: AspectRatioStrategy::Disregard,
        })
    }

    fn adjust_size(&self, size: GuiSize) -> Option<GuiSize> {
        if !self.can_resize() {
            return self.with_gui(|gui| gui.size);
        }
        Some(GuiSize {
            width: (size.width / STEP * STEP).max(STEP),
            height: (size.height / STEP * STEP).max(STEP),
        })
    }

    fn set_size(&self, size: GuiSize) -> Result<(), PluginError> {
        let fixed = !self.can_resize();
        let done = self.with_gui(|gui| {
            if size.width > WIDEST {
                return Ok(false);
            }
            if fixed && size != gui.size {
                return Err(());
            }
            gui.size = size;
            #[cfg(target_os = "linux")]
            if let Some(x11) = &mut gui.x11 {
                x11.resize(size);
            }
            #[cfg(target_os = "macos")]
            gui.cocoa.resize(size);
            Ok(true)
        });
        match done {
            Some(Ok(true)) => {
                if let Some(gui) = &*self.windows.gui.borrow() {
                    self.keep(gui);
                }
                self.tell();
                Ok(())
            }
            Some(Err(())) => {
                self.window_mistake();
                Err(PluginError::Message("the window cannot be resized"))
            }
            _ => Err(PluginError::Message("the window is too wide")),
        }
    }

    fn set_parent(&self, window: Window) -> Result<(), PluginError> {
        let set = self.with_gui(|gui| {
            #[cfg(target_os = "linux")]
            if let (Some(x11), Some(parent)) = (&mut gui.x11, window.as_x11_handle()) {
                return gui.api == API_X11 && x11.embed(parent as u32);
            }
            #[cfg(target_os = "macos")]
            if let Some(parent) = window.as_cocoa_nsview()
                && gui.api == API_COCOA
            {
                // SAFETY: CLAP gives the plugin a view of the host, which
                // lives until the plugin's window is destroyed.
                let around = unsafe { gui.cocoa.embed(parent) };
                let embedded = around.is_some();
                *self.windows.around.borrow_mut() = around;
                return embedded;
            }
            let _ = (gui, &window);
            false
        });
        if set != Some(true) {
            self.window_mistake();
            return Err(PluginError::Message("cannot embed the window"));
        }
        Ok(())
    }

    fn set_transient(&self, _window: Window) -> Result<(), PluginError> {
        Ok(())
    }

    fn suggest_title(&self, title: &str) {
        self.with_gui(|gui| {
            #[cfg(target_os = "linux")]
            if let Some(x11) = &mut gui.x11 {
                x11.title(title);
            }
            #[cfg(target_os = "macos")]
            gui.cocoa.title(title);
            let _ = (gui, title);
        });
    }

    fn show(&self) -> Result<(), PluginError> {
        let floating = self.with_gui(|gui| {
            #[cfg(target_os = "linux")]
            if let Some(x11) = &mut gui.x11
                && !x11.show()
            {
                return None;
            }
            #[cfg(target_os = "macos")]
            gui.cocoa.show(true);
            gui.shown = true;
            Some(gui.api != API_X11 && gui.api != API_COCOA)
        });
        let Some(Some(floating)) = floating else {
            self.window_mistake();
            return Err(PluginError::Message("cannot show the window"));
        };
        if let Some(gui) = &*self.windows.gui.borrow() {
            self.keep(gui);
        }
        self.ask(floating);
        Ok(())
    }

    fn hide(&self) -> Result<(), PluginError> {
        let hidden = self.with_gui(|gui| {
            #[cfg(target_os = "linux")]
            if let Some(x11) = &mut gui.x11 {
                x11.hide();
            }
            #[cfg(target_os = "macos")]
            gui.cocoa.show(false);
            gui.shown = false;
        });
        if let Some(gui) = &*self.windows.gui.borrow() {
            self.keep(gui);
        }
        hidden.ok_or(PluginError::Message("no window"))
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use std::os::fd::{AsFd, AsRawFd, RawFd};

    use clack_extensions::gui::GuiSize;
    use clack_extensions::posix_fd::{FdFlags, HostPosixFd};
    use clack_plugin::prelude::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use crate::MainThread;

    /// The plugin's own connection to the display, and its window: a child
    /// of the host's once it is embedded, or one of its own if it floats.
    pub struct X11 {
        connection: RustConnection,
        window: Option<u32>,
        floating: bool,
        size: GuiSize,
    }

    impl X11 {
        /// Connects to the display that the environment names, and watches
        /// the connection as a file of the plugin.
        pub fn connect(
            main: &MainThread<'_>,
            floating: bool,
            size: GuiSize,
        ) -> Result<Self, PluginError> {
            let (connection, screen) = x11rb::connect(None)
                .map_err(|_| PluginError::Message("cannot connect to the display"))?;
            let root = connection.setup().roots[screen].root;
            let mut x11 = Self {
                connection,
                window: None,
                floating,
                size,
            };
            if floating {
                x11.create(root);
            }
            let fd = x11.fd();
            let files = main.host.shared().get_extension::<HostPosixFd>();
            let registered =
                files.is_some_and(|files| files.register_fd(&main.host, fd, FdFlags::READ).is_ok());
            if !registered {
                return Err(PluginError::Message("the host does not watch files"));
            }
            Ok(x11)
        }

        pub fn fd(&self) -> RawFd {
            self.connection.stream().as_fd().as_raw_fd()
        }

        fn create(&mut self, parent: u32) -> bool {
            let Ok(window) = self.connection.generate_id() else {
                return false;
            };
            let events = EventMask::BUTTON_PRESS | EventMask::STRUCTURE_NOTIFY;
            let aux = CreateWindowAux::new()
                .background_pixel(0x0033_6699)
                .event_mask(events);
            let created = self.connection.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                parent,
                0,
                0,
                self.size.width as u16,
                self.size.height as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &aux,
            );
            self.window = Some(window);
            // The parent must exist by now, or the display says so.
            created.is_ok_and(|cookie| cookie.check().is_ok())
        }

        /// Makes the window a child of the host's `parent`.
        pub fn embed(&mut self, parent: u32) -> bool {
            !self.floating && self.window.is_none() && self.create(parent)
        }

        pub fn title(&mut self, title: &str) {
            if let Some(window) = self.window {
                let _ = self.connection.change_property8(
                    PropMode::REPLACE,
                    window,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    title.as_bytes(),
                );
                self.sync();
            }
        }

        /// Maps the window. The server has done it once this returns.
        pub fn show(&mut self) -> bool {
            let Some(window) = self.window else {
                return false;
            };
            self.connection.map_window(window).is_ok() && self.sync()
        }

        pub fn hide(&mut self) {
            if let Some(window) = self.window {
                let _ = self.connection.unmap_window(window);
                self.sync();
            }
        }

        pub fn resize(&mut self, size: GuiSize) {
            self.size = size;
            if let Some(window) = self.window {
                let aux = ConfigureWindowAux::new()
                    .width(size.width)
                    .height(size.height);
                let _ = self.connection.configure_window(window, &aux);
                self.sync();
            }
        }

        /// The buttons of the clicks in the window since the last look.
        pub fn clicks(&mut self) -> Vec<u8> {
            let mut clicks = Vec::new();
            while let Ok(Some(event)) = self.connection.poll_for_event() {
                if let Event::ButtonPress(press) = event
                    && Some(press.event) == self.window
                {
                    clicks.push(press.detail);
                }
            }
            clicks
        }

        /// Waits until the server has done every request so far.
        fn sync(&self) -> bool {
            let done = self.connection.flush().is_ok();
            done && self
                .connection
                .get_input_focus()
                .is_ok_and(|cookie| cookie.reply().is_ok())
        }

        /// Destroys the window, and lets go of the connection, which the host
        /// no longer watches.
        pub fn close(self, main: &MainThread<'_>) {
            if let Some(window) = self.window {
                let _ = self.connection.destroy_window(window);
                self.sync();
            }
            if let Some(files) = main.host.shared().get_extension::<HostPosixFd>() {
                let _ = files.unregister_fd(&main.host, self.fd());
            }
        }
    }
}

/// The plugin's Cocoa view, in the host's window or in one of its own that
/// floats, and what a user would do with the window that holds it.
#[cfg(target_os = "macos")]
pub mod cocoa {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};

    use clack_extensions::gui::GuiSize;
    use objc2::rc::Retained;
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSApplication, NSBackingStoreType, NSEvent, NSEventModifierFlags, NSEventType, NSView,
        NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    use super::{
        ACT_CLICK, ACT_CLOSE, ACT_ESCAPE, AROUND_CLOSABLE, AROUND_HOLDS, AROUND_RESIZABLE,
        AROUND_SHOWN, AROUND_TITLED, TITLE,
    };

    /// The key code of Escape.
    const ESCAPE: u16 = 53;

    /// The buttons that clicked in a view of the plugin since the last look,
    /// as bits. A view cannot borrow the plugin, so this is the process's.
    static CLICKS: AtomicU32 = AtomicU32::new(0);

    /// The buttons that clicked since the last call.
    pub fn take_clicks() -> u32 {
        CLICKS.swap(0, Ordering::Relaxed)
    }

    define_class!(
        // SAFETY: NSView has no rule for a subclass that this breaks, and
        // `View` does not implement Drop.
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        struct View;

        impl View {
            /// A click reaches the view also in a window that is not active.
            #[unsafe(method(acceptsFirstMouse:))]
            fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
                true
            }

            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, _event: &NSEvent) {
                CLICKS.fetch_or(1 << 1, Ordering::Relaxed);
            }
        }
    );

    fn ns_size(size: GuiSize) -> NSSize {
        NSSize::new(f64::from(size.width), f64::from(size.height))
    }

    /// The view, and the window of its own if it floats.
    pub struct Cocoa {
        view: Retained<View>,
        floating: Option<Retained<NSWindow>>,
    }

    impl Cocoa {
        /// A view of `size`, in a window of its own if `floating`, or `None`
        /// off the process's main thread.
        pub fn new(floating: bool, size: GuiSize) -> Option<Self> {
            let mtm = MainThreadMarker::new()?;
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), ns_size(size));
            // SAFETY: `initWithFrame:` is the initializer of NSView, which
            // `View` keeps, and it takes a rectangle.
            let view: Retained<View> = unsafe { msg_send![View::alloc(mtm), initWithFrame: frame] };
            let floating = floating.then(|| {
                let style = NSWindowStyleMask::Titled;
                let buffered = NSBackingStoreType::Buffered;
                // SAFETY: a new window, with a rectangle, a style and a
                // kind of buffer that AppKit has.
                let window = unsafe {
                    NSWindow::initWithContentRect_styleMask_backing_defer(
                        NSWindow::alloc(mtm),
                        frame,
                        style,
                        buffered,
                        false,
                    )
                };
                // SAFETY: the plugin keeps the window until after it closes
                // it, so closing it must not release it.
                unsafe { window.setReleasedWhenClosed(false) };
                window.setContentView(Some(&view));
                window
            });
            Some(Self { view, floating })
        }

        /// The window that floats, if it does.
        pub fn floating(&self) -> Option<Around> {
            self.floating.clone().map(Around)
        }

        /// Puts the view into the host's view `parent`, and returns the
        /// window that holds it.
        ///
        /// # Safety
        ///
        /// `parent` is null or an `NSView` that lives until [`Self::close`].
        pub unsafe fn embed(&self, parent: *mut c_void) -> Option<Around> {
            if self.floating.is_some() {
                return None;
            }
            // SAFETY: the caller's.
            let parent = unsafe { parent.cast::<NSView>().as_ref() }?;
            parent.addSubview(&self.view);
            parent.window().map(Around)
        }

        pub fn title(&self, title: &str) {
            if let Some(window) = &self.floating {
                window.setTitle(&NSString::from_str(title));
            }
        }

        pub fn show(&self, shown: bool) {
            match &self.floating {
                Some(window) if shown => window.makeKeyAndOrderFront(None),
                Some(window) => window.orderOut(None),
                None => self.view.setHidden(!shown),
            }
        }

        pub fn resize(&self, size: GuiSize) {
            match &self.floating {
                Some(window) => window.setContentSize(ns_size(size)),
                None => self.view.setFrameSize(ns_size(size)),
            }
        }

        /// Takes the view out of the host's window, or closes the window
        /// that floats.
        pub fn close(self) {
            self.view.removeFromSuperview();
            if let Some(window) = &self.floating {
                window.close();
            }
        }
    }

    /// A window that held the plugin's view.
    pub struct Around(Retained<NSWindow>);

    impl Around {
        /// The `AROUND_` bits of the window, whose view is in `cocoa`.
        pub fn bits(&self, cocoa: Option<&Cocoa>) -> u32 {
            let window = &*self.0;
            let style = window.styleMask();
            let holder = cocoa.and_then(|cocoa| cocoa.view.window());
            let holds = holder.is_some_and(|holder| std::ptr::eq(&*holder, window));
            let titled = window.title().to_string() == TITLE;
            let each = [
                (window.isVisible(), AROUND_SHOWN),
                (titled, AROUND_TITLED),
                (style.contains(NSWindowStyleMask::Closable), AROUND_CLOSABLE),
                (
                    style.contains(NSWindowStyleMask::Resizable),
                    AROUND_RESIZABLE,
                ),
                (holds, AROUND_HOLDS),
            ];
            each.into_iter()
                .filter(|(has, _)| *has)
                .fold(0, |bits, (_, bit)| bits | bit)
        }

        /// The size of its content.
        pub fn size(&self) -> GuiSize {
            let content = self.0.contentRectForFrameRect(self.0.frame()).size;
            GuiSize {
                width: content.width.round() as u32,
                height: content.height.round() as u32,
            }
        }

        /// Acts as a user would with the window, whose view is in `cocoa`:
        /// clicks its close button, presses Escape in it, clicks in the view
        /// or gives it a size. Returns whether it could.
        pub fn act(&self, act: f64, cocoa: Option<&Cocoa>) -> bool {
            let Some(mtm) = MainThreadMarker::new() else {
                return false;
            };
            let window = &*self.0;
            let app = NSApplication::sharedApplication(mtm);
            let number = window.windowNumber();
            let none = NSEventModifierFlags::empty();
            match act {
                ACT_CLOSE => window.performClose(None),
                ACT_ESCAPE => {
                    let escape = NSString::from_str("\u{1b}");
                    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                        NSEventType::KeyDown,
                        NSPoint::new(0.0, 0.0),
                        none,
                        0.0,
                        number,
                        None,
                        &escape,
                        &escape,
                        false,
                        ESCAPE,
                    );
                    let Some(event) = event else {
                        return false;
                    };
                    app.postEvent_atStart(&event, false);
                }
                ACT_CLICK => {
                    let Some(cocoa) = cocoa else {
                        return false;
                    };
                    let bounds = cocoa.view.bounds();
                    let middle = NSPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0);
                    let at = cocoa.view.convertPoint_toView(middle, None);
                    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
                        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                            kind, at, none, 0.0, number, None, 0, 1, 1.0,
                        );
                        let Some(event) = event else {
                            return false;
                        };
                        app.postEvent_atStart(&event, false);
                    }
                }
                packed if packed >= 65536.0 => {
                    let width = (packed / 65536.0).floor();
                    window.setContentSize(NSSize::new(width, packed - width * 65536.0));
                }
                _ => return false,
            }
            true
        }
    }
}
