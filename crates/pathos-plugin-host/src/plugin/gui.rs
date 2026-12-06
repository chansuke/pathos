//! The plugin's own window (CLAP's `gui`, ADR 41), on the host's main
//! thread, in CLAP's order: check the kind, create, read the size and
//! whether it can resize, embed it or suggest a title, then show it. It is
//! hidden and destroyed on the main thread too, before the plugin, and never
//! from inside a call of the plugin: what the plugin asks of its window on
//! any thread waits in [`WindowAsked`](crate::callbacks::WindowAsked) for
//! [`Plugin::serve_window`].
//!
//! The host's process owns the window in which it embeds the plugin's, so it
//! closes with the process. A user closes it with its close button or
//! Escape; that closes only the window, and the app hears of it.
//!
//! The window of the host is the system's (`system`): an X11 one on Linux
//! and a Cocoa one on macOS. Everything else here is the same on both.

use std::ffi::CString;
use std::os::fd::BorrowedFd;
use std::sync::atomic::Ordering;

use clack_extensions::gui::{GuiSize, PluginGui};
use clack_host::prelude::PluginMainThreadHandle;
use pathos_plugin_ipc::message::Reply;

use super::{Failure, Plugin};
use crate::callbacks::{DESTROYED, HIDDEN, HIDE, SHOW};
#[cfg(target_os = "macos")]
use crate::cocoa as system;
use crate::window::{self, Event, Kind, Screens};
#[cfg(target_os = "linux")]
use crate::x11 as system;

/// The most events of the system that one round of the main loop handles,
/// so that a busy display leaves room for the rest.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const EVENTS_AT_ONCE: usize = 64;

/// The host's window, in which the plugin's is embedded. It is destroyed
/// when it is dropped, which is after the plugin's window.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Own {
    host: system::HostWindow,
    /// Its size as the system last had it from the host or the user.
    size: GuiSize,
}

/// A window that the plugin created and has not destroyed.
pub struct Open {
    /// The size of the plugin's window, if it is embedded.
    size: GuiSize,
    resizable: bool,
    shown: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    own: Option<Own>,
}

impl Open {
    fn new() -> Self {
        Self {
            size: GuiSize {
                width: 0,
                height: 0,
            },
            resizable: false,
            shown: false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            own: None,
        }
    }

    /// Lets the host's window go, once the plugin's window is destroyed.
    fn release(self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let _destroyed_here = self.own;
    }

    /// Makes the host's window, and gives it to the plugin as the parent of
    /// its window.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn embed(
        &mut self,
        gui: PluginGui,
        handle: &PluginMainThreadHandle,
        title: &str,
        screens: &Screens,
    ) -> Result<(), Failure> {
        let size = gui.get_size(handle).and_then(window::asked);
        self.size = size.ok_or("it gives no size, or one that is too large")?;
        self.resizable = gui.can_resize(handle);
        let outer = window::around(self.size);
        let host = system::HostWindow::open(screens, title, outer, self.resizable)?;
        let own = self.own.insert(Own { host, size: outer });
        // SAFETY: the host's window lives until `Own` is dropped, which is
        // only after the plugin's window is destroyed (`destroy`).
        unsafe { gui.set_parent(handle, own.host.parent()) }.map_err(|error| error.to_string())?;
        own.host.show();
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn embed(
        &mut self,
        _gui: PluginGui,
        _handle: &PluginMainThreadHandle,
        _title: &str,
        _screens: &Screens,
    ) -> Result<(), Failure> {
        Err(window::no_kind())
    }

    /// Shows or hides the host's window.
    fn show_own(&self, shown: bool) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(own) = &self.own {
            if shown {
                own.host.show();
            } else {
                own.host.hide();
            }
        }
        let _ = shown;
    }

    /// Makes the host's window fit a plugin's window of `size`.
    fn fit(&mut self, size: GuiSize) {
        self.size = size;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(own) = &mut self.own {
            let outer = window::around(size);
            if outer != own.size {
                own.size = outer;
                own.host.resize(outer);
            }
        }
    }

    /// Returns once the system has shown the window.
    fn sync(&self) -> Result<(), Failure> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(own) = &self.own {
            own.host.sync()?;
        }
        Ok(())
    }
}

/// Readies the system for a window, before the plugin creates one.
fn prepare() -> Result<(), Failure> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return system::prepare();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Err(window::no_kind())
}

/// Opens a window of `kind`, which the plugin has created, and shows it. If
/// that fails, the window is destroyed.
fn start(
    kind: Kind,
    gui: PluginGui,
    handle: &PluginMainThreadHandle,
    title: &str,
    screens: &Screens,
) -> Result<Open, Failure> {
    let mut open = Open::new();
    let started = if kind.is_embedded() {
        open.embed(gui, handle, title, screens)
    } else {
        if let Ok(title) = CString::new(title) {
            gui.suggest_title(handle, &title);
        }
        Ok(())
    };
    let shown = started.and_then(|()| {
        gui.show(handle).map_err(|error| error.to_string())?;
        open.sync()
    });
    match shown {
        Ok(()) => {
            open.shown = true;
            Ok(open)
        }
        Err(reason) => {
            gui.destroy(handle);
            // The host's window goes after the plugin's.
            open.release();
            Err(format!("its {} window cannot open: {reason}", kind.name()))
        }
    }
}

impl Plugin {
    fn gui(&self) -> Option<PluginGui> {
        self.extension()
    }

    /// Opens the plugin's window with `title`, of the first kind that the
    /// plugin supports on `screens`, or shows it again. A kind whose window
    /// fails after the plugin created it is not followed by another one.
    /// The system is prepared for windows only once the plugin supports one
    /// of them, so a plugin without one starts nothing of the system.
    pub fn open_window(&mut self, title: &str, screens: &Screens) -> Result<(), Failure> {
        let gui = self.gui().ok_or("the plugin has no window of its own")?;
        if self.window.is_some() {
            return self.set_shown(true);
        }
        let kinds = window::kinds(screens);
        if kinds.is_empty() {
            return Err(window::no_kind());
        }
        // Nothing that the plugin asked of an earlier window is done to
        // this one.
        self.asked.window.clear();
        let handle = self.instance.plugin_handle();
        let mut refused = Vec::new();
        let (supported, unsupported): (Vec<_>, Vec<_>) = kinds
            .into_iter()
            .partition(|kind| gui.is_api_supported(&handle, kind.configuration()));
        refused.extend(unsupported.into_iter().map(Kind::name));
        if !supported.is_empty() {
            prepare()?;
        }
        for kind in supported {
            if gui.create(&handle, kind.configuration()).is_err() {
                refused.push(kind.name());
                continue;
            }
            self.window = Some(start(kind, gui, &handle, title, screens)?);
            return Ok(());
        }
        Err(format!(
            "the plugin has none of the windows that this display has: it refused {}",
            refused.join(", ")
        ))
    }

    /// Hides and destroys the plugin's window, if it has one. Then the
    /// host's window goes.
    pub fn close_window(&mut self) {
        let Some(open) = self.window.take() else {
            return;
        };
        if let Some(gui) = self.gui() {
            let handle = self.instance.plugin_handle();
            if open.shown {
                let _ = gui.hide(&handle);
            }
            gui.destroy(&handle);
        }
        open.release();
    }

    /// Destroys the plugin's window, which it has destroyed or whose parent
    /// is gone, without hiding it.
    fn window_destroyed(&mut self) {
        let Some(open) = self.window.take() else {
            return;
        };
        if let Some(gui) = self.gui() {
            gui.destroy(&self.instance.plugin_handle());
        }
        open.release();
    }

    fn set_shown(&mut self, shown: bool) -> Result<(), Failure> {
        let gui = self.gui();
        let (Some(gui), Some(open)) = (gui, &mut self.window) else {
            return Ok(());
        };
        if open.shown == shown {
            return Ok(());
        }
        let handle = self.instance.plugin_handle();
        if shown {
            open.show_own(true);
            gui.show(&handle).map_err(|error| error.to_string())?;
        } else {
            let _ = gui.hide(&handle);
            open.show_own(false);
        }
        open.shown = shown;
        Ok(())
    }

    /// Does what the plugin asked of its window, and what the user did with
    /// the host's window, and tells the app when the window closed. Returns
    /// whether events of the system may still wait. On macOS they are the
    /// process's, so they are handled also without a window.
    pub fn serve_window(&mut self, tell: &mut impl FnMut(Reply)) -> bool {
        let asked = &self.asked.window;
        let closed = asked.closed.swap(0, Ordering::AcqRel);
        let visible = asked.visible.swap(0, Ordering::AcqRel);
        let size = asked.size.swap(0, Ordering::AcqRel);
        let hints = asked.hints.swap(false, Ordering::AcqRel);
        let Some(open) = &mut self.window else {
            return self.window_events(tell);
        };
        if closed == DESTROYED {
            self.window_destroyed();
            tell(Reply::WindowClosed);
            return self.window_events(tell);
        }
        if closed == HIDDEN {
            // The plugin hid its window itself.
            open.shown = false;
            open.show_own(false);
            tell(Reply::WindowClosed);
        }
        let _ = match visible {
            SHOW => self.set_shown(true),
            HIDE => self.set_shown(false),
            _ => Ok(()),
        };
        if hints {
            self.hints_changed();
        }
        if size != 0
            && let Some(open) = &mut self.window
        {
            open.fit(GuiSize::unpack_from_u64(size));
        }
        self.window_events(tell)
    }

    /// Reads again whether the plugin can resize, and tells the display.
    fn hints_changed(&mut self) {
        let gui = self.gui();
        let (Some(gui), Some(open)) = (gui, &mut self.window) else {
            return;
        };
        open.resizable = gui.can_resize(&self.instance.plugin_handle());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(own) = &open.own {
            let _ = own.host.limit(own.size, open.resizable);
        }
    }

    /// Handles at most [`EVENTS_AT_ONCE`] events of the system, and does
    /// what the user did with the host's window. Returns whether more
    /// events may wait.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn window_events(&mut self, tell: &mut impl FnMut(Reply)) -> bool {
        let own = self.window.as_mut().and_then(|open| open.own.as_mut());
        let (events, more) = system::events(own.map(|own| &mut own.host), EVENTS_AT_ONCE);
        for event in events {
            match event {
                Event::Close => {
                    self.close_window();
                    tell(Reply::WindowClosed);
                    return more;
                }
                Event::Gone => {
                    self.window_destroyed();
                    tell(Reply::WindowClosed);
                    return more;
                }
                Event::Resized(size) => self.resized(size),
            }
        }
        more
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn window_events(&mut self, _tell: &mut impl FnMut(Reply)) -> bool {
        false
    }

    /// The user gave the host's window the size `to`. The plugin adjusts it
    /// and takes it if it can resize; otherwise, or if it refuses, the
    /// window gets back the size of the plugin's.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn resized(&mut self, to: GuiSize) {
        let gui = self.gui();
        let handle = self.instance.plugin_handle();
        let (Some(gui), Some(open)) = (gui, &mut self.window) else {
            return;
        };
        let Some(own) = &mut open.own else {
            return;
        };
        if to == own.size {
            return;
        }
        own.size = to;
        if open.resizable {
            let wanted = gui.adjust_size(&handle, to).unwrap_or(to);
            let taken = window::asked(wanted).filter(|size| gui.set_size(&handle, *size).is_ok());
            if let Some(size) = taken {
                open.size = size;
            }
        }
        open.fit(open.size);
    }

    /// The file of the display of the host's window, if one is open and the
    /// system has one: only X11 does.
    pub fn window_fd(&self) -> Option<BorrowedFd<'_>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return system::fd(self.window.as_ref()?.own.as_ref().map(|own| &own.host));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        None
    }
}

/// The test plugin in the process of the test, with a floating Wayland
/// window, which needs no display: the plugin only says that it opens.
/// `tests/window.rs` opens real X11 windows on a display of its own, and
/// real Cocoa windows on macOS. Only the main thread of a process may open
/// those, which a test here is not, so these run only on Linux, and
/// `tests/window.rs` checks the same through the host on macOS.
#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};

    use pathos_plugin_ipc::wait::{Sleeper, pipe};
    use pathos_test_plugin::{ID, WINDOW_API};

    use super::*;
    use crate::callbacks::Asked;

    /// The plugin, and the ends of the pipes that it wakes.
    fn load() -> (Plugin, [Sleeper; 2]) {
        let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
        let file = std::env::current_exe().unwrap().with_file_name(name);
        let (audio, waker) = pipe().unwrap();
        let (main, wakes_main) = pipe().unwrap();
        let plugin = Plugin::load(&file, ID, Asked::new(wakes_main), waker).unwrap();
        (plugin, [audio, main])
    }

    fn value(plugin: &mut Plugin, id: u32) -> f64 {
        let parameters = plugin.parameters();
        parameters.iter().find(|p| p.id == id).unwrap().value
    }

    fn serve(plugin: &mut Plugin) -> Vec<Reply> {
        let mut told = Vec::new();
        assert!(!plugin.serve_window(&mut |reply| told.push(reply)));
        told
    }

    #[test]
    fn without_a_display_no_window_is_created() {
        let (mut plugin, _woken) = load();
        let refused = plugin.open_window("a", &Screens::default());
        assert_eq!(refused, Err(window::no_kind()));
        assert_eq!(value(&mut plugin, WINDOW_API), 0.0);
        assert!(serve(&mut plugin).is_empty());
    }

    /// The window that these tests open floats on Wayland.
    mod wayland {
        use clack_extensions::gui::HostGuiImpl;
        use pathos_test_plugin::window::API_WAYLAND;
        use pathos_test_plugin::{MISTAKES, WINDOW_DESTROYS, WINDOW_SHOWN};

        use super::*;
        use crate::callbacks::Shared;

        const WAYLAND: Screens = Screens {
            x11: None,
            wayland: true,
        };

        /// CLAP requires that the window is destroyed before its plugin, and
        /// the test plugin ends the process otherwise.
        #[test]
        fn a_window_is_destroyed_before_its_plugin() {
            let (mut plugin, _woken) = load();
            plugin.open_window("a", &WAYLAND).unwrap();
            assert_eq!(value(&mut plugin, WINDOW_API), API_WAYLAND);
            assert_eq!(value(&mut plugin, WINDOW_SHOWN), 1.0);
            drop(plugin);
        }

        /// A window that the plugin closed is told once, and one that it
        /// destroyed is destroyed once, by the main thread, whatever it said
        /// after. A size that is not valid is refused.
        #[test]
        fn what_the_plugin_says_of_its_window_is_done_once_after_its_call() {
            let (mut plugin, _woken) = load();
            let shared = Shared(plugin.asked.clone());
            plugin.open_window("a", &WAYLAND).unwrap();
            assert!(serve(&mut plugin).is_empty());
            shared.closed(false);
            assert_eq!(serve(&mut plugin), [Reply::WindowClosed]);
            assert!(serve(&mut plugin).is_empty());
            plugin.open_window("a", &WAYLAND).unwrap();
            assert_eq!(value(&mut plugin, WINDOW_SHOWN), 1.0);

            shared.closed(true);
            shared.closed(false);
            assert_eq!(serve(&mut plugin), [Reply::WindowClosed]);
            assert_eq!(value(&mut plugin, WINDOW_DESTROYS), 1.0);
            shared.closed(true);
            assert!(serve(&mut plugin).is_empty(), "no window is left");
            plugin.close_window();
            assert_eq!(value(&mut plugin, WINDOW_DESTROYS), 1.0);

            let size = |width, height| GuiSize { width, height };
            assert!(shared.request_resize(size(0, 10)).is_err());
            assert!(
                shared
                    .request_resize(size(10, window::LARGEST + 1))
                    .is_err()
            );
            shared.request_resize(size(10, 20)).unwrap();
            let asked = plugin.asked.window.size.load(Ordering::Acquire);
            assert_eq!(GuiSize::unpack_from_u64(asked), size(10, 20));
            // A new window forgets what was asked of the old one.
            shared.request_hide().unwrap();
            plugin.open_window("a", &WAYLAND).unwrap();
            assert!(serve(&mut plugin).is_empty());
            assert_eq!(value(&mut plugin, WINDOW_SHOWN), 1.0);
            assert_eq!(value(&mut plugin, MISTAKES), 0.0);
            plugin.close_window();
        }
    }
}
