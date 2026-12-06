//! The panel for the plugin of a track (ADR 41). Plugin code runs only after
//! a click on its buttons that search, load and freeze, never because it
//! opens.

use std::ops::Range;

use gpui::{
    Context, Div, FontWeight, MouseButton, MouseDownEvent, ScrollWheelEvent, SharedString,
    Stateful, div, prelude::*, px, rgb, rgba, uniform_list,
};
use pathos_live::session::{Fixed, Status, Unkept};
use pathos_playback::live::Format;
use pathos_plugins::live::Parameter;

use crate::Pathos;
use crate::controller::{Choice, Controller, PluginPanel};
use crate::editor::{SLIDER_WIDTH, Slide, slider_fraction};
use crate::layout::Rect;
use crate::live::Window;
use crate::theme::{
    ACCENT, BACKGROUND, CONTROL, CONTROL_BORDER, GRID, MONO, MUTED, PANEL, SOFT_TEXT, SUBTLE_TEXT,
    key_cap,
};

/// The panel `panel` in `rect`: the plugin of its track, the freeze and the
/// list of instruments, which scrolls with the problems of the search.
pub fn plugin_panel(
    panel: &PluginPanel,
    controller: &Controller,
    format: &Result<Format, String>,
    rect: Rect,
    cx: &mut Context<Pathos>,
) -> Div {
    let track = panel.track;
    let project = controller.editor.history().present();
    let plugin = project.plugin(track);
    let catalog = controller.jobs().catalog();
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
            button("Close", cx, |this, cx| {
                this.controller.close_panel();
                cx.notify();
            })
            .child(key_cap("Esc")),
        );
    let chosen = match plugin {
        None => line("This track plays the built-in instrument."),
        Some(plugin) => {
            let found = catalog.and_then(|it| it.find(plugin.format, &plugin.identifier));
            let name = format!("{} {}", plugin.format, plugin.identifier);
            div()
                .flex()
                .flex_col()
                .flex_none()
                .child(div().truncate().font_family(MONO).child(name))
                .children(found.map(|found| line(found.file.display().to_string())))
        }
    };
    let choices = controller.choices();
    let nothing = catalog.map(|_| "No instrument was found with this text.");
    let nothing = nothing.unwrap_or("Search to list the installed instruments.");
    let problems = catalog.map_or(&[][..], |catalog| &catalog.problems);
    let list = div()
        .id("plugins")
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .gap_1()
        .p_1()
        .overflow_y_scroll()
        .rounded(px(4.0))
        .bg(rgb(BACKGROUND))
        .children(choices.is_empty().then(|| line(nothing)))
        .children(choices.into_iter().map(|choice| row(choice, cx)))
        .children((!problems.is_empty()).then(|| {
            let count = problems.len();
            line(format!("{count} files or folders could not be used:")).text_color(rgb(MUTED))
        }))
        .children(problems.iter().map(|problem| line(problem.to_string())));
    let filter = if panel.filter.is_empty() {
        "Type to filter the list".to_owned()
    } else {
        format!("Filter: {}", panel.filter)
    };
    // A plugin that the user loaded lists its parameters in place of the
    // instruments.
    let loaded = plugin.is_some() && controller.live_status(track).0 != Status::Off;
    let list = if loaded {
        parameters(controller, track, !panel.filter.is_empty(), cx).into_any_element()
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
        .border_color(rgb(GRID))
        .bg(rgb(PANEL))
        .shadow_lg()
        .child(title)
        .child(chosen)
        .children(plugin.map(|_| live(controller, track, format, cx)))
        .child(actions(controller, track, cx))
        .child(line(filter))
        .child(list)
        .children(plugin.map(|_| {
            line("Choosing a plugin, also the same one again, resets its state and parameters.")
        }))
        // A click or a turn of the wheel on the panel is not one on what is
        // under it.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
        )
        .on_scroll_wheel(cx.listener(|_, _: &ScrollWheelEvent, _, cx| cx.stop_propagation()))
}

/// Whether the plugin plays live, why it does not, and the buttons that
/// load and unload it. They stay while a search or a freeze runs.
fn live(
    controller: &Controller,
    track: u64,
    format: &Result<Format, String>,
    cx: &mut Context<Pathos>,
) -> Div {
    let (status, queued) = controller.live_status(track);
    let (said, errors) = controller.describe_live(track);
    let cannot = controller.cannot_load(track, format);
    let allowed = queued || status != Status::Off;
    // The other tracks too, which the panel does not show.
    let all = controller.load_all_count();
    let load = match status {
        Status::Off if !queued => Some("Load"),
        Status::Failed => Some("Load again"),
        _ => None,
    };
    let load = load.filter(|_| cannot.is_none()).map(|label| {
        button(label, cx, Pathos::load_plugin)
            .bg(rgba(ACCENT << 8 | 0x29))
            .border_color(rgba(ACCENT << 8 | 0xb3))
    });
    // The plugin's own window, which its host process opens.
    let window = (status == Status::Live).then(|| controller.plugin_window(track));
    let window_button = window.as_ref().map(|window| match window {
        Window::Opening | Window::Open => button("Close window", cx, Pathos::close_plugin_window),
        Window::Closed | Window::Failed(_) => button("Open window", cx, Pathos::open_plugin_window),
    });
    let window_line = window.and_then(|window| match window {
        Window::Opening => Some("Its window opens.".to_owned()),
        Window::Failed(reason) => Some(format!(
            "Its window cannot open: {reason}. Its parameters below still work."
        )),
        Window::Closed | Window::Open => None,
    });
    let buttons = div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_2()
        .children(load)
        .children(allowed.then(|| button("Unload", cx, Pathos::unload_plugin)))
        .children(window_button)
        .children(
            matches!(
                controller.live_unkept(track),
                Some(Unkept::Waiting | Unkept::Offered(_))
            )
            .then(|| button("Keep settings", cx, Pathos::keep_settings)),
        )
        .children(
            controller
                .can_freeze_without_changes(track)
                .then(|| button("Use project settings", cx, Pathos::use_project_settings)),
        )
        .children(
            (all > 0 && format.is_ok())
                .then(|| button(format!("Load all plugins ({all})"), cx, Pathos::load_all)),
        )
        .child(line(format!("Live: {said}")));
    let searched = controller.jobs().catalog().is_some();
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
        .children(window_line.map(line))
        .children(cannot.filter(|_| !allowed).map(line))
        .children(
            errors
                .into_iter()
                .map(|error| line(error).text_color(rgb(MUTED))),
        )
        .children(notes.into_iter().flatten().map(line))
}

/// The height of a row of the list of parameters.
const PARAMETER_ROW: f32 = 22.0;

/// The parameters of the live plugin of `track`, which pass the filter if
/// it is `filtered`, with a slider for each that the user can drag. Only the
/// rows that are shown are drawn, since a plugin can have thousands.
fn parameters(
    controller: &Controller,
    track: u64,
    filtered: bool,
    cx: &mut Context<Pathos>,
) -> Div {
    let column = div().flex_1().min_h(px(0.0)).flex().flex_col().gap_1();
    let fixed = match controller.editable(track) {
        Ok(()) => None,
        Err(Fixed::NotLive) => Some("Its parameters can be changed while it plays.".to_owned()),
        Err(Fixed::CannotSave(reason)) => Some(format!(
            "This plugin cannot save its settings ({reason}), so its parameters cannot be \
             changed here. Changes in the plugin are lost when it is unloaded."
        )),
    };
    let column = column.children(fixed.map(line));
    let listed = match controller.parameters() {
        None => return column.child(line("Its parameters are listed once it plays.")),
        Some(Err(reason)) => {
            return column.child(line(format!("Its parameters cannot be listed: {reason}")));
        }
        Some(Ok(listed)) => listed,
    };
    if listed.is_empty() {
        let empty = if filtered {
            "No parameter has this text in its name."
        } else {
            "This plugin has no parameters."
        };
        return column.child(line(empty));
    }
    let rows = uniform_list(
        "parameters",
        listed.len(),
        cx.processor(|this: &mut Pathos, range: Range<usize>, _, cx| {
            let track = this.controller.panel().map_or(0, |panel| panel.track);
            let editable = this.controller.editable(track).is_ok();
            let listed = this.controller.parameters().and_then(Result::ok);
            let shown = listed.unwrap_or_default().into_iter().skip(range.start);
            let shown = shown.take(range.len());
            shown
                .map(|parameter| parameter_row(parameter, editable, cx))
                .collect::<Vec<_>>()
        }),
    )
    .flex_1()
    .min_h(px(0.0))
    .p_1()
    .rounded(px(4.0))
    .bg(rgb(BACKGROUND));
    column
        .child(line(
            "Drag a value to hear it; letting go keeps it as one step of undo, and Esc takes \
             it back.",
        ))
        .child(rows)
}

/// A parameter with its name, its value and a slider, which a drag moves if
/// the plugin can be `editable` and lets a host set the parameter.
fn parameter_row(parameter: Parameter, editable: bool, cx: &mut Context<Pathos>) -> Div {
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
        .bg(rgb(CONTROL))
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
    if slides {
        slider = slider.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let x = f32::from(event.position.x);
                if this.controller.begin_slide(&parameter, x) {
                    cx.notify();
                }
            }),
        );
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
                .font_family(MONO)
                .text_size(px(11.0))
                .text_color(rgb(SUBTLE_TEXT))
                .child(value),
        )
        .child(slider)
}

/// What can be done now, with the reason if the track cannot be frozen.
fn actions(controller: &Controller, track: u64, cx: &mut Context<Pathos>) -> Div {
    let buttons = div().flex().flex_none().flex_wrap().items_center().gap_2();
    if controller.jobs().running().is_some() {
        let cancel = |this: &mut Pathos, cx: &mut Context<Pathos>| {
            this.controller.cancel_job();
            cx.notify();
        };
        return buttons
            .child(line(controller.job_label().unwrap_or_default()))
            .child(button("Cancel", cx, cancel));
    }
    if controller.jobs().is_ending() {
        return buttons.child(line("The cancelled work still ends."));
    }
    let plugin = controller.editor.history().present().plugin(track);
    let cannot_freeze = controller.cannot_freeze(track);
    let again = plugin.is_some_and(|plugin| plugin.freeze.is_some());
    let freeze = if again { "Freeze again" } else { "Freeze" };
    let searched = controller.jobs().catalog().is_some();
    let search = if searched { "Rescan" } else { "Search" };
    buttons
        .children(cannot_freeze.is_none().then(|| {
            button(freeze, cx, Pathos::freeze)
                .bg(rgba(ACCENT << 8 | 0x29))
                .border_color(rgba(ACCENT << 8 | 0xb3))
        }))
        .child(button(search, cx, Pathos::scan_plugins))
        .children(plugin.map(|_| {
            button("Remove plugin", cx, |this, cx| {
                let changed = this.controller.remove_plugin();
                this.changed(changed, cx);
            })
        }))
        // Without a plugin there is nothing to freeze.
        .children(cannot_freeze.filter(|_| plugin.is_some()).map(line))
}

/// An instrument, which a click sets as the plugin of the track.
fn row(choice: Choice, cx: &mut Context<Pathos>) -> Div {
    let Choice { plugin, copies } = choice;
    let copies = (copies > 1).then(|| format!("1 of {copies} copies: {}", plugin.file.display()));
    div()
        .flex()
        .flex_col()
        .flex_none()
        .px_2()
        .py_1()
        .rounded(px(4.0))
        .hover(|row| row.bg(rgb(CONTROL)))
        .child(div().truncate().text_sm().child(plugin.name.clone()))
        .child(line(plugin.identifier.to_string()).font_family(MONO))
        .children(copies.map(line))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let changed = this.controller.choose(&plugin);
                this.changed(changed, cx);
            }),
        )
}

/// A line of less important text, cut off at its end.
fn line(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .flex_none()
        .max_w_full()
        .truncate()
        .text_size(px(11.0))
        .text_color(rgb(SUBTLE_TEXT))
        .child(text.into())
}

fn button(
    label: impl Into<SharedString>,
    cx: &mut Context<Pathos>,
    click: impl Fn(&mut Pathos, &mut Context<Pathos>) + 'static,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(label.clone())
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded(px(6.0))
        .border_1()
        .border_color(rgb(CONTROL_BORDER))
        .bg(rgb(CONTROL))
        .text_sm()
        .text_color(rgb(SOFT_TEXT))
        .child(label)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                click(this, cx);
            }),
        )
}
