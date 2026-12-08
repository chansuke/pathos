//! The plugin's own window, opened by the real host with the test plugin
//! (ADR 41). On Linux, each test that needs a display starts a virtual X
//! server of its own, gives its name only to its host, and stops it at its
//! end; no test uses the display of the desktop. The test looks at the
//! windows through a connection of its own, and acts as a user and a window
//! manager would: it asks to close a window, presses Escape, resizes one and
//! clicks in it.
//!
//! On macOS the windows open on the window server of the login session, as
//! CI's runner has one. A test cannot look at another process's windows
//! there, so the test plugin, inside the host, says what it sees of the
//! window that holds its view and acts on it as a user would. A test whose
//! host finds no window server fails in CI, and elsewhere says so and
//! checks nothing more.
//!
//! The tests wait for events up to a deadline, and never for a time.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pathos_plugin_ipc::app::{Host, HostError, HostProgram};
use pathos_plugin_ipc::wait::Deadline;
use pathos_test_plugin::window::{TITLE, WINDOW_NONE};
use pathos_test_plugin::{ID, MISTAKES, WINDOW, WINDOW_API};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod window_server;

/// Long enough for a busy machine. Only a failure waits for all of it.
fn soon() -> Deadline {
    Deadline::after(Duration::from_secs(15))
}

/// A host whose plugin has the window `mode`, and which can open windows on
/// the X11 `display` and on Wayland if they are given. It never gets the
/// test's own environment for them.
fn load(display: Option<&str>, wayland: bool, mode: u32) -> Host {
    let home = home();
    std::fs::create_dir_all(&home).unwrap();
    let program = HostProgram::new(env!("CARGO_BIN_EXE_pathos-plugin-host"))
        .env("HOME", home)
        .env("DISPLAY", display.unwrap_or_default())
        .env("WAYLAND_DISPLAY", if wayland { "wayland-test" } else { "" });
    let mut host = Host::start(program, soon()).unwrap();
    let name = format!("{DLL_PREFIX}pathos_test_plugin{DLL_SUFFIX}");
    let plugin: PathBuf = std::env::current_exe().unwrap().with_file_name(name);
    host.load(&plugin, ID, soon()).unwrap();
    host.set_parameters(&[(WINDOW, f64::from(mode))], soon())
        .unwrap();
    host
}

/// The `HOME` of each host.
fn home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("home")
}

/// A host whose plugin has the window `mode` and has opened it, or `None`
/// if the host finds no window server outside CI, which it says; in CI the
/// test fails then (`window_server::missing`). On Linux it has only
/// Wayland, so the window floats there without a display; on macOS it is
/// the system's.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn opened(mode: u32) -> Option<Host> {
    let mut host = load(None, cfg!(target_os = "linux"), mode);
    match host.open_window(TITLE, soon()) {
        Ok(()) => Some(host),
        Err(HostError::Refused(reason)) if reason.contains("no window server") => {
            host.shut_down(soon());
            window_server::missing(&reason);
            None
        }
        Err(error) => panic!("the window did not open: {error:?}"),
    }
}

/// Makes the plugin act as `WINDOW_ACT` says, and waits until it says that
/// the host has had a round since. Returns the news after the act.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn act(host: &mut Host, act: f64) -> pathos_plugin_ipc::app::News {
    use pathos_plugin_ipc::message::Change;
    use pathos_test_plugin::WINDOW_ACT;

    // What the plugin said before the act is dropped first: news that the
    // act brings may come before `set_parameters` returns.
    let _before = host.take_news();
    host.set_parameters(&[(WINDOW_ACT, act)], soon()).unwrap();
    wait_for(host, |news| news.changes.contains(&Change::Other))
}

fn value(host: &mut Host, id: u32) -> f64 {
    let parameters = host.parameters(soon()).unwrap();
    parameters.iter().find(|p| p.id == id).unwrap().value
}

/// Waits until the news that the host sent since the last call has what
/// `wanted` looks for, and returns all of it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for(
    host: &mut Host,
    wanted: impl Fn(&pathos_plugin_ipc::app::News) -> bool,
) -> pathos_plugin_ipc::app::News {
    use pathos_plugin_ipc::app::{News, Status};

    let (wake, _waker) = pathos_plugin_ipc::wait::pipe().unwrap();
    let deadline = soon();
    let mut news = News::default();
    loop {
        let more = host.take_news();
        news.changes.extend(more.changes);
        news.window_closed |= more.window_closed;
        if wanted(&news) {
            return news;
        }
        assert!(!deadline.has_passed(), "the news did not come: {news:?}");
        let (_, status) = host.wait_and_check(&wake, Duration::from_secs(1)).unwrap();
        assert_eq!(*status, Status::Running);
    }
}

fn refused(result: Result<(), HostError>) -> String {
    match result {
        Err(HostError::Refused(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

/// Without a display on Linux, or with a plugin that has no window for the
/// system, the window is refused with the reason, and the plugin goes on.
#[test]
fn a_window_that_cannot_open_says_why_and_the_plugin_goes_on() {
    if cfg!(target_os = "linux") {
        let mut host = load(None, false, 0);
        let reason = refused(host.open_window(TITLE, soon()));
        assert!(reason.contains("DISPLAY"), "{reason}");
        host.close_window(soon()).unwrap();
    }

    let mut host = load(None, true, WINDOW_NONE);
    let reason = refused(host.open_window(TITLE, soon()));
    if cfg!(target_os = "linux") {
        assert!(reason.contains("floating Wayland"), "{reason}");
    } else if cfg!(target_os = "macos") {
        assert!(reason.contains("embedded Cocoa"), "{reason}");
        assert!(reason.contains("floating Cocoa"), "{reason}");
    } else {
        assert!(reason.contains("Linux and macOS"), "{reason}");
    }
    assert_eq!(value(&mut host, WINDOW_API), 0.0, "none was created");
    assert_eq!(value(&mut host, MISTAKES), 0.0);
    host.close_window(soon()).unwrap();
    host.shut_down(soon());
}

/// With only Wayland, CLAP's API for it can only float, so the plugin gets a
/// floating Wayland window, and no X11 one is tried.
#[cfg(target_os = "linux")]
#[test]
fn wayland_alone_gets_a_floating_window() {
    use pathos_test_plugin::WINDOW_DESTROYS;
    use pathos_test_plugin::window::{API_WAYLAND, WINDOW_FLOATING_ONLY};

    let mut host = load(None, true, 0);
    host.open_window(TITLE, soon()).unwrap();
    assert_eq!(value(&mut host, WINDOW_API), API_WAYLAND);
    host.close_window(soon()).unwrap();
    assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
    let mut host = load(None, true, WINDOW_FLOATING_ONLY);
    host.open_window(TITLE, soon()).unwrap();
    assert_eq!(value(&mut host, WINDOW_API), API_WAYLAND);
    assert_eq!(value(&mut host, MISTAKES), 0.0);
    host.shut_down(soon());
}

/// CLAP requires that the window is destroyed before its plugin, also when
/// the host shuts down with it open; the test plugin otherwise leaves a file
/// and ends the process. This is the window of the system on macOS, and one
/// that floats on Wayland on Linux.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_window_is_destroyed_before_its_plugin() {
    use pathos_test_plugin::window::{WINDOW_FLOATING_ONLY, destroyed_with_window};

    for mode in [0, WINDOW_FLOATING_ONLY] {
        let Some(mut host) = opened(mode) else {
            return;
        };
        let pid = host.process_id().unwrap();
        host.shut_down(soon());
        let file = destroyed_with_window(&home(), pid);
        assert!(!file.exists(), "{mode}: the plugin went first");
    }
}

/// What the plugin says of its window, from another thread, is done after
/// its call: a window that it closed is told once, and one that it destroyed
/// is destroyed once, whatever it said after. A size that is not valid is
/// refused, and nothing asked of an old window is done to a new one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn what_the_plugin_says_of_its_window_is_done_once_after_its_call() {
    use pathos_test_plugin::window::{ACT_ASK, ACT_CLOSED, ACT_DESTROYED, ACT_SYNC};
    use pathos_test_plugin::{WINDOW_DESTROYS, WINDOW_SHOWN};

    let Some(mut host) = opened(0) else {
        return;
    };
    assert!(act(&mut host, ACT_CLOSED).window_closed);
    assert!(!act(&mut host, ACT_SYNC).window_closed, "told once");
    host.open_window(TITLE, soon()).unwrap();
    assert_eq!(value(&mut host, WINDOW_SHOWN), 1.0);

    assert!(act(&mut host, ACT_DESTROYED).window_closed);
    assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
    assert!(!act(&mut host, ACT_DESTROYED).window_closed, "none is left");
    host.close_window(soon()).unwrap();
    assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);

    act(&mut host, ACT_ASK);
    host.open_window(TITLE, soon()).unwrap();
    assert!(!act(&mut host, ACT_SYNC).window_closed);
    assert_eq!(value(&mut host, WINDOW_SHOWN), 1.0, "not hidden");
    assert_eq!(value(&mut host, MISTAKES), 0.0);
    host.shut_down(soon());
}

#[cfg(target_os = "linux")]
mod x11 {
    use std::io::{BufRead, BufReader};
    use std::os::fd::{AsFd, AsRawFd};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;

    use pathos_plugin_ipc::message::Change;
    use pathos_test_plugin::window::{
        API_X11, API_X11_FLOATING, ASKED, START, STEP, WIDEST, WINDOW_ASKS, WINDOW_CLOSES,
        WINDOW_FIXED, WINDOW_FLOATING_ONLY, WINDOW_TELLS, packed,
    };
    use pathos_test_plugin::{GAIN, GESTURE_GAIN, WINDOW_DESTROYS, WINDOW_SHOWN, WINDOW_SIZE};
    use x11rb::connection::Connection;
    use x11rb::properties::WmSizeHints;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, BUTTON_PRESS_EVENT, ButtonPressEvent, ChangeWindowAttributesAux,
        ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, KEY_PRESS_EVENT,
        KeyPressEvent, MapState, Window,
    };
    use x11rb::rust_connection::RustConnection;

    use super::*;

    /// A virtual X server that this test started, on a display that it
    /// chose because no other server had it. Dropping it stops only that
    /// process.
    struct Xvfb {
        process: Child,
        name: String,
    }

    impl Xvfb {
        /// The server, or a failure with what it said.
        fn start() -> Self {
            Self::try_start().unwrap_or_else(|said| panic!("Xvfb did not start: {said}"))
        }

        fn try_start() -> Result<Self, String> {
            // The server writes the number of its display to its standard
            // output once a client can connect.
            let mut process = Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp", "-screen", "0"])
                .arg("1280x1024x24")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("Xvfb is in the dev shell (`nix develop`)");
            let output = process.stdout.take().unwrap();
            let mut errors = process.stderr.take().unwrap();
            let (sends, number) = mpsc::channel();
            std::thread::spawn(move || {
                let mut line = String::new();
                let read = BufReader::new(output).read_line(&mut line);
                let _ = sends.send(read.map(|_| line));
            });
            // Read on, so that the server never waits for its pipe.
            let said = std::thread::spawn(move || {
                let mut said = String::new();
                let _ = std::io::Read::read_to_string(&mut errors, &mut said);
                said
            });
            let mut server = Self {
                process,
                name: String::new(),
            };
            let line = number.recv_timeout(Duration::from_secs(15));
            let number = line.ok().and_then(Result::ok).unwrap_or_default();
            let number = number.trim();
            if number.is_empty() {
                // Dropping it stops the server, and then its error is whole.
                drop(server);
                return Err(said.join().unwrap_or_default());
            }
            server.name = format!(":{number}");
            Ok(server)
        }
    }

    impl Drop for Xvfb {
        fn drop(&mut self) {
            let pid = self.process.id() as libc::pid_t;
            // SAFETY: kill(2) only sends a signal, to the process that this
            // test started and has not reaped yet, so the number is still
            // its own.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            let _ = self.process.wait();
        }
    }

    /// The test's own connection to its server.
    struct Screen {
        connection: RustConnection,
        root: Window,
        // Dropped after the connection.
        server: Xvfb,
    }

    impl Screen {
        fn start() -> Self {
            let server = Xvfb::start();
            let (connection, screen) = x11rb::connect(Some(&server.name)).unwrap();
            let root = connection.setup().roots[screen].root;
            Self {
                connection,
                root,
                server,
            }
        }

        fn host(&self, mode: u32) -> Host {
            load(Some(&self.server.name), false, mode)
        }

        fn atom(&self, name: &str) -> u32 {
            let cookie = self.connection.intern_atom(false, name.as_bytes());
            cookie.unwrap().reply().unwrap().atom
        }

        fn name(&self, window: Window) -> String {
            let property = self.connection.get_property(
                false,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                0,
                1024,
            );
            String::from_utf8(property.unwrap().reply().unwrap().value).unwrap()
        }

        fn children(&self, window: Window) -> Vec<Window> {
            let tree = self.connection.query_tree(window).unwrap();
            tree.reply().unwrap().children
        }

        /// The top-level windows with the title.
        fn titled(&self, title: &str) -> Vec<Window> {
            let children = self.children(self.root).into_iter();
            children.filter(|w| self.name(*w) == title).collect()
        }

        /// The only top-level window with the title.
        fn window(&self, title: &str) -> Window {
            let titled = self.titled(title);
            assert_eq!(titled.len(), 1, "{titled:?}");
            titled[0]
        }

        fn size(&self, window: Window) -> (u32, u32) {
            let geometry = self.connection.get_geometry(window).unwrap();
            let geometry = geometry.reply().unwrap();
            (geometry.width.into(), geometry.height.into())
        }

        fn is_shown(&self, window: Window) -> bool {
            let attributes = self.connection.get_window_attributes(window).unwrap();
            attributes.reply().unwrap().map_state == MapState::VIEWABLE
        }

        /// Hears from now on when the window changes its size.
        fn watch(&self, window: Window) {
            let events = EventMask::STRUCTURE_NOTIFY;
            let aux = ChangeWindowAttributesAux::new().event_mask(events);
            self.connection
                .change_window_attributes(window, &aux)
                .unwrap();
            self.connection.flush().unwrap();
        }

        /// Waits until the window has the size.
        fn wait_for_size(&self, window: Window, size: (u32, u32)) {
            self.watch(window);
            while self.size(window) != size {
                let _ = self.next_event();
            }
        }

        /// Resizes the window as a user would, and waits until the host has
        /// made it `then`.
        fn resize(&self, window: Window, to: (u32, u32), then: (u32, u32)) {
            self.watch(window);
            let aux = ConfigureWindowAux::new().width(to.0).height(to.1);
            self.connection.configure_window(window, &aux).unwrap();
            self.connection.flush().unwrap();
            let mut sizes = Vec::new();
            while sizes.last() != Some(&then) {
                if let Event::ConfigureNotify(event) = self.next_event() {
                    sizes.push((u32::from(event.width), u32::from(event.height)));
                }
            }
            assert_eq!(sizes.first(), Some(&to), "{sizes:?}");
        }

        fn next_event(&self) -> Event {
            let deadline = soon();
            loop {
                if let Some(event) = self.connection.poll_for_event().unwrap() {
                    return event;
                }
                assert!(!deadline.has_passed(), "no event came");
                let mut fd = libc::pollfd {
                    fd: self.connection.stream().as_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid entry, which poll(2) only writes the
                // found events into.
                unsafe { libc::poll(&mut fd, 1, 1000) };
            }
        }

        /// Asks the window to close, as a window manager does for its close
        /// button.
        fn close(&self, window: Window) {
            let protocols = self.atom("WM_PROTOCOLS");
            let delete = self.atom("WM_DELETE_WINDOW");
            let event = ClientMessageEvent::new(32, window, protocols, [delete, 0, 0, 0, 0]);
            self.connection
                .send_event(false, window, EventMask::NO_EVENT, event)
                .unwrap();
            self.connection.flush().unwrap();
        }

        fn escape(&self) -> u8 {
            let setup = self.connection.setup();
            let (first, last) = (setup.min_keycode, setup.max_keycode);
            let mapping = self
                .connection
                .get_keyboard_mapping(first, last - first + 1);
            let mapping = mapping.unwrap().reply().unwrap();
            let per = usize::from(mapping.keysyms_per_keycode);
            let index = mapping.keysyms.iter().position(|k| *k == 0xff1b).unwrap();
            first + (index / per) as u8
        }

        /// Presses Escape in the window.
        fn press_escape(&self, window: Window) {
            let event = KeyPressEvent {
                response_type: KEY_PRESS_EVENT,
                detail: self.escape(),
                event: window,
                root: self.root,
                same_screen: true,
                ..KeyPressEvent::default()
            };
            self.connection
                .send_event(false, window, EventMask::KEY_PRESS, event)
                .unwrap();
            self.connection.flush().unwrap();
        }

        /// Clicks with `button` in the window.
        fn click(&self, window: Window, button: u8) {
            let event = ButtonPressEvent {
                response_type: BUTTON_PRESS_EVENT,
                detail: button,
                event: window,
                root: self.root,
                event_x: 10,
                event_y: 10,
                same_screen: true,
                ..ButtonPressEvent::default()
            };
            self.connection
                .send_event(false, window, EventMask::BUTTON_PRESS, event)
                .unwrap();
            self.connection.flush().unwrap();
        }

        fn hints(&self, window: Window) -> WmSizeHints {
            let hints = WmSizeHints::get_normal_hints(&self.connection, window).unwrap();
            hints.reply().unwrap().unwrap()
        }
    }

    fn start() -> (u32, u32) {
        (START.width, START.height)
    }

    /// The plugin embeds its window in one of the host's, with the title,
    /// the plugin's size and a close button. Closing it destroys both, once,
    /// and a window opens again after that.
    #[test]
    fn an_embedded_window_opens_in_a_window_of_the_host() {
        let screen = Screen::start();
        let mut host = screen.host(0);
        host.open_window(TITLE, soon()).unwrap();
        let window = screen.window(TITLE);
        assert!(screen.is_shown(window));
        assert_eq!(screen.size(window), start());
        let embedded = screen.children(window);
        assert_eq!(embedded.len(), 1, "the plugin's window is in it");
        assert!(screen.is_shown(embedded[0]));
        assert_eq!(screen.size(embedded[0]), start());
        let protocols = screen.connection.get_property(
            false,
            window,
            screen.atom("WM_PROTOCOLS"),
            AtomEnum::ATOM,
            0,
            8,
        );
        let protocols = protocols.unwrap().reply().unwrap();
        let delete = screen.atom("WM_DELETE_WINDOW");
        assert!(protocols.value32().unwrap().any(|atom| atom == delete));
        assert_eq!(value(&mut host, WINDOW_API), API_X11);
        assert_eq!(value(&mut host, WINDOW_SHOWN), 1.0);
        // A second request shows the same window.
        host.open_window(TITLE, soon()).unwrap();
        assert_eq!(screen.window(TITLE), window);

        host.close_window(soon()).unwrap();
        assert!(screen.titled(TITLE).is_empty(), "the host's window is gone");
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
        host.close_window(soon()).unwrap();
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0, "once");
        host.open_window(TITLE, soon()).unwrap();
        assert!(screen.is_shown(screen.window(TITLE)));
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// The close button and Escape close only the window: the host and its
    /// plugin go on, and the app hears of it.
    #[test]
    fn the_close_button_and_escape_close_only_the_window() {
        let screen = Screen::start();
        let mut host = screen.host(0);
        host.open_window(TITLE, soon()).unwrap();
        screen.close(screen.window(TITLE));
        wait_for(&mut host, |news| news.window_closed);
        assert!(screen.titled(TITLE).is_empty());
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);

        host.open_window(TITLE, soon()).unwrap();
        screen.press_escape(screen.window(TITLE));
        wait_for(&mut host, |news| news.window_closed);
        assert!(screen.titled(TITLE).is_empty());
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 2.0);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// A size that the user gives is adjusted by the plugin, and one that it
    /// refuses gives back the last one. A plugin that cannot resize keeps
    /// its size.
    #[test]
    fn a_size_that_the_user_gives_is_the_plugins_to_take() {
        let screen = Screen::start();
        let mut host = screen.host(WINDOW_TELLS);
        host.open_window(TITLE, soon()).unwrap();
        let window = screen.window(TITLE);
        let adjusted = (450 / STEP * STEP, 333 / STEP * STEP);
        screen.resize(window, (455, 333), adjusted);
        let size = |(width, height)| packed(clack_size(width, height));
        assert_eq!(value(&mut host, WINDOW_SIZE), size(adjusted));
        let embedded = screen.children(window)[0];
        assert_eq!(screen.size(embedded), adjusted);
        screen.resize(window, (WIDEST + 100, 300), adjusted);
        assert_eq!(value(&mut host, WINDOW_SIZE), size(adjusted), "refused");
        // Below the smallest window of the host, the plugin's is smaller.
        screen.resize(window, (40, 40), (100, 100));
        assert_eq!(value(&mut host, WINDOW_SIZE), size((40, 40)));
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());

        let mut host = screen.host(WINDOW_FIXED);
        host.open_window(TITLE, soon()).unwrap();
        let window = screen.window(TITLE);
        let hints = screen.hints(window);
        let fixed = (START.width as i32, START.height as i32);
        assert_eq!((hints.min_size, hints.max_size), (Some(fixed), Some(fixed)));
        screen.resize(window, (500, 500), start());
        assert_eq!(value(&mut host, WINDOW_SIZE), size(start()));
        assert_eq!(value(&mut host, MISTAKES), 0.0, "no size was set");
        host.shut_down(soon());
    }

    fn clack_size(width: u32, height: u32) -> clack_extensions::gui::GuiSize {
        clack_extensions::gui::GuiSize { width, height }
    }

    /// A plugin that asks for another size while it is shown, and to be
    /// hidden and shown from another thread, is answered after its call.
    #[test]
    fn what_a_plugin_asks_during_a_call_is_done_after_it() {
        let screen = Screen::start();
        let mut host = screen.host(WINDOW_ASKS);
        host.open_window(TITLE, soon()).unwrap();
        let window = screen.window(TITLE);
        screen.wait_for_size(window, (ASKED.width, ASKED.height));
        assert!(screen.is_shown(window), "shown after it was hidden");
        assert_eq!(value(&mut host, WINDOW_SHOWN), 1.0);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// A plugin that cannot be embedded gets a floating window of its own,
    /// with the title; the host opens none. One that the plugin closes and
    /// destroys from another thread is destroyed once.
    #[test]
    fn a_plugin_that_cannot_be_embedded_floats() {
        let screen = Screen::start();
        let mut host = screen.host(WINDOW_FLOATING_ONLY);
        host.open_window(TITLE, soon()).unwrap();
        let window = screen.window(TITLE);
        assert!(screen.children(window).is_empty(), "nothing is embedded");
        assert_eq!(value(&mut host, WINDOW_API), API_X11_FLOATING);
        host.close_window(soon()).unwrap();
        assert!(screen.titled(TITLE).is_empty());
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
        host.shut_down(soon());

        let mut host = screen.host(WINDOW_FLOATING_ONLY | WINDOW_CLOSES);
        host.open_window(TITLE, soon()).unwrap();
        wait_for(&mut host, |news| news.window_closed);
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
        host.close_window(soon()).unwrap();
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0, "once");
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// What the user does in the plugin's window reaches the app as any
    /// other change of the plugin: a click makes a gesture, and another a
    /// change that is no value.
    #[test]
    fn a_change_in_the_window_is_told_as_any_change_of_the_plugin() {
        let screen = Screen::start();
        let mut host = screen.host(0);
        let (_playback, _) = host.playback(48_000, 128, soon()).unwrap();
        host.open_window(TITLE, soon()).unwrap();
        let embedded = screen.children(screen.window(TITLE))[0];
        screen.click(embedded, 1);
        let gesture = [
            Change::Begin(GAIN),
            Change::Value {
                id: GAIN,
                value: GESTURE_GAIN,
            },
            Change::End {
                id: GAIN,
                value: GESTURE_GAIN,
            },
        ];
        let news = wait_for(&mut host, |news| news.changes.len() >= 3);
        assert_eq!(news.changes, gesture);
        screen.click(embedded, 3);
        let news = wait_for(&mut host, |news| !news.changes.is_empty());
        assert_eq!(news.changes, [Change::Other]);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }
}

#[cfg(target_os = "macos")]
mod cocoa {
    use clack_extensions::gui::GuiSize;
    use pathos_plugin_ipc::app::News;
    use pathos_plugin_ipc::message::Change;
    use pathos_test_plugin::window::{
        ACT_CLICK, ACT_CLOSE, ACT_ESCAPE, ACT_SYNC, API_COCOA, API_COCOA_FLOATING, AROUND_CLOSABLE,
        AROUND_HOLDS, AROUND_RESIZABLE, AROUND_SHOWN, AROUND_TITLED, ASKED, START, STEP, WIDEST,
        WINDOW_ASKS, WINDOW_CLOSES, WINDOW_FIXED, WINDOW_FLOATING_ONLY, WINDOW_TELLS, packed,
    };
    use pathos_test_plugin::{
        GAIN, GESTURE_GAIN, WINDOW_ACT, WINDOW_AROUND, WINDOW_AROUND_SIZE, WINDOW_DESTROYS,
        WINDOW_SHOWN, WINDOW_SIZE,
    };

    use super::*;

    /// What the plugin sees of the host's window while it is shown.
    const SHOWN: u32 =
        AROUND_SHOWN | AROUND_TITLED | AROUND_CLOSABLE | AROUND_RESIZABLE | AROUND_HOLDS;

    fn size(width: u32, height: u32) -> f64 {
        packed(GuiSize { width, height })
    }

    fn around(host: &mut Host) -> u32 {
        value(host, WINDOW_AROUND) as u32
    }

    /// The plugin's view is in a window of the host, with the title, the
    /// plugin's size, a close button and a border to resize it. Closing it
    /// destroys the plugin's window once and closes the host's, and a
    /// window opens again after that.
    #[test]
    fn an_embedded_window_opens_in_a_window_of_the_host() {
        let Some(mut host) = opened(0) else {
            return;
        };
        assert_eq!(value(&mut host, WINDOW_API), API_COCOA);
        assert_eq!(around(&mut host), SHOWN);
        let start = packed(START);
        assert_eq!(value(&mut host, WINDOW_AROUND_SIZE), start);
        assert_eq!(value(&mut host, WINDOW_SHOWN), 1.0);
        // A second request shows the same window.
        host.open_window(TITLE, soon()).unwrap();
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 0.0);
        assert_eq!(around(&mut host), SHOWN);

        host.close_window(soon()).unwrap();
        let closed = SHOWN & !(AROUND_SHOWN | AROUND_HOLDS);
        assert_eq!(around(&mut host), closed, "the host's window is closed");
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
        host.close_window(soon()).unwrap();
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0, "once");
        host.open_window(TITLE, soon()).unwrap();
        assert_eq!(around(&mut host), SHOWN);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// The close button and Escape close only the window: the host and its
    /// plugin go on, and the app hears of it.
    #[test]
    fn the_close_button_and_escape_close_only_the_window() {
        let Some(mut host) = opened(0) else {
            return;
        };
        let news = act(&mut host, ACT_CLOSE);
        assert!(news.window_closed, "{news:?}");
        assert_eq!(around(&mut host) & AROUND_SHOWN, 0);
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);

        host.open_window(TITLE, soon()).unwrap();
        assert_eq!(around(&mut host), SHOWN);
        let news = act(&mut host, ACT_ESCAPE);
        assert!(news.window_closed, "{news:?}");
        assert_eq!(around(&mut host) & AROUND_SHOWN, 0);
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 2.0);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// A size that the user gives is adjusted by the plugin, and one that it
    /// refuses gives back the last one. A plugin that cannot resize keeps
    /// its size, and the user cannot resize its window.
    #[test]
    fn a_size_that_the_user_gives_is_the_plugins_to_take() {
        let Some(mut host) = opened(WINDOW_TELLS) else {
            return;
        };
        let adjusted = size(450 / STEP * STEP, 333 / STEP * STEP);
        act(&mut host, size(455, 333));
        assert_eq!(value(&mut host, WINDOW_SIZE), adjusted);
        assert_eq!(value(&mut host, WINDOW_AROUND_SIZE), adjusted);
        act(&mut host, size(WIDEST + 100, 300));
        assert_eq!(value(&mut host, WINDOW_SIZE), adjusted, "refused");
        assert_eq!(value(&mut host, WINDOW_AROUND_SIZE), adjusted);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());

        let Some(mut host) = opened(WINDOW_FIXED) else {
            return;
        };
        assert_eq!(around(&mut host), SHOWN & !AROUND_RESIZABLE);
        act(&mut host, size(500, 500));
        assert_eq!(value(&mut host, WINDOW_AROUND_SIZE), packed(START));
        assert_eq!(value(&mut host, WINDOW_SIZE), packed(START));
        assert_eq!(value(&mut host, MISTAKES), 0.0, "no size was set");
        host.shut_down(soon());
    }

    /// A plugin that asks for another size while it is shown, and to be
    /// hidden and shown from another thread, is answered after its call.
    #[test]
    fn what_a_plugin_asks_during_a_call_is_done_after_it() {
        let Some(mut host) = opened(WINDOW_ASKS) else {
            return;
        };
        act(&mut host, ACT_SYNC);
        assert_eq!(value(&mut host, WINDOW_AROUND_SIZE), packed(ASKED));
        assert_eq!(around(&mut host), SHOWN, "shown after it was hidden");
        assert_eq!(value(&mut host, WINDOW_SHOWN), 1.0);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// A plugin that cannot be embedded gets a window of its own that
    /// floats, with the title; the host opens none. One that the plugin
    /// closes and destroys from another thread is destroyed once.
    #[test]
    fn a_plugin_that_cannot_be_embedded_floats() {
        let Some(mut host) = opened(WINDOW_FLOATING_ONLY) else {
            return;
        };
        assert_eq!(value(&mut host, WINDOW_API), API_COCOA_FLOATING);
        let own = AROUND_SHOWN | AROUND_TITLED | AROUND_HOLDS;
        assert_eq!(around(&mut host), own, "the plugin's own window");
        host.close_window(soon()).unwrap();
        assert_eq!(around(&mut host) & AROUND_SHOWN, 0);
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
        host.shut_down(soon());

        let Some(mut host) = opened(WINDOW_FLOATING_ONLY | WINDOW_CLOSES) else {
            return;
        };
        wait_for(&mut host, |news| news.window_closed);
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0);
        host.close_window(soon()).unwrap();
        assert_eq!(value(&mut host, WINDOW_DESTROYS), 1.0, "once");
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }

    /// A click in the plugin's view reaches it through the host's events,
    /// and its gesture reaches the app as any other change of the plugin.
    #[test]
    fn a_click_in_the_window_is_told_as_any_change_of_the_plugin() {
        let Some(mut host) = opened(0) else {
            return;
        };
        let (_playback, _) = host.playback(48_000, 128, soon()).unwrap();
        let _before = host.take_news();
        host.set_parameters(&[(WINDOW_ACT, ACT_CLICK)], soon())
            .unwrap();
        let values = |news: &News| -> Vec<Change> {
            let changes = news.changes.iter().copied();
            changes.filter(|it| *it != Change::Other).collect()
        };
        let news = wait_for(&mut host, |news| values(news).len() >= 3);
        let gesture = [
            Change::Begin(GAIN),
            Change::Value {
                id: GAIN,
                value: GESTURE_GAIN,
            },
            Change::End {
                id: GAIN,
                value: GESTURE_GAIN,
            },
        ];
        assert_eq!(values(&news), gesture);
        assert_eq!(value(&mut host, MISTAKES), 0.0);
        host.shut_down(soon());
    }
}
