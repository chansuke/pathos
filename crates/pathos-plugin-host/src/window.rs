//! The rules for the plugin's own window (CLAP's `gui`, ADR 41): which kinds
//! of window to try on this system, in which order, and which sizes the host
//! takes. `plugin::gui` opens and serves the window with them, and the window
//! of the host is the system's: `x11` on Linux and `cocoa` on macOS.
//!
//! Common plugins refuse a floating window, so the host first makes a window
//! of its own and embeds the plugin's in it. CLAP's Wayland API has floating
//! windows only, so on Linux the host's window is an X11 one, also through
//! XWayland, and a plugin that cannot be embedded gets a floating Wayland
//! window, and then a floating X11 one. On macOS it is a Cocoa window, and
//! then a floating Cocoa one. A window that fails after it was created is not
//! followed by another kind.

use std::ffi::OsString;

use clack_extensions::gui::{GuiApiType, GuiConfiguration, GuiSize};

/// The smallest side of the host's window. A plugin's smaller window sits in
/// its corner.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    expect(dead_code, reason = "only Linux and macOS embed a plugin's window")
)]
pub const SMALLEST: u32 = 100;
/// The largest side of a plugin's window that the host takes.
pub const LARGEST: u32 = 16_384;

/// The display servers that the host can open windows on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screens {
    /// The name of the X11 display, which XWayland also has.
    pub x11: Option<String>,
    /// Whether a Wayland display is named, which the plugin connects to.
    pub wayland: bool,
}

impl Screens {
    /// From the values of `DISPLAY` and `WAYLAND_DISPLAY`. One that is empty
    /// or not text names none.
    pub fn new(display: Option<OsString>, wayland: Option<OsString>) -> Self {
        let x11 = display.and_then(|name| name.into_string().ok());
        Self {
            x11: x11.filter(|name| !name.is_empty()),
            wayland: wayland.is_some_and(|name| !name.is_empty()),
        }
    }
}

/// A kind of window that CLAP has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// In a window of the host.
    X11,
    WaylandFloating,
    X11Floating,
    /// In a window of the host.
    Cocoa,
    CocoaFloating,
}

impl Kind {
    pub fn configuration(self) -> GuiConfiguration<'static> {
        let (api_type, is_floating) = match self {
            Self::X11 => (GuiApiType::X11, false),
            Self::WaylandFloating => (GuiApiType::WAYLAND, true),
            Self::X11Floating => (GuiApiType::X11, true),
            Self::Cocoa => (GuiApiType::COCOA, false),
            Self::CocoaFloating => (GuiApiType::COCOA, true),
        };
        GuiConfiguration {
            api_type,
            is_floating,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::X11 => "embedded X11",
            Self::WaylandFloating => "floating Wayland",
            Self::X11Floating => "floating X11",
            Self::Cocoa => "embedded Cocoa",
            Self::CocoaFloating => "floating Cocoa",
        }
    }

    /// Whether the plugin's window is embedded in one of the host.
    pub fn is_embedded(self) -> bool {
        !self.configuration().is_floating
    }
}

/// The kinds to try, in order, on the `screens` of this system: on Linux
/// those of its displays, and on macOS both kinds of Cocoa, whose window
/// server the host finds only once it opens a window.
pub fn kinds(screens: &Screens) -> Vec<Kind> {
    if cfg!(target_os = "macos") {
        return vec![Kind::Cocoa, Kind::CocoaFloating];
    }
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let x11 = screens.x11.is_some();
    let each = [
        (Kind::X11, x11),
        (Kind::WaylandFloating, screens.wayland),
        (Kind::X11Floating, x11),
    ];
    each.into_iter()
        .filter_map(|(kind, has)| has.then_some(kind))
        .collect()
}

/// Why no kind can be tried.
pub fn no_kind() -> String {
    if cfg!(target_os = "linux") {
        "no display is named: neither DISPLAY nor WAYLAND_DISPLAY is set".to_owned()
    } else {
        "a plugin's window opens only on Linux and macOS".to_owned()
    }
}

/// What happened to the host's window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The user asked to close it, with the close button or Escape.
    Close,
    /// It has this size now.
    Resized(GuiSize),
    /// It, or the connection to the display, is gone.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "only an X11 display can go away")
    )]
    Gone,
}

/// A size that the plugin gives or asks for, if neither side is 0 or over
/// [`LARGEST`].
pub fn asked(size: GuiSize) -> Option<GuiSize> {
    let fits = |side| (1..=LARGEST).contains(&side);
    (fits(size.width) && fits(size.height)).then_some(size)
}

/// The size of the host's window around a plugin's window of `size`: at
/// least [`SMALLEST`] on each side.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    expect(dead_code, reason = "only Linux and macOS embed a plugin's window")
)]
pub fn around(size: GuiSize) -> GuiSize {
    GuiSize {
        width: size.width.max(SMALLEST),
        height: size.height.max(SMALLEST),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: u32, height: u32) -> GuiSize {
        GuiSize { width, height }
    }

    #[test]
    fn the_kinds_follow_the_displays_and_embedding_comes_first() {
        let screens = |x11: Option<&str>, wayland| Screens {
            x11: x11.map(str::to_owned),
            wayland,
        };
        let cocoa = [Kind::Cocoa, Kind::CocoaFloating];
        let linux = |kinds: &[Kind]| {
            if cfg!(target_os = "linux") {
                kinds.to_vec()
            } else if cfg!(target_os = "macos") {
                cocoa.to_vec()
            } else {
                Vec::new()
            }
        };
        let all = [Kind::X11, Kind::WaylandFloating, Kind::X11Floating];
        assert_eq!(kinds(&screens(Some(":0"), true)), linux(&all));
        let x11 = [Kind::X11, Kind::X11Floating];
        assert_eq!(kinds(&screens(Some(":0"), false)), linux(&x11));
        let wayland = [Kind::WaylandFloating];
        assert_eq!(kinds(&screens(None, true)), linux(&wayland));
        assert_eq!(kinds(&screens(None, false)), linux(&[]));
        for kind in all.into_iter().chain(cocoa) {
            let floating = kind.configuration().is_floating;
            let embedded = matches!(kind, Kind::X11 | Kind::Cocoa);
            assert_eq!(floating, !embedded, "{kind:?}");
            assert_eq!(kind.is_embedded(), embedded, "{kind:?}");
            assert!(
                kind.name()
                    .contains(if floating { "floating" } else { "embedded" })
            );
        }
        let wayland = Kind::WaylandFloating.configuration().api_type;
        assert_eq!(wayland, GuiApiType::WAYLAND);
        assert_eq!(Kind::X11Floating.configuration().api_type, GuiApiType::X11);
        for kind in cocoa {
            assert_eq!(kind.configuration().api_type, GuiApiType::COCOA);
            assert!(kind.name().contains("Cocoa"));
        }
    }

    #[test]
    fn an_empty_name_is_no_display() {
        let os = |name: &str| Some(OsString::from(name));
        let none = Screens::default();
        assert_eq!(Screens::new(None, None), none);
        assert_eq!(Screens::new(os(""), os("")), none);
        let both = Screens {
            x11: Some(":1".to_owned()),
            wayland: true,
        };
        assert_eq!(Screens::new(os(":1"), os("wayland-0")), both);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bytes = Some(OsString::from_vec(vec![0xff]));
            assert_eq!(Screens::new(bytes, None), none);
        }
        assert!(no_kind().contains(if cfg!(target_os = "linux") {
            "DISPLAY"
        } else {
            "Linux and macOS"
        }));
    }

    #[test]
    fn a_size_is_taken_from_one_to_the_largest_side() {
        assert_eq!(asked(size(1, 1)), Some(size(1, 1)));
        assert_eq!(asked(size(LARGEST, LARGEST)), Some(size(LARGEST, LARGEST)));
        for wrong in [(0, 10), (10, 0), (LARGEST + 1, 10), (10, LARGEST + 1)] {
            assert_eq!(asked(size(wrong.0, wrong.1)), None, "{wrong:?}");
        }
        assert_eq!(asked(size(u32::MAX, u32::MAX)), None);
        assert_eq!(around(size(40, 300)), size(SMALLEST, 300));
        assert_eq!(around(size(300, 99)), size(300, SMALLEST));
        assert_eq!(around(size(100, 100)), size(100, 100));
    }
}
