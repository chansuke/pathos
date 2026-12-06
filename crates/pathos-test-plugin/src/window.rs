//! A small window of the plugin, for the tests of the host's plugin windows
//! (ADR 41), which opens only when a test asks for it. On Linux it supports
//! X11, embedded in the host's window or floating, and Wayland, floating, as
//! [`WINDOW`](crate::WINDOW) allows. Its X11 window is real, on the display
//! that the host's environment names, and the plugin watches its connection
//! as a file of CLAP's `posix-fd-support`, as real plugins do. Its Wayland
//! window is only said to open, since no test has a Wayland server.
//!
//! A click in the X11 window changes the plugin as a user would: the left
//! button makes a gesture on the gain, which the plugin reports in its next
//! block or flush, and the right one marks its state as changed. Each call
//! that CLAP does not allow, such as one after `destroy`, is kept in
//! [`MISTAKES`](crate::MISTAKES) as [`MISTAKE_WINDOW`].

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
    if mode & WINDOW_NONE != 0 || !cfg!(target_os = "linux") {
        return false;
    }
    let api = configuration.api_type;
    if api == GuiApiType::X11 {
        configuration.is_floating || mode & WINDOW_FLOATING_ONLY == 0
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
        Some(GuiConfiguration {
            api_type: GuiApiType::X11,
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
        let api = match (configuration.api_type == GuiApiType::X11, floating) {
            (true, false) => API_X11,
            (true, true) => API_X11_FLOATING,
            _ => API_WAYLAND,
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
        };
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
        #[cfg(not(target_os = "linux"))]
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
        let parent = window.as_x11_handle();
        let set = self.with_gui(|gui| {
            #[cfg(target_os = "linux")]
            if let (Some(x11), Some(parent)) = (&mut gui.x11, parent) {
                return gui.api == API_X11 && x11.embed(parent as u32);
            }
            let _ = (gui, parent);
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
            gui.shown = true;
            Some(gui.api != API_X11)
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
