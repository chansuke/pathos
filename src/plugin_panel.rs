//! The panel for the plugin of a track (ADR 41). Plugin code runs only after
//! a click on its buttons that search, load and freeze, never because it
//! opens.

use std::ops::Range;

use gpui::{
    App, Div, FontWeight, MouseButton, MouseDownEvent, ScrollWheelEvent, SharedString, Stateful,
    div, prelude::*, px, rgb, rgba, uniform_list,
};
use pathos_window::editor::{SLIDER_WIDTH, Slide, slider_fraction};
use pathos_window::layout::Rect;
use pathos_window::view_model::{
    EditableErrorView, LiveStatusView, LiveTrackView, LiveUnkeptView, ParameterView,
    PluginChoiceView, PluginPanel, PluginWindowView,
};
use pathos_window::{WindowAction, WindowState};
use silon_gpui::Dispatcher;
use silon_ui::Theme;

use crate::theme::{ACCENT, CONTROL_BORDER, MUTED, SOFT_TEXT, key_cap};

/// The panel `panel` in `rect`: the plugin of its track, the freeze and the
/// list of instruments, which scrolls with the problems of the search.
pub fn plugin_panel(
    panel: &PluginPanel,
    state: &WindowState,
    rect: Rect,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Div {
    let theme = Theme::of(cx);
    let track = panel.track;
    let project = state.editor.history().present();
    let plugin = project.plugin(track);
    let live_track = state.plugins.live_track.as_ref();
    let title = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(format!("Plugin of Track {}", track + 1)),
        )
        .child(
            button("Close", dispatcher.clone(), WindowAction::ClosePanel, cx)
                .child(key_cap("Esc", cx)),
        );
    let chosen = match plugin {
        None => line("This track plays the built-in instrument.", cx),
        Some(plugin) => {
            let name = format!("{} {}", plugin.format, plugin.identifier);
            let file = live_track.and_then(|it| it.chosen_file.as_ref());
            div()
                .flex()
                .flex_col()
                .flex_none()
                .child(
                    div()
                        .truncate()
                        .font_family(theme.font_mono.clone())
                        .child(name),
                )
                .children(file.map(|file| line(file.display().to_string(), cx)))
        }
    };
    let choices = &state.plugins.choices;
    let nothing = if state.plugins.catalog_searched {
        "No instrument was found with this text."
    } else {
        "Search to list the installed instruments."
    };
    let problems = &state.plugins.scan_problems;
    let list = div()
        .id("plugins")
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .gap_1()
        .p_1()
        .overflow_y_scroll()
        .rounded(theme.radius_sm)
        .bg(theme.colors.background)
        .children(choices.is_empty().then(|| line(nothing, cx)))
        .children(
            choices
                .iter()
                .map(|choice| row(choice, dispatcher.clone(), cx)),
        )
        .children((!problems.is_empty()).then(|| {
            let count = problems.len();
            line(format!("{count} files or folders could not be used:"), cx).text_color(rgb(MUTED))
        }))
        .children(problems.iter().map(|problem| line(problem.clone(), cx)));
    let filter = if panel.filter.is_empty() {
        "Type to filter the list".to_owned()
    } else {
        format!("Filter: {}", panel.filter)
    };
    // A plugin that the user loaded lists its parameters in place of the
    // instruments.
    let loaded = plugin.is_some() && live_track.is_some_and(|it| it.status != LiveStatusView::Off);
    let list = if loaded {
        parameters(
            state,
            live_track,
            !panel.filter.is_empty(),
            dispatcher.clone(),
            cx,
        )
        .into_any_element()
    } else {
        list.into_any_element()
    };
    div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.width))
        .h(px(rect.height))
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.colors.border)
        .bg(theme.colors.surface)
        .shadow_lg()
        .child(title)
        .child(chosen)
        .children(plugin.and_then(|_| {
            live_track.map(|live_track| live(live_track, state, dispatcher.clone(), cx))
        }))
        .child(actions(state, track, live_track, dispatcher, cx))
        .child(line(filter, cx))
        .child(list)
        .children(plugin.map(|_| {
            line(
                "Choosing a plugin, also the same one again, resets its state and parameters.",
                cx,
            )
        }))
        // A click or a turn of the wheel on the panel is not one on what is
        // under it.
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_scroll_wheel(|_: &ScrollWheelEvent, _, cx| {
            cx.stop_propagation();
        })
}

/// Whether the plugin plays live, why it does not, and the buttons that
/// load and unload it. They stay while a search or a freeze runs.
fn live(
    live_track: &LiveTrackView,
    state: &WindowState,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Div {
    let status = live_track.status;
    let queued = live_track.queued;
    let allowed = queued || status != LiveStatusView::Off;
    let all = live_track.load_all_count;
    let load = match status {
        LiveStatusView::Off if !queued => Some("Load"),
        LiveStatusView::Failed => Some("Load again"),
        _ => None,
    };
    let load = load
        .filter(|_| live_track.cannot_load.is_none())
        .map(|label| {
            button(label, dispatcher.clone(), WindowAction::LoadPlugin, cx)
                .bg(rgba(ACCENT << 8 | 0x29))
                .border_color(rgba(ACCENT << 8 | 0xb3))
        });
    let window = (status == LiveStatusView::Live).then_some(&live_track.window);
    let window_button = window.map(|window| match window {
        PluginWindowView::Opening | PluginWindowView::Open => button(
            "Close window",
            dispatcher.clone(),
            WindowAction::ClosePluginWindow,
            cx,
        ),
        PluginWindowView::Closed | PluginWindowView::Failed(_) => button(
            "Open window",
            dispatcher.clone(),
            WindowAction::OpenPluginWindow,
            cx,
        ),
    });
    let window_line = window.and_then(|window| match window {
        PluginWindowView::Opening => Some("Its window opens.".to_owned()),
        PluginWindowView::Failed(reason) => Some(format!(
            "Its window cannot open: {reason}. Its parameters below still work."
        )),
        PluginWindowView::Closed | PluginWindowView::Open => None,
    });
    let buttons = div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_2()
        .children(load)
        .children(
            allowed.then(|| button("Unload", dispatcher.clone(), WindowAction::UnloadPlugin, cx)),
        )
        .children(window_button)
        .children(
            matches!(
                live_track.unkept,
                Some(LiveUnkeptView::Waiting | LiveUnkeptView::Offered)
            )
            .then(|| {
                button(
                    "Keep settings",
                    dispatcher.clone(),
                    WindowAction::KeepSettings,
                    cx,
                )
            }),
        )
        .children(live_track.can_freeze_without_changes.then(|| {
            button(
                "Use project settings",
                dispatcher.clone(),
                WindowAction::UseProjectSettings,
                cx,
            )
        }))
        .children((all > 0 && live_track.has_live_format).then(|| {
            button(
                format!("Load all plugins ({all})"),
                dispatcher,
                WindowAction::LoadAllPlugins,
                cx,
            )
        }))
        .child(line(format!("Live: {}", live_track.said), cx));
    let searched = state.plugins.catalog_searched;
    let notes = [
        Some("Load runs the code of the installed plugin to play this track live."),
        (all > 0).then_some("Load all starts the unfrozen CLAP plugins shown now, one by one."),
        (!searched).then_some("Load searches for plugins first."),
        Some(
            "Changes made inside a loaded plugin are kept in the project once it is quiet, \
             unless that takes away the redo; Keep settings keeps them then.",
        ),
    ];
    div()
        .flex()
        .flex_col()
        .flex_none()
        .gap_1()
        .child(buttons)
        .children(window_line.map(|text| line(text, cx)))
        .children(
            live_track
                .cannot_load
                .as_ref()
                .filter(|_| !allowed)
                .map(|text| line(text.clone(), cx)),
        )
        .children(
            live_track
                .errors
                .iter()
                .map(|error| line(error.clone(), cx).text_color(rgb(MUTED))),
        )
        .children(notes.into_iter().flatten().map(|text| line(text, cx)))
}

/// The height of a row of the list of parameters.
const PARAMETER_ROW: f32 = 22.0;

/// The parameters of the live plugin of the panel's track, which pass the
/// filter if it is `filtered`, with a slider for each that the user can drag.
/// Only the rows that are shown are drawn, since a plugin can have thousands.
fn parameters(
    state: &WindowState,
    live_track: Option<&LiveTrackView>,
    filtered: bool,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Div {
    let theme = Theme::of(cx);
    let column = div().flex_1().min_h(px(0.0)).flex().flex_col().gap_1();
    let fixed = live_track
        .and_then(|it| it.fixed.as_ref())
        .map(|fixed| match fixed {
            EditableErrorView::NotLive => {
                "Its parameters can be changed while it plays.".to_owned()
            }
            EditableErrorView::CannotSave(reason) => format!(
                "This plugin cannot save its settings ({reason}), so its parameters cannot be \
             changed here. Changes in the plugin are lost when it is unloaded."
            ),
        });
    let editable = fixed.is_none();
    let column = column.children(fixed.map(|text| line(text, cx)));
    let listed = match state.parameters() {
        None => return column.child(line("Its parameters are listed once it plays.", cx)),
        Some(Err(reason)) => {
            return column.child(line(
                format!("Its parameters cannot be listed: {reason}"),
                cx,
            ));
        }
        Some(Ok(listed)) => listed,
    };
    if listed.is_empty() {
        let empty = if filtered {
            "No parameter has this text in its name."
        } else {
            "This plugin has no parameters."
        };
        return column.child(line(empty, cx));
    }
    let count = listed.len();
    let rows = uniform_list(
        "parameters",
        count,
        move |range: Range<usize>, _, cx: &mut App| {
            let shown = listed[range].iter();
            shown
                .map(|parameter| parameter_row(parameter, editable, dispatcher.clone(), cx))
                .collect::<Vec<_>>()
        },
    )
    .flex_1()
    .min_h(px(0.0))
    .p_1()
    .rounded(theme.radius_sm)
    .bg(theme.colors.background);
    column
        .child(line(
            "Drag a value to hear it; letting go keeps it as one step of undo, and Esc takes \
             it back.",
            cx,
        ))
        .child(rows)
}

/// A parameter with its name, its value and a slider, which a drag moves if
/// the plugin can be `editable` and lets a host set the parameter.
fn parameter_row(
    parameter: &ParameterView,
    editable: bool,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Div {
    let theme = Theme::of(cx);
    let range = (parameter.min, parameter.max);
    let fraction = slider_fraction(parameter.value, range);
    let slides = editable
        && !parameter.read_only
        && Slide::new(0, parameter.id, 0.0, parameter.value, range).is_some();
    let fill = if slides { ACCENT } else { MUTED };
    let mut slider = div()
        .id(("slider", parameter.id))
        .flex_none()
        .w(px(SLIDER_WIDTH))
        .h(px(10.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(rgb(CONTROL_BORDER))
        .bg(theme.colors.neutral)
        .child(
            div()
                .h_full()
                .w(px(SLIDER_WIDTH * fraction))
                .rounded(px(5.0))
                .bg(rgb(fill)),
        );
    let value = if parameter.read_only {
        format!("{:.3} (read-only)", parameter.value)
    } else {
        format!("{:.3}", parameter.value)
    };
    let name = parameter.name.clone();
    let id = parameter.id;
    if slides {
        slider = slider.on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            let x = f32::from(event.position.x);
            dispatcher.dispatch(WindowAction::BeginSlide { id, x }, cx);
        });
    }
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .h(px(PARAMETER_ROW))
        .px_1()
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_sm()
                .child(name),
        )
        .child(
            div()
                .flex_none()
                .w(px(96.0))
                .truncate()
                .font_family(theme.font_mono.clone())
                .text_size(px(11.0))
                .text_color(theme.colors.text_muted)
                .child(value),
        )
        .child(slider)
}

/// What can be done now, with the reason if the track cannot be frozen.
fn actions(
    state: &WindowState,
    track: u64,
    live_track: Option<&LiveTrackView>,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Div {
    let buttons = div().flex().flex_none().flex_wrap().items_center().gap_2();
    if state.plugins.job_running {
        return buttons
            .child(line(
                state.plugins.job_label.clone().unwrap_or_default(),
                cx,
            ))
            .child(button("Cancel", dispatcher, WindowAction::CancelJob, cx));
    }
    if state.plugins.job_ending {
        return buttons.child(line("The cancelled work still ends.", cx));
    }
    let plugin = state.editor.history().present().plugin(track);
    let cannot_freeze = live_track.and_then(|it| it.cannot_freeze.as_ref());
    let again = plugin.is_some_and(|plugin| plugin.freeze.is_some());
    let freeze = if again { "Freeze again" } else { "Freeze" };
    let search = if state.plugins.catalog_searched {
        "Rescan"
    } else {
        "Search"
    };
    buttons
        .children(cannot_freeze.is_none().then(|| {
            button(freeze, dispatcher.clone(), WindowAction::Freeze, cx)
                .bg(rgba(ACCENT << 8 | 0x29))
                .border_color(rgba(ACCENT << 8 | 0xb3))
        }))
        .child(button(
            search,
            dispatcher.clone(),
            WindowAction::ScanPlugins,
            cx,
        ))
        .children(
            plugin.map(|_| button("Remove plugin", dispatcher, WindowAction::RemovePlugin, cx)),
        )
        // Without a plugin there is nothing to freeze.
        .children(
            cannot_freeze
                .filter(|_| plugin.is_some())
                .map(|text| line(text.clone(), cx)),
        )
}

/// An instrument, which a click sets as the plugin of the track.
fn row(choice: &PluginChoiceView, dispatcher: Dispatcher<WindowAction>, cx: &App) -> Div {
    let theme = Theme::of(cx);
    let copies = (choice.copies > 1)
        .then(|| format!("1 of {} copies: {}", choice.copies, choice.file.display()));
    let format = choice.format.clone();
    let identifier = choice.identifier.clone();
    let neutral = theme.colors.neutral;
    div()
        .flex()
        .flex_col()
        .flex_none()
        .px_2()
        .py_1()
        .rounded(theme.radius_sm)
        .hover(move |row| row.bg(neutral))
        .child(div().truncate().text_sm().child(choice.name.clone()))
        .child(line(choice.identifier.clone(), cx).font_family(theme.font_mono.clone()))
        .children(copies.map(|text| line(text, cx)))
        .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            dispatcher.dispatch(
                WindowAction::ChoosePlugin {
                    format: format.clone(),
                    identifier: identifier.clone(),
                },
                cx,
            );
        })
}

/// A line of less important text, cut off at its end.
fn line(text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = Theme::of(cx);
    div()
        .flex_none()
        .max_w_full()
        .truncate()
        .text_size(px(11.0))
        .text_color(theme.colors.text_muted)
        .child(text.into())
}

fn button(
    label: impl Into<SharedString>,
    dispatcher: Dispatcher<WindowAction>,
    action: WindowAction,
    cx: &App,
) -> Stateful<Div> {
    let theme = Theme::of(cx);
    let label = label.into();
    div()
        .id(label.clone())
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(rgb(CONTROL_BORDER))
        .bg(theme.colors.neutral)
        .text_sm()
        .text_color(rgb(SOFT_TEXT))
        .child(label)
        .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            dispatcher.dispatch(action.clone(), cx);
        })
}
