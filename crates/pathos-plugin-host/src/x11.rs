//! The host's own X11 window, in which a plugin embeds its window (ADR 41).
//! This is the only code of the host that talks to a display server on
//! Linux. Its connection is plain Rust; the main loop waits for its file, and
//! the host reads at most a limited number of events in each round.

use std::os::fd::{AsFd, BorrowedFd};

use clack_extensions::gui::{GuiSize, Window};
use x11rb::connection::Connection;
use x11rb::properties::WmSizeHints;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::window::{Event, LARGEST, SMALLEST, Screens, no_kind};

/// The keysym of Escape.
const ESCAPE: u32 = 0xff1b;

/// Nothing is needed before a window: each one connects to its display.
pub fn prepare() -> Result<(), String> {
    Ok(())
}

/// A top-level window of the host, on a connection of its own, which is
/// destroyed when it is dropped.
pub struct HostWindow {
    display: Display,
    window: u32,
}

impl HostWindow {
    /// A window on the X11 display of `screens`, with the title and size,
    /// which is not shown yet. It can be resized if `resizable`.
    pub fn open(
        screens: &Screens,
        title: &str,
        size: GuiSize,
        resizable: bool,
    ) -> Result<Self, String> {
        let name = screens.x11.as_deref().ok_or_else(no_kind)?;
        let mut display = Display::connect(name)?;
        let window = display.create(title, size, resizable)?;
        Ok(Self { display, window })
    }

    /// The window as CLAP gives it to the plugin as its parent.
    pub fn parent(&self) -> Window<'static, 'static> {
        Window::from_x11_handle(self.window.into())
    }

    pub fn show(&self) {
        self.display.show(self.window);
    }

    pub fn hide(&self) {
        self.display.hide(self.window);
    }

    pub fn resize(&self, size: GuiSize) {
        self.display.resize(self.window, size);
    }

    pub fn limit(&self, size: GuiSize, resizable: bool) -> Result<(), String> {
        self.display.limit(self.window, size, resizable)
    }

    /// Returns once the display has done every request before.
    pub fn sync(&self) -> Result<(), String> {
        self.display.sync()
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        self.display.destroy(self.window);
    }
}

/// What happened to `window`, from at most `limit` events of its display,
/// and whether more may wait. Without a window of the host there are none:
/// a floating window is on the plugin's own connection.
pub fn events(window: Option<&mut HostWindow>, limit: usize) -> (Vec<Event>, bool) {
    match window {
        Some(window) => window.display.events(window.window, limit),
        None => (Vec::new(), false),
    }
}

/// The file of the display of `window`, which the main loop waits for.
pub fn fd(window: Option<&HostWindow>) -> Option<BorrowedFd<'_>> {
    window.map(|window| window.display.fd())
}

struct Atoms {
    protocols: u32,
    delete: u32,
    name: u32,
    utf8: u32,
}

/// A connection to a display, and one top-level window on it.
struct Display {
    connection: RustConnection,
    root: u32,
    black: u32,
    atoms: Atoms,
    /// The key codes that type Escape.
    escape: Vec<u8>,
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("the X11 display fails: {error}")
}

impl Display {
    pub fn connect(name: &str) -> Result<Self, String> {
        let (connection, screen) = x11rb::connect(Some(name))
            .map_err(|error| format!("cannot connect to the X11 display {name}: {error}"))?;
        let screen = connection.setup().roots.get(screen);
        let screen = screen.ok_or_else(|| failed("it has no such screen"))?;
        let (root, black) = (screen.root, screen.black_pixel);
        let atom = |name: &str| -> Result<u32, String> {
            let cookie = connection.intern_atom(false, name.as_bytes());
            Ok(cookie.map_err(failed)?.reply().map_err(failed)?.atom)
        };
        let atoms = Atoms {
            protocols: atom("WM_PROTOCOLS")?,
            delete: atom("WM_DELETE_WINDOW")?,
            name: atom("_NET_WM_NAME")?,
            utf8: atom("UTF8_STRING")?,
        };
        let escape = escape(&connection)?;
        Ok(Self {
            connection,
            root,
            black,
            atoms,
            escape,
        })
    }

    /// The file that has bytes when the display sends something.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.connection.stream().as_fd()
    }

    /// A window with the title and size, which is not shown yet. It can be
    /// resized if `resizable`.
    pub fn create(&mut self, title: &str, size: GuiSize, resizable: bool) -> Result<u32, String> {
        let window = self.connection.generate_id().map_err(failed)?;
        let events = EventMask::STRUCTURE_NOTIFY | EventMask::KEY_PRESS;
        let aux = CreateWindowAux::new()
            .background_pixel(self.black)
            .event_mask(events);
        let created = self.connection.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            self.root,
            0,
            0,
            side(size.width),
            side(size.height),
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &aux,
        );
        created.map_err(failed)?;
        let replace = PropMode::REPLACE;
        let title = title.as_bytes();
        let class = b"pathos-plugin-host\0pathos\0";
        let set = [
            self.connection.change_property32(
                replace,
                window,
                self.atoms.protocols,
                AtomEnum::ATOM,
                &[self.atoms.delete],
            ),
            self.connection.change_property8(
                replace,
                window,
                self.atoms.name,
                self.atoms.utf8,
                title,
            ),
            self.connection.change_property8(
                replace,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                title,
            ),
            self.connection.change_property8(
                replace,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                class,
            ),
        ];
        for cookie in set {
            cookie.map_err(failed)?;
        }
        self.limit(window, size, resizable)?;
        // The plugin makes its window in this one through a connection of
        // its own, so the display must have this one first.
        self.sync()?;
        Ok(window)
    }

    /// Tells the window manager whether the window can be resized, and to at
    /// most what.
    pub fn limit(&self, window: u32, size: GuiSize, resizable: bool) -> Result<(), String> {
        let fixed = (signed(size.width), signed(size.height));
        let mut hints = WmSizeHints::new();
        if resizable {
            hints.min_size = Some((signed(SMALLEST), signed(SMALLEST)));
            hints.max_size = Some((signed(LARGEST), signed(LARGEST)));
        } else {
            hints.min_size = Some(fixed);
            hints.max_size = Some(fixed);
        }
        let set = hints.set_normal_hints(&self.connection, window);
        set.map_err(failed)?;
        Ok(())
    }

    pub fn show(&self, window: u32) {
        let _ = self.connection.map_window(window);
        let _ = self.connection.flush();
    }

    pub fn hide(&self, window: u32) {
        let _ = self.connection.unmap_window(window);
        let _ = self.connection.flush();
    }

    pub fn resize(&self, window: u32, size: GuiSize) {
        let aux = ConfigureWindowAux::new()
            .width(size.width)
            .height(size.height);
        let _ = self.connection.configure_window(window, &aux);
        let _ = self.connection.flush();
    }

    /// Destroys the window, and returns once the display has done it.
    pub fn destroy(&self, window: u32) {
        let _ = self.connection.destroy_window(window);
        let _ = self.sync();
    }

    /// Returns once the display has done every request before.
    pub fn sync(&self) -> Result<(), String> {
        self.connection.flush().map_err(failed)?;
        let cookie = self.connection.get_input_focus().map_err(failed)?;
        cookie.reply().map_err(failed)?;
        Ok(())
    }

    /// What happened to `window`, from at most `limit` events, and whether
    /// more may wait. The sizes come as the last one.
    pub fn events(&mut self, window: u32, limit: usize) -> (Vec<Event>, bool) {
        use x11rb::protocol::Event as X;
        let mut events = Vec::new();
        let mut size = None;
        let mut more = true;
        for _ in 0..limit {
            match self.connection.poll_for_event() {
                Ok(Some(X::ClientMessage(message)))
                    if message.window == window
                        && message.type_ == self.atoms.protocols
                        && message.data.as_data32()[0] == self.atoms.delete =>
                {
                    events.push(Event::Close);
                }
                Ok(Some(X::KeyPress(key)))
                    if key.event == window && self.escape.contains(&key.detail) =>
                {
                    events.push(Event::Close);
                }
                Ok(Some(X::ConfigureNotify(configure))) if configure.window == window => {
                    size = Some(GuiSize {
                        width: configure.width.into(),
                        height: configure.height.into(),
                    });
                }
                Ok(Some(X::DestroyNotify(destroyed))) if destroyed.window == window => {
                    events.push(Event::Gone);
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    more = false;
                    break;
                }
                Err(_) => {
                    events.push(Event::Gone);
                    more = false;
                    break;
                }
            }
        }
        events.extend(size.map(Event::Resized));
        (events, more)
    }
}

/// The key codes whose first keysym is Escape.
fn escape(connection: &RustConnection) -> Result<Vec<u8>, String> {
    let setup = connection.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let count = last.saturating_sub(first).saturating_add(1);
    let mapping = connection.get_keyboard_mapping(first, count);
    let mapping = mapping.map_err(failed)?.reply().map_err(failed)?;
    let per = usize::from(mapping.keysyms_per_keycode).max(1);
    let codes = mapping.keysyms.chunks(per).zip(first..=last);
    Ok(codes
        .filter(|(keysyms, _)| keysyms.first() == Some(&ESCAPE))
        .map(|(_, code)| code)
        .collect())
}

/// A side of a window as X11 takes it, which [`LARGEST`] keeps in range.
fn side(length: u32) -> u16 {
    u16::try_from(length).unwrap_or(u16::MAX)
}

fn signed(length: u32) -> i32 {
    i32::try_from(length).unwrap_or(i32::MAX)
}
