//! The GPUI [`FeatureView`] for [`PathosWindow`]: draws the top bar, ruler,
//! scrolled lanes, piano roll, plugin panel, proposal card, and footer purely
//! from [`WindowState`], dispatching every gesture via [`Dispatcher`].

use std::num::NonZeroU32;
use std::ops::Range;

use gpui::{
    App, Div, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Rgba, ScrollWheelEvent, Window, canvas, div, prelude::*, px, rgb, rgba,
};
use pathos_core::{CENTER_PAN, Clip, PPQ, Project, Tick, UNITY_VOLUME};
use pathos_window::layout::{
    self, BEAT_WIDTH, FOOTER_HEIGHT, Fader, HEADER_WIDTH, HIGHEST_PITCH, KEYBOARD_WIDTH,
    LANE_HEIGHT, LOWEST_PITCH, ROLL_BEAT_WIDTH, ROLL_RULER_HEIGHT, ROW_HEIGHT, RULER_HEIGHT, Rect,
    TIMELINE_TOP, TOP_BAR_HEIGHT,
};
use pathos_window::meter::{self, Meter};
use pathos_window::{PathosWindow, WindowAction, WindowState, editor, readout};
use silon_gpui::{Dispatcher, FeatureView};
use silon_ui::Theme;

use crate::theme::{
    ACCENT, BEAT_LINE, BLACK_KEY, BLACK_KEY_ROW, CONTROL_BORDER, ERROR, FINDING, GRID, LANE, LOOP,
    METER_HIGH, METER_LOW, MUTED, PLAYHEAD, READOUT, SELECTION, SOFT_TEXT, SOLOED, TRACK_COLORS,
    WHITE_KEY, WHITE_KEY_LINE, WHITE_KEY_ROW, key_cap,
};
use crate::{agent, plugin_panel};

/// The keys the footer lists, with what each does. The loop's and the
/// metronome's are on their buttons and the track's on the ruler.
const KEYS: [(&str, &str); 9] = [
    ("Space", "play"),
    ("Home", "start"),
    ("S", "split"),
    ("Delete", "delete"),
    ("Ctrl Z", "undo"),
    ("Ctrl Shift Z", "redo"),
    ("Ctrl S", "save"),
    ("Ctrl Shift S", "save as"),
    ("Ctrl O", "open"),
];

/// The height of the strip at the top of a clip.
const CLIP_STRIP: f32 = 16.0;

/// Silon [`FeatureView`] rendering [`PathosWindow`].
pub struct PathosView;

impl FeatureView<PathosWindow> for PathosView {
    fn view(
        state: &WindowState,
        dispatcher: Dispatcher<WindowAction>,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement + use<> {
        let title_slot = window.use_keyed_state("pathos-title", cx, |_, _| String::new());
        let title = state.title();
        title_slot.update(cx, |last, _| {
            if *last != title {
                window.set_window_title(&title);
                *last = title;
            }
        });

        let focus_slot = window.use_keyed_state("pathos-focus", cx, |_, cx| cx.focus_handle());
        let focus = focus_slot.read(cx).clone();
        if window.focused(cx).is_none() {
            let focus = focus.clone();
            window.defer(cx, move |window, _| window.focus(&focus));
        }

        let theme = Theme::of(cx);
        let view = state.editor.view();
        let (width, height) = (view.width, view.height);
        let status = state.status();
        let project = state.editor.history().present();
        let selected = state.editor.selected();
        let sample_rate = state.audio.sample_rate.and_then(NonZeroU32::new);
        let (tick, frame, playhead) = match sample_rate {
            Some(rate) => {
                let frame = state.audio.frame;
                let tick = layout::tick_at(project, rate, frame);
                let x = layout::playhead_x(project, rate, frame);
                (tick, frame, Some(x))
            }
            None => (0, 0, None),
        };

        let top_bar = top_bar(
            state,
            width,
            tick,
            frame,
            sample_rate,
            dispatcher.clone(),
            cx,
        );
        let anchor = state.proposal.as_ref().and_then(|proposal| proposal.anchor);
        let proposal = state
            .proposal
            .as_ref()
            .map(|proposal| agent::proposal_card(proposal, width, dispatcher.clone(), cx));
        let panel = state.panel().map(|panel| {
            let rect = layout::plugin_panel_rect(&view);
            plugin_panel::plugin_panel(panel, state, rect, dispatcher.clone(), cx)
        });
        let shown = layout::lanes_rect(&view, selected.is_some());

        // Reports the laid-out window size back to the store as an action
        // instead of reading window geometry directly during view rendering.
        let on_resize = dispatcher.clone();
        let size_observer = canvas(
            move |bounds, window, cx| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                if w > 0.0 && h > 0.0 && (w != width || h != height) {
                    let on_resize = on_resize.clone();
                    window.defer(cx, move |_, cx| {
                        on_resize.dispatch(
                            WindowAction::Resized {
                                width: w,
                                height: h,
                            },
                            cx,
                        );
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();

        let on_key = dispatcher.clone();
        let on_down = dispatcher.clone();
        let on_move = dispatcher.clone();
        let on_up = dispatcher.clone();
        let on_scroll = dispatcher;
        let clicked_focus = focus.clone();

        div()
            .size_full()
            .relative()
            .bg(theme.colors.background)
            .text_color(theme.colors.text)
            .text_xs()
            .track_focus(&focus)
            .on_key_down(move |event: &KeyDownEvent, _, cx| {
                let modifiers = &event.keystroke.modifiers;
                on_key.dispatch(
                    WindowAction::KeyDown {
                        key: event.keystroke.key.clone(),
                        secondary: modifiers.secondary(),
                        shift: modifiers.shift,
                        typed: event.keystroke.key_char.clone(),
                    },
                    cx,
                );
            })
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    window.focus(&clicked_focus);
                    on_down.dispatch(
                        WindowAction::MouseDown {
                            x: f32::from(event.position.x),
                            y: f32::from(event.position.y),
                            clicks: event.click_count,
                        },
                        cx,
                    );
                },
            )
            .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                on_move.dispatch(
                    WindowAction::MouseMove {
                        x: f32::from(event.position.x),
                        y: f32::from(event.position.y),
                    },
                    cx,
                );
            })
            .on_mouse_up(MouseButton::Left, move |event: &MouseUpEvent, _, cx| {
                on_up.dispatch(
                    WindowAction::MouseUp {
                        x: f32::from(event.position.x),
                        y: f32::from(event.position.y),
                    },
                    cx,
                );
            })
            .on_scroll_wheel(move |event: &ScrollWheelEvent, _, cx| {
                let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                // A line of a wheel is a third of a lane, so a notch of three
                // lines scrolls one lane.
                let delta = event.delta.pixel_delta(px(LANE_HEIGHT / 3.0));
                on_scroll.dispatch(
                    WindowAction::Scroll {
                        x,
                        y,
                        delta_y: -f32::from(delta.y),
                    },
                    cx,
                );
            })
            .child(size_observer)
            .children(top_bar)
            .children(ruler(project, state.looping.as_ref(), playhead, width, cx))
            .child(scrolled(
                shown,
                view.scroll,
                lanes(state, width, cx)
                    .into_iter()
                    .chain(
                        project
                            .clips()
                            .iter()
                            .map(|clip| clip_view(project, clip, Some(clip.id) == selected, cx)),
                    )
                    .chain(
                        state
                            .looping
                            .as_ref()
                            .map(|ticks| at(layout::loop_rect(project, ticks)).bg(rgba(LOOP))),
                    )
                    .chain(anchor.map(|anchor| {
                        at(layout::anchor_rect(
                            project,
                            anchor.track,
                            &(anchor.start..anchor.end),
                        ))
                        .bg(rgba(FINDING << 8 | 0x1f))
                        .border_1()
                        .border_color(rgba(FINDING << 8 | 0xb3))
                    }))
                    .chain(playhead.map(|x| {
                        at(Rect {
                            x,
                            y: TIMELINE_TOP,
                            width: 1.0,
                            height: project.track_count() as f32 * LANE_HEIGHT,
                        })
                        .bg(rgb(PLAYHEAD))
                    })),
            ))
            .children(selected.map(|id| piano_roll(project, id, width, height, cx)))
            .children(panel)
            .children(proposal)
            .child(footer(status, width, height, cx))
    }
}

/// The bar at the top: the file, the transport, the readout, the loop and
/// metronome toggles, the master volume and the meter (ADR 27).
fn top_bar(
    state: &WindowState,
    width: f32,
    tick: Tick,
    frame: u64,
    sample_rate: Option<NonZeroU32>,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Vec<Div> {
    let theme = Theme::of(cx);
    let project = state.editor.history().present();
    let playing = state.audio.playing;
    let name = state.document_name();
    let modified = state.needs_close_confirmation();
    let time = match sample_rate {
        Some(rate) => readout::time_label(frame, rate),
        None => "-:--.---".into(),
    };
    let on_rewind = dispatcher.clone();
    let on_play = dispatcher.clone();
    let on_loop = dispatcher.clone();
    let on_metronome = dispatcher;
    let mut elements = vec![
        at(Rect {
            x: 0.0,
            y: 0.0,
            width,
            height: TOP_BAR_HEIGHT,
        })
        .bg(theme.colors.surface)
        .border_b_1()
        .border_color(theme.colors.border),
        at(Rect {
            x: 16.0,
            y: 0.0,
            width: layout::home_rect().x - 32.0,
            height: TOP_BAR_HEIGHT,
        })
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child("pathos"),
        )
        .child(div().w(px(1.0)).h(px(16.0)).bg(rgb(CONTROL_BORDER)))
        .child(
            div()
                .truncate()
                .text_sm()
                .text_color(rgb(SOFT_TEXT))
                .child(name),
        )
        .children(modified.then(|| {
            div()
                .flex_none()
                .size(px(6.0))
                .rounded(px(3.0))
                .bg(rgb(MUTED))
        })),
        at(Rect {
            x: layout::home_rect().x - 4.0,
            y: layout::home_rect().y - 3.0,
            width: layout::play_rect().x + layout::play_rect().width - layout::home_rect().x + 8.0,
            height: layout::home_rect().height + 6.0,
        })
        .rounded(px(8.0))
        .bg(theme.colors.background)
        .border_1()
        .border_color(theme.colors.border),
        at(layout::home_rect())
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.radius_md)
            .text_color(rgb(SOFT_TEXT))
            .child("⏮")
            .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                on_rewind.dispatch(WindowAction::Rewind, cx);
            }),
        at(layout::play_rect())
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.radius_md)
            .bg(theme.colors.accent)
            .text_color(theme.colors.on_accent)
            .child(if playing { "■" } else { "▶" })
            .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                on_play.dispatch(WindowAction::PlayOrStop, cx);
            }),
        readout_view(
            &readout::position_label(tick),
            &time,
            &readout::tempo_label(project, tick),
            cx,
        ),
        toggle_view(
            layout::loop_button_rect(),
            "Loop",
            "L",
            state.looping.is_some(),
            cx,
        )
        .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            on_loop.dispatch(WindowAction::ToggleLoop, cx);
        }),
        toggle_view(
            layout::metronome_button_rect(),
            "Metronome",
            "K",
            state.metronome,
            cx,
        )
        .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            on_metronome.dispatch(WindowAction::ToggleMetronome, cx);
        }),
    ];
    let master = layout::master_rect(width);
    elements.push(
        at(Rect {
            y: 8.0,
            height: 14.0,
            ..master
        })
        .flex()
        .justify_end()
        .child(caption("Master", cx)),
    );
    elements.push(
        at(master)
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.radius_sm)
            .border_1()
            .border_color(theme.colors.border)
            .bg(theme.colors.neutral)
            .font_family(theme.font_mono.clone())
            .child(editor::volume_label(state.editor.volume(Fader::Master))),
    );
    elements.extend(meter_view(width, &state.meter, cx));
    elements
}

/// A small label above a value.
fn caption(text: &'static str, cx: &App) -> Div {
    let theme = Theme::of(cx);
    div()
        .text_size(px(10.0))
        .text_color(theme.colors.text_muted)
        .child(text.to_uppercase())
}

/// The position, the time and the tempo, each under its caption.
fn readout_view(position: &str, time: &str, tempo: &str, cx: &App) -> Div {
    let theme = Theme::of(cx);
    let mono = theme.font_mono.clone();
    let cell = |name: &'static str, value: &str, weight: FontWeight, width: f32| {
        div()
            .w(px(width))
            .h_full()
            .px(px(14.0))
            .flex()
            .flex_col()
            .justify_center()
            .child(caption(name, cx))
            .child(
                div()
                    .font_family(mono.clone())
                    .font_weight(weight)
                    .text_size(px(16.0))
                    .child(value.to_string()),
            )
    };
    at(layout::readout_rect())
        .flex()
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.colors.border)
        .bg(rgb(READOUT))
        .child(cell("Bar", position, FontWeight::MEDIUM, 92.0))
        .child(div().w(px(1.0)).h_full().bg(theme.colors.border))
        .child(cell("Time", time, FontWeight::NORMAL, 108.0))
        .child(div().w(px(1.0)).h_full().bg(theme.colors.border))
        .child(cell("Tempo", tempo, FontWeight::NORMAL, 82.0))
}

/// A button that turns something on and off, with its key.
fn toggle_view(rect: Rect, label: &'static str, key: &'static str, on: bool, cx: &App) -> Div {
    let theme = Theme::of(cx);
    let button = at(rect)
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(theme.radius_md)
        .border_1()
        .text_sm()
        .child(label)
        .child(key_cap(key, cx));
    if on {
        button
            .bg(rgba(ACCENT << 8 | 0x29))
            .border_color(rgba(ACCENT << 8 | 0xb3))
    } else {
        button
            .bg(theme.colors.neutral)
            .border_color(theme.colors.border)
            .text_color(rgb(SOFT_TEXT))
    }
}

/// The meter of each channel in its zones with a mark at its held peak, a
/// line at full scale and the scale below (ADR 25, ADR 30).
fn meter_view(width: f32, meter: &Meter, cx: &App) -> Vec<Div> {
    let theme = Theme::of(cx);
    let decibels = |decibels: f32| 10f32.powf(decibels / 20.0);
    let left = layout::meter_rect(width, 0);
    let at_level = |level: f32| left.width * meter::fraction(level);
    let (high, full) = (at_level(decibels(-6.0)), at_level(1.0));
    let mut elements = Vec::new();
    let channels = meter.levels().into_iter().zip(meter.holds());
    for (channel, (level, hold)) in channels.enumerate() {
        let rect = layout::meter_rect(width, channel);
        let filled = at_level(level);
        let zone = |from: f32, to: f32, color: u32| {
            at(Rect {
                x: rect.x + from,
                width: (filled.min(to) - from).max(0.0),
                ..rect
            })
            .bg(rgb(color))
        };
        elements.push(at(rect).rounded(px(2.0)).bg(theme.colors.border));
        elements.push(zone(0.0, high, METER_LOW));
        elements.push(zone(high, full, METER_HIGH));
        elements.push(zone(full, rect.width, ERROR));
        elements.push(
            at(Rect {
                x: rect.x + full,
                width: 1.0,
                ..rect
            })
            .bg(theme.colors.surface),
        );
        if let Some(mark) = layout::hold_rect(width, channel, meter::fraction(hold)) {
            let color = match meter::zone(hold) {
                meter::Zone::Low => METER_LOW,
                meter::Zone::High => METER_HIGH,
                meter::Zone::Clip => ERROR,
            };
            elements.push(at(mark).bg(rgb(color)));
        }
    }
    let below = layout::meter_rect(width, 1);
    elements.extend([-60.0, -24.0, -12.0, -6.0, 0.0, 6.0].map(|level: f32| {
        let x = below.x + at_level(decibels(level)).clamp(8.0, below.width - 8.0);
        at(Rect {
            x: x - 16.0,
            y: below.y + below.height + 2.0,
            width: 32.0,
            height: 12.0,
        })
        .flex()
        .justify_center()
        .font_family(theme.font_mono.clone())
        .text_size(px(9.0))
        .text_color(theme.colors.text_muted)
        .child(if level > 0.0 {
            format!("+{level}")
        } else {
            format!("{level}")
        })
    }));
    elements
}

/// The ruler between the top bar and the lanes: the number of each bar, a
/// tick on each beat, the loop and where the playhead is.
fn ruler(
    project: &Project,
    looping: Option<&Range<Tick>>,
    playhead: Option<f32>,
    width: f32,
    cx: &App,
) -> Vec<Div> {
    let theme = Theme::of(cx);
    let top = TOP_BAR_HEIGHT;
    let mut elements = vec![
        at(Rect {
            x: 0.0,
            y: top,
            width: HEADER_WIDTH,
            height: RULER_HEIGHT,
        })
        .flex()
        .items_center()
        .justify_between()
        .px_3()
        .bg(theme.colors.surface)
        .border_b_1()
        .border_r_1()
        .border_color(theme.colors.border)
        .child(caption("Tracks", cx))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_color(theme.colors.text_muted)
                .child(key_cap("T", cx))
                .child("add"),
        ),
        at(Rect {
            x: HEADER_WIDTH,
            y: top,
            width: width - HEADER_WIDTH,
            height: RULER_HEIGHT,
        })
        .bg(rgb(LANE))
        .border_b_1()
        .border_color(theme.colors.border),
    ];
    let beats = ((width - HEADER_WIDTH) / BEAT_WIDTH) as u64;
    for beat in 0..=beats {
        let x = HEADER_WIDTH + beat as f32 * BEAT_WIDTH;
        if beat % 4 == 0 {
            elements.push(
                at(Rect {
                    x,
                    y: top,
                    width: 1.0,
                    height: RULER_HEIGHT,
                })
                .bg(rgb(CONTROL_BORDER)),
            );
            elements.push(
                at(Rect {
                    x: x + 6.0,
                    y: top + 4.0,
                    width: 4.0 * BEAT_WIDTH - 8.0,
                    height: 14.0,
                })
                .font_family(theme.font_mono.clone())
                .text_size(px(11.0))
                .text_color(theme.colors.text_muted)
                .child((beat / 4 + 1).to_string()),
            );
        } else {
            elements.push(
                at(Rect {
                    x,
                    y: top + RULER_HEIGHT - 5.0,
                    width: 1.0,
                    height: 5.0,
                })
                .bg(rgb(CONTROL_BORDER)),
            );
        }
    }
    if let Some(ticks) = looping {
        let lanes = layout::loop_rect(project, ticks);
        elements.push(
            at(Rect {
                y: top + 4.0,
                height: 10.0,
                ..lanes
            })
            .border_t_2()
            .border_l_2()
            .border_r_2()
            .rounded_t(px(3.0))
            .border_color(theme.colors.accent),
        );
    }
    if let Some(x) = playhead {
        elements.push(
            at(Rect {
                x: x - 6.0,
                y: TIMELINE_TOP - 11.0,
                width: 13.0,
                height: 11.0,
            })
            .flex()
            .justify_center()
            .text_size(px(10.0))
            .text_color(rgb(PLAYHEAD))
            .child("▼"),
        );
    }
    elements
}

/// The bar at the bottom: the status when there is one, else the keys.
fn footer(status: Option<(String, bool)>, width: f32, height: f32, cx: &App) -> Div {
    let theme = Theme::of(cx);
    let bar = at(Rect {
        x: 0.0,
        y: height - FOOTER_HEIGHT,
        width,
        height: FOOTER_HEIGHT,
    })
    .flex()
    .items_center()
    .gap_4()
    .px_4()
    .bg(theme.colors.surface)
    .border_t_1()
    .border_color(theme.colors.border)
    .text_color(theme.colors.text_muted);
    match status {
        Some((message, error)) => bar
            .text_color(if error {
                theme.colors.danger
            } else {
                rgb(SOFT_TEXT).into()
            })
            .child(div().truncate().child(message)),
        None => bar.children(KEYS.map(|(key, action)| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .child(key_cap(key, cx))
                .child(action)
        })),
    }
}

/// The color of `track`, `alpha` of 255 opaque.
fn track_color(track: u64, alpha: u8) -> Rgba {
    let color = TRACK_COLORS[(track % TRACK_COLORS.len() as u64) as usize];
    rgba(color << 8 | u32::from(alpha))
}

/// The track headers, the lanes and a line on every beat, stronger on a bar.
fn lanes(state: &WindowState, width: f32, cx: &App) -> Vec<Div> {
    let theme = Theme::of(cx);
    let editor = &state.editor;
    let project = editor.history().present();
    let unfrozen = pathos_render::unfrozen_tracks(project);
    let mut elements = Vec::new();
    for track in 0..project.track_count() {
        let top = layout::lane_top(track);
        let settings = project.track(track).unwrap_or_default();
        elements.push(
            at(Rect {
                x: 0.0,
                y: top,
                width: HEADER_WIDTH,
                height: LANE_HEIGHT,
            })
            .bg(theme.colors.surface)
            .border_b_1()
            .border_color(theme.colors.border),
        );
        elements.push(
            at(Rect {
                x: 0.0,
                y: top,
                width: 4.0,
                height: LANE_HEIGHT,
            })
            .bg(track_color(track, if settings.muted { 0x59 } else { 0xff })),
        );
        elements.push(
            at(layout::name_rect(track))
                .flex()
                .items_center()
                .text_sm()
                .child(div().truncate().child(format!("Track {}", track + 1))),
        );
        elements.push(
            at(layout::plugin_rect(track))
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .border_1()
                .border_color(rgb(CONTROL_BORDER))
                .bg(theme.colors.neutral)
                .text_size(px(10.0))
                .text_color(if unfrozen.contains(&track) {
                    rgb(MUTED).into()
                } else {
                    theme.colors.text_muted
                })
                .child(state.plugin_label(track)),
        );
        let button = |rect, label: &'static str, on: bool, color: u32| {
            let button = at(rect)
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .border_1()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(label);
            if on {
                button
                    .bg(rgb(color))
                    .border_color(rgb(color))
                    .text_color(theme.colors.on_accent)
            } else {
                button
                    .bg(theme.colors.neutral)
                    .border_color(rgb(CONTROL_BORDER))
            }
        };
        elements.push(button(layout::mute_rect(track), "M", settings.muted, MUTED));
        elements.push(button(layout::solo_rect(track), "S", settings.solo, SOLOED));
        elements.extend(pan_view(track, editor.pan(track), cx));
        elements.extend(fader_view(track, editor.volume(Fader::Track(track)), cx));
        elements.push(
            at(Rect {
                x: HEADER_WIDTH,
                y: top,
                width: width - HEADER_WIDTH,
                height: LANE_HEIGHT,
            })
            .bg(rgb(LANE))
            .border_b_1()
            .border_color(rgb(BEAT_LINE)),
        );
    }
    let beats = ((width - HEADER_WIDTH) / BEAT_WIDTH) as u64;
    elements.extend((0..=beats).map(|beat| {
        at(Rect {
            x: HEADER_WIDTH + beat as f32 * BEAT_WIDTH,
            y: TIMELINE_TOP,
            width: 1.0,
            height: project.track_count() as f32 * LANE_HEIGHT,
        })
        .bg(rgb(if beat % 4 == 0 { GRID } else { BEAT_LINE }))
    }));
    elements
}

/// The pan of `track`: a bar that grows from its center toward the side the
/// track is panned to, over its label.
fn pan_view(track: u64, pan: u8, cx: &App) -> [Div; 4] {
    let theme = Theme::of(cx);
    let rect = layout::pan_rect(track);
    let bar = Rect {
        y: rect.y + 4.0,
        height: 4.0,
        ..rect
    };
    let center = bar.x + bar.width / 2.0;
    let offset = (f32::from(pan) - f32::from(CENTER_PAN)) / f32::from(CENTER_PAN) * bar.width / 2.0;
    [
        at(bar).rounded(px(2.0)).bg(theme.colors.border),
        at(Rect {
            x: center,
            y: bar.y - 2.0,
            width: 1.0,
            height: 8.0,
        })
        .bg(theme.colors.text_muted),
        at(Rect {
            x: center + offset.min(0.0),
            width: offset.abs(),
            ..bar
        })
        .rounded(px(2.0))
        .bg(track_color(track, 0xcc)),
        at(Rect {
            y: bar.y + 6.0,
            height: rect.height - 10.0,
            ..rect
        })
        .flex()
        .justify_center()
        .font_family(theme.font_mono.clone())
        .text_size(px(10.0))
        .text_color(theme.colors.text_muted)
        .child(editor::pan_label(pan)),
    ]
}

/// The volume of `track`: a fader on the meter's scale (ADR 25) and its level
/// in decibels.
fn fader_view(track: u64, volume: u16, cx: &App) -> [Div; 4] {
    const VALUE_WIDTH: f32 = 56.0;
    let theme = Theme::of(cx);
    let rect = layout::volume_rect(track);
    let groove = Rect {
        y: rect.y + rect.height / 2.0 - 2.0,
        width: rect.width - VALUE_WIDTH - 8.0,
        height: 4.0,
        ..rect
    };
    let position = groove.width * meter::fraction(f32::from(volume) / f32::from(UNITY_VOLUME));
    [
        at(groove).rounded(px(2.0)).bg(theme.colors.border),
        at(Rect {
            width: position,
            ..groove
        })
        .rounded(px(2.0))
        .bg(track_color(track, 0xb3)),
        at(Rect {
            x: groove.x + position - 2.0,
            y: groove.y - 4.0,
            width: 4.0,
            height: 12.0,
        })
        .rounded(px(2.0))
        .bg(theme.colors.text),
        at(Rect {
            x: rect.x + rect.width - VALUE_WIDTH,
            width: VALUE_WIDTH,
            ..rect
        })
        .flex()
        .items_center()
        .justify_end()
        .font_family(theme.font_mono.clone())
        .text_size(px(11.0))
        .child(editor::volume_label(volume)),
    ]
}

/// A clip in the color of its track, fainter when the track is muted, with a
/// strip naming its bar and its notes drawn small below it.
fn clip_view(project: &Project, clip: &Clip, selected: bool, cx: &App) -> Div {
    let theme = Theme::of(cx);
    let muted = project.track(clip.track).is_some_and(|track| track.muted);
    let [fill, border, strip, notes] = if muted {
        [0x14, 0x40, 0x2e, 0x59]
    } else {
        [0x33, 0x8c, 0x80, 0xf2]
    };
    let rect = layout::clip_rect(clip);
    let view = at(Rect {
        x: rect.x + 1.0,
        y: rect.y + 5.0,
        width: (rect.width - 2.0).max(1.0),
        height: rect.height - 10.0,
    })
    .rounded(px(5.0))
    .overflow_hidden()
    .bg(track_color(clip.track, fill))
    .child(
        div()
            .h(px(CLIP_STRIP))
            .px_1()
            .text_size(px(10.0))
            .text_color(if muted {
                theme.colors.text_muted
            } else {
                theme.colors.text
            })
            .bg(track_color(clip.track, strip))
            .child(format!("bar {}", clip.start / (4 * PPQ) + 1)),
    )
    .children(thumbnail(project, clip, track_color(clip.track, notes)));
    if selected {
        view.border_2().border_color(rgb(SELECTION))
    } else {
        view.border_1()
            .border_color(track_color(clip.track, border))
    }
}

/// The notes of a clip drawn small inside it below its strip, spread over the
/// pitches it uses.
fn thumbnail(project: &Project, clip: &Clip, color: Rgba) -> Vec<Div> {
    let notes: Vec<_> = project.notes(clip.id).collect();
    let (Some(low), Some(high)) = (
        notes.iter().map(|note| note.pitch).min(),
        notes.iter().map(|note| note.pitch).max(),
    ) else {
        return Vec::new();
    };
    let rows = f32::from(high - low + 1);
    let top = CLIP_STRIP + 4.0;
    let row = (LANE_HEIGHT - 10.0 - top - 4.0) / rows;
    let clip_width = layout::clip_rect(clip).width;
    notes
        .iter()
        .map(|note| {
            at(Rect {
                x: note.start as f32 / clip.length as f32 * clip_width,
                y: top + f32::from(high - note.pitch) * row,
                width: (note.length as f32 / clip.length as f32 * clip_width).max(1.0),
                height: row.clamp(1.0, 3.0),
            })
            .bg(color)
        })
        .collect()
}

/// The piano roll of the clip `id`: a ruler naming the clip and numbering its
/// beats, a keyboard, a row per pitch, a line per sixteenth, stronger on a
/// beat, and the notes in the color of the clip's track (ADR 28).
fn piano_roll(project: &Project, id: u64, width: f32, height: f32, cx: &App) -> Div {
    let theme = Theme::of(cx);
    let Some(clip) = project.clips().iter().find(|clip| clip.id == id) else {
        return div();
    };
    let top = layout::roll_top(height);
    let ruler = top - ROLL_RULER_HEIGHT;
    let roll_width = layout::roll_width(clip);
    let bar = clip.start / (4 * PPQ) + 1;
    let keyboard = HEADER_WIDTH - KEYBOARD_WIDTH;
    let mut elements = vec![
        at(Rect {
            x: 0.0,
            y: ruler,
            width,
            height: ROLL_RULER_HEIGHT + layout::roll_height(),
        })
        .bg(theme.colors.surface)
        .border_t_1()
        .border_color(theme.colors.border),
        at(Rect {
            x: 12.0,
            y: ruler,
            width: keyboard - 12.0,
            height: ROLL_RULER_HEIGHT,
        })
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_none()
                .size(px(8.0))
                .rounded(px(2.0))
                .bg(track_color(clip.track, 0xff)),
        )
        .child(
            div()
                .truncate()
                .child(format!("Track {} / bar {bar}", clip.track + 1)),
        ),
    ];
    for beat in 0..clip.length.div_ceil(PPQ) {
        let x = HEADER_WIDTH + beat as f32 * ROLL_BEAT_WIDTH;
        elements.push(
            at(Rect {
                x,
                y: ruler,
                width: ROLL_BEAT_WIDTH,
                height: ROLL_RULER_HEIGHT,
            })
            .flex()
            .items_center()
            .pl(px(6.0))
            .border_l_1()
            .border_color(rgb(CONTROL_BORDER))
            .font_family(theme.font_mono.clone())
            .text_size(px(10.0))
            .text_color(theme.colors.text_muted)
            .child(readout::beat_label(clip.start + beat * PPQ)),
        );
    }
    for pitch in LOWEST_PITCH..=HIGHEST_PITCH {
        let y = layout::row_top(height, pitch);
        let black = matches!(pitch % 12, 1 | 3 | 6 | 8 | 10);
        let row = at(Rect {
            x: HEADER_WIDTH,
            y,
            width: roll_width,
            height: ROW_HEIGHT,
        })
        .bg(rgb(if black { BLACK_KEY_ROW } else { WHITE_KEY_ROW }));
        elements.push(if pitch % 12 == 0 {
            row.border_b_1().border_color(theme.colors.border)
        } else {
            row
        });
        let key = Rect {
            x: keyboard,
            y,
            width: if black {
                KEYBOARD_WIDTH * 0.6
            } else {
                KEYBOARD_WIDTH
            },
            height: ROW_HEIGHT,
        };
        elements.push(if black {
            at(key).rounded_r(px(2.0)).bg(rgb(BLACK_KEY))
        } else {
            at(key)
                .flex()
                .items_center()
                .justify_end()
                .pr(px(4.0))
                .bg(rgb(WHITE_KEY))
                .border_b_1()
                .border_color(if matches!(pitch % 12, 0 | 5) {
                    theme.colors.text_muted
                } else {
                    rgb(WHITE_KEY_LINE).into()
                })
                .font_family(theme.font_mono.clone())
                .text_size(px(7.0))
                .text_color(rgb(BLACK_KEY))
                .children((pitch % 12 == 0).then(|| format!("C{}", i32::from(pitch / 12) - 1)))
        });
    }
    for sixteenth in 0..=clip.length / (PPQ / 4) {
        elements.push(
            at(Rect {
                x: HEADER_WIDTH + sixteenth as f32 * ROLL_BEAT_WIDTH / 4.0,
                y: top,
                width: 1.0,
                height: layout::roll_height(),
            })
            .bg(rgb(if sixteenth % 4 == 0 {
                CONTROL_BORDER
            } else {
                GRID
            })),
        );
    }
    elements.extend(
        project
            .notes(id)
            .filter_map(|note| layout::note_rect(height, note))
            .map(|rect| {
                at(rect)
                    .rounded(px(2.0))
                    .bg(track_color(clip.track, 0xff))
                    .border_1()
                    .border_color(rgba(0x0000_0059))
            }),
    );
    div().children(elements)
}

/// The space `shown` of the window, which shows `elements` moved up by
/// `scroll` and cuts them at its edges (ADR 29). The elements are placed in
/// window coordinates as if nothing were scrolled.
fn scrolled(shown: Rect, scroll: f32, elements: impl IntoIterator<Item = Div>) -> Div {
    at(shown).overflow_hidden().child(
        div()
            .absolute()
            .left(px(-shown.x))
            .top(px(-shown.y - scroll))
            .children(elements),
    )
}

/// An element placed at `rect` of its parent.
fn at(rect: Rect) -> Div {
    div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.width))
        .h(px(rect.height))
}
