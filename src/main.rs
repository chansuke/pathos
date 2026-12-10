mod agent;
mod controller;
mod file;
mod live;
mod plugin_panel;
mod runner;
mod theme;
mod view;

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    AnyWindowHandle, App, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions,
    prelude::*, px, size,
};
use pathos_playback::output::Output;
use pathos_plugins::HostProgram;
use pathos_plugins::find::{PluginSearch, System, clap_folders};
use pathos_window::layout::{self, WINDOW_HEIGHT, WINDOW_WIDTH};
use pathos_window::{PathosWindow, WindowAction, WindowState};
use silon_gpui::{FeatureRoot, Store};

use runner::PathosRunner;
use view::PathosView;

type PathosStore = Store<PathosWindow, PathosRunner>;

/// Where the window answers agents. Only `main.rs` reads the environment
/// (clippy.toml).
#[expect(
    clippy::disallowed_methods,
    reason = "the window reads the environment and passes it in"
)]
fn socket_path() -> PathBuf {
    pathos_agent::socket_path(|name| std::env::var_os(name))
}

/// Where the window looks for plugins once the user asks for it, and the
/// program beside this one that loads them (ADR 41).
#[expect(
    clippy::disallowed_methods,
    reason = "the window reads the environment and passes it in"
)]
fn plugin_search() -> Result<PluginSearch, String> {
    let program = std::env::current_exe().and_then(|app| HostProgram::beside(&app));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let clap_path = std::env::var_os("CLAP_PATH");
    let system = System::CURRENT;
    Ok(PluginSearch {
        program: program
            .map_err(|error| format!("cannot find the program that loads plugins: {error}"))?,
        system,
        folders: clap_folders(system, home.as_deref(), clap_path.as_deref()),
    })
}

#[cfg(feature = "introspect")]
fn start_introspection(store: &gpui::Entity<PathosStore>, cx: &mut App) {
    let registry = silon_introspect::IntrospectionRegistry::default();
    registry.register(store.update(cx, |store, cx| store.attach_introspection("pathos", cx)));
    silon_introspect::serve(registry);
}

fn main() {
    let cli_path = std::env::args_os().nth(1).map(PathBuf::from);
    let socket = socket_path();
    let search = plugin_search();

    Application::new().run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf")),
                Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf")),
            ])
            .expect("gpui rejected the bundled JetBrains Mono");
        silon_ui::init(cx);
        cx.set_global(theme::pathos_theme());

        let output = Output::open().map_err(|error| error.to_string());
        if let Err(error) = &output {
            eprintln!("no audio output: {error}");
        }
        let initial_state = WindowState::with_audio(
            output.as_ref().err().cloned(),
            output.as_ref().ok().map(|out| out.sample_rate().get()),
        );
        let window_slot: Rc<RefCell<Option<AnyWindowHandle>>> = Rc::new(RefCell::new(None));
        let runner = PathosRunner::new(output, search, socket, Rc::clone(&window_slot));
        let store = cx.new(|cx| PathosStore::new(initial_state, runner, cx));

        #[cfg(feature = "introspect")]
        start_introspection(&store, cx);

        if let Some(path) = cli_path {
            store.update(cx, |store, cx| {
                store.dispatch(WindowAction::OpenCliPath(path), cx);
            });
        }

        let bounds = Bounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx);
        let (min_width, min_height) = layout::min_window_size();
        let store_for_window = store.clone();
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(min_width), px(min_height))),
                titlebar: Some(TitlebarOptions {
                    title: Some("pathos".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let store_for_close = store_for_window.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    let Some(store) = store_for_close.upgrade() else {
                        return true;
                    };
                    if !store.read(cx).state().needs_close_confirmation() {
                        return true;
                    }
                    store.update(cx, |store, cx| {
                        store.dispatch(WindowAction::CloseRequested, cx);
                    });
                    false
                });
                cx.new(|cx| FeatureRoot::<_, _, PathosView>::new(store_for_window, cx))
            },
        );
        match opened {
            Ok(handle) => {
                *window_slot.borrow_mut() = Some(handle.into());
            }
            Err(error) => {
                eprintln!("pathos cannot open its window: {error}");
                cx.quit();
                return;
            }
        }

        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
