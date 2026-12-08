mod agent;
mod controller;
mod editor;
mod file;
mod layout;
mod live;
mod meter;
mod plugin_panel;
mod readout;
mod theme;

use std::borrow::Cow;
use std::io;
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    App, Application, Bounds, Context, Div, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathPromptOptions, PromptLevel, Rgba,
    ScrollWheelEvent, Task, TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*,
    px, rgb, rgba, size,
};
use pathos_agent::Listener;
use pathos_core::{CENTER_PAN, Clip, PPQ, Project, Tick, UNITY_VOLUME};
use pathos_playback::live::Format;
use pathos_playback::output::Output;
use pathos_plugins::HostProgram;
use pathos_plugins::find::{PluginSearch, System, clap_folders};
use pathos_plugins::jobs::Job;
use pathos_plugins::live::LiveNews;

use controller::{Action, Controller, Notice};
use editor::Input;
use layout::{
    BEAT_WIDTH, FOOTER_HEIGHT, Fader, HEADER_WIDTH, HIGHEST_PITCH, KEYBOARD_WIDTH, LANE_HEIGHT,
    LOWEST_PITCH, ROLL_BEAT_WIDTH, ROLL_RULER_HEIGHT, ROW_HEIGHT, RULER_HEIGHT, Rect, TIMELINE_TOP,
    TOP_BAR_HEIGHT, WINDOW_HEIGHT, WINDOW_WIDTH,
};
use meter::Meter;
use theme::*;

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

/// How long a save waits for the live plugins to keep their changes. Each
/// run's own wait for its plugin's save ends sooner, so this is the last
/// limit, for a run that cannot answer at all.
const LIVE_SAVE: Duration = Duration::from_secs(12);

/// How often a save looks whether the live plugins have answered.
const CHECK_SAVE: Duration = Duration::from_millis(50);

struct Pathos {
    controller: Controller,
    focus: FocusHandle,
    /// The audio device, or why it could not be opened. Editing works
    /// without one.
    output: Result<Output, String>,
    /// The window title last set, so that it is set only when it changes.
    title: String,
    /// Whether the window is asking to save before it closes.
    asking_to_close: bool,
    meter: Meter,
    /// When the meter last took the peaks of the audio thread.
    metered: Option<Instant>,
    /// The program that loads plugins, or why there is none.
    host: Result<HostProgram, String>,
    /// Where the threads of live plugins say what they do.
    live_news: mpsc::UnboundedSender<LiveNews>,
    /// When the window opened, from which the live plugins count time.
    opened: Instant,
    /// The wait for the next start of a live plugin that ended.
    retry: Option<Task<()>>,
}

impl Pathos {
    fn handle(&mut self, input: Input, cx: &mut Context<Self>) {
        if self.controller.handle(input) {
            self.publish();
        }
        cx.notify();
    }

    /// Stops playback, rewinds to the start and publishes the open project.
    fn reset_transport_and_publish(&mut self) {
        if let Ok(output) = &self.output {
            output.transport().stop();
            output.transport().seek(0);
        }
        self.publish();
    }

    /// Saves to the document's file, or asks for one when it has none or when
    /// `choose` is set. The task tells whether the document was saved.
    fn save(&mut self, choose: bool, cx: &mut Context<Self>) -> Task<bool> {
        if let (Some(path), false) = (self.controller.saved.path(), choose) {
            let saved = self.save_to(path.to_path_buf());
            return self.finish_save(saved, cx);
        }
        let name = format!("untitled.{}", file::EXTENSION);
        let prompt = cx.prompt_for_new_path(&self.controller.saved.directory(), Some(&name));
        cx.spawn(async move |this, cx| {
            let answer = prompt.await;
            let finished = this.update(cx, |this, cx| {
                let saved = match answer {
                    Ok(Ok(Some(path))) => this.save_to(path),
                    Ok(Err(error)) => {
                        this.controller.notice =
                            Some(Notice::Failed(format!("cannot ask for a file: {error}")));
                        false
                    }
                    Ok(Ok(None)) | Err(_) => false,
                };
                cx.notify();
                this.finish_save(saved, cx)
            });
            match finished {
                Ok(finished) => finished.await,
                Err(_) => false,
            }
        })
    }

    fn save_to(&mut self, path: PathBuf) -> bool {
        self.controller.save_to(path)
    }

    /// Waits until the live plugins have answered the captures that a save
    /// asked for, up to [`LIVE_SAVE`], and writes the save again with them.
    /// The window stays usable meanwhile. The task tells whether nothing is
    /// left unsaved.
    fn finish_save(&mut self, saved: bool, cx: &mut Context<Self>) -> Task<bool> {
        if !saved || !self.controller.saving_live() {
            return Task::ready(saved && !self.controller.needs_close_confirmation());
        }
        let started = clock();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CHECK_SAVE).await;
                let waits = this.update(cx, |this, _| {
                    this.controller.saving_live() && clock() - started < LIVE_SAVE
                });
                if !matches!(waits, Ok(true)) {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                let saved = this.controller.finish_save();
                cx.notify();
                saved
            })
            .unwrap_or(false)
        })
    }

    /// Whether the window may close now. With unsaved changes it asks first,
    /// and closes the window itself once they are saved or discarded.
    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.controller.needs_close_confirmation() {
            return true;
        }
        if self.asking_to_close {
            return false;
        }
        self.asking_to_close = true;
        let name = self.controller.document_name();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Save the changes to {name}?"),
            Some("Unsaved changes will be lost."),
            &["Save", "Close Without Saving", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let close = match answer.await {
                Ok(0) => match this.update(cx, |this, cx| this.save(false, cx)) {
                    Ok(saving) => saving.await,
                    Err(_) => false,
                },
                Ok(1) => true,
                _ => false,
            };
            let _ = this.update(cx, |this, _| this.asking_to_close = false);
            if close {
                let _ = cx.update(|window, _| window.remove_window());
            }
        })
        .detach();
        false
    }

    /// Asks for a file and opens it, unless there are unsaved changes.
    fn open(&mut self, cx: &mut Context<Self>) {
        if !self.controller.can_open() {
            return;
        }
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let answer = prompt.await;
            this.update(cx, |this, cx| {
                match answer {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.open_path(path);
                        }
                    }
                    Ok(Err(error)) => {
                        this.controller.notice =
                            Some(Notice::Failed(format!("cannot ask for a file: {error}")))
                    }
                    Ok(Ok(None)) | Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_path(&mut self, path: PathBuf) {
        if self.controller.open_path(path) {
            self.reset_transport_and_publish();
        }
    }

    /// Applies the proposal the window shows (ADR 35).
    fn apply_proposal(&mut self, cx: &mut Context<Self>) {
        if self.controller.apply_proposal() {
            self.publish();
        }
        cx.notify();
    }

    fn dismiss_proposal(&mut self, cx: &mut Context<Self>) {
        self.controller.dismiss_proposal();
        cx.notify();
    }

    /// Answers the requests of agents on the socket until the window goes.
    fn listen(mut listener: Listener, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Some(call) = listener.next().await {
                let answered = this.update(cx, |this, cx| {
                    let response = this.controller.handle_request(call.request.clone());
                    call.reply(response);
                    cx.notify();
                });
                if answered.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Hands the project as it should sound now to the audio thread (ADR 18),
    /// or stops playback when it cannot be played.
    fn publish(&mut self) {
        if let Ok(output) = &self.output {
            match self.controller.snapshot(output.sample_rate()) {
                Some(snapshot) => output.publish(snapshot),
                None => output.transport().stop(),
            }
        }
        self.launch();
    }

    /// Draws the window again, and publishes the project if it changed.
    fn changed(&mut self, changed: bool, cx: &mut Context<Self>) {
        if changed {
            self.publish();
        } else {
            self.launch();
        }
        cx.notify();
    }

    /// The time since the window opened.
    fn now(&self) -> Duration {
        clock().saturating_duration_since(self.opened)
    }

    /// The rate and the block of a live plugin that starts now, or why none
    /// can.
    fn live_format(&self) -> Result<Format, String> {
        match &self.output {
            Ok(output) => output.live_format().map_err(|error| error.to_string()),
            Err(error) => Err(format!("there is no audio output: {error}")),
        }
    }

    /// Starts the threads of the live plugins that the controller starts
    /// (ADR 41).
    fn launch(&mut self) {
        loop {
            let starts = self.controller.take_live_starts();
            if starts.is_empty() {
                return;
            }
            for start in starts {
                let (track, run) = (start.track, start.run);
                let sender = self.live_news.clone();
                let say = move |news| {
                    // It fails once the window is gone, which ends the run.
                    let _ = sender.unbounded_send(news);
                };
                let thread = match &self.host {
                    Ok(program) => start.spawn(program.clone(), say),
                    Err(reason) => Err(io::Error::other(reason.clone())),
                };
                let now = self.now();
                self.controller.live_spawned(track, run, thread, now);
            }
        }
    }

    /// Takes what the threads of live plugins say until the window goes.
    fn hear_live(mut news: mpsc::UnboundedReceiver<LiveNews>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Some(it) = news.next().await {
                let heard = this.update(cx, |this, cx| {
                    let now = this.now();
                    let changed = this.controller.hear_live(it, now);
                    this.changed(changed, cx);
                    // A freeze that waited for its plugin's changes.
                    let job = this.controller.take_job();
                    this.start(job, cx);
                    this.wait_for_retry(cx);
                });
                if heard.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Starts again each live plugin that ended, once its wait is over, and
    /// asks for each capture of a plugin's changes once it is due.
    fn wait_for_retry(&mut self, cx: &mut Context<Self>) {
        let Some(at) = self.controller.next_live_poll() else {
            self.retry = None;
            return;
        };
        let wait = at.saturating_sub(self.now());
        self.retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                let now = this.now();
                this.controller.poll_live(now);
                this.changed(false, cx);
                this.wait_for_retry(cx);
            });
        }));
    }

    /// Starts the plugin of the panel's track, after a click of the user
    /// (ADR 41).
    fn load_plugin(&mut self, cx: &mut Context<Self>) {
        let format = self.live_format();
        let job = self.controller.load(format);
        self.start(job, cx);
        self.launch();
    }

    /// Starts every unfrozen CLAP plugin, one after another, after a click
    /// of the user (ADR 41).
    fn load_all(&mut self, cx: &mut Context<Self>) {
        let format = self.live_format();
        let job = self.controller.load_all(format);
        self.start(job, cx);
        self.launch();
    }

    /// Ends the plugin of the panel's track.
    fn unload_plugin(&mut self, cx: &mut Context<Self>) {
        let changed = self.controller.unload();
        self.changed(changed, cx);
    }

    /// Keeps what the plugin of the panel's track changed, after a click of
    /// the user.
    fn keep_settings(&mut self, cx: &mut Context<Self>) {
        self.controller.keep_settings();
        cx.notify();
    }

    /// Opens the own window of the plugin of the panel's track, after a
    /// click of the user. Its host process opens it.
    fn open_plugin_window(&mut self, cx: &mut Context<Self>) {
        self.controller.open_plugin_window();
        cx.notify();
    }

    /// Closes the own window of the plugin of the panel's track, after a
    /// click of the user.
    fn close_plugin_window(&mut self, cx: &mut Context<Self>) {
        self.controller.close_plugin_window();
        cx.notify();
    }

    /// Freezes the track of the plugin panel with the project's settings,
    /// without the changes of its plugin that could not be kept, after a
    /// click of the user.
    fn use_project_settings(&mut self, cx: &mut Context<Self>) {
        let output = self.output.as_ref().ok();
        let job = self
            .controller
            .use_project_settings(output.map(Output::sample_rate));
        self.start(job, cx);
        self.publish();
    }

    /// Lists the installed plugins, after a click of the user (ADR 41).
    fn scan_plugins(&mut self, cx: &mut Context<Self>) {
        let job = self.controller.scan_plugins();
        self.start(job, cx);
    }

    /// Freezes the track of the plugin panel, after a click of the user.
    fn freeze(&mut self, cx: &mut Context<Self>) {
        let output = self.output.as_ref().ok();
        let job = self.controller.freeze(output.map(Output::sample_rate));
        self.start(job, cx);
    }

    /// Starts a job on a thread of its own, and takes what it says here.
    fn start(&mut self, job: Option<Job>, cx: &mut Context<Self>) {
        cx.notify();
        let Some(job) = job else {
            return;
        };
        let number = job.number();
        let (sender, mut news) = mpsc::unbounded();
        let started = job.start(move |it| {
            // It fails once the window is gone, which has cancelled the job.
            let _ = sender.unbounded_send(it);
        });
        if let Err(error) = started {
            self.controller.job_ended(number, Some(error));
            return;
        }
        cx.spawn(async move |this, cx| {
            while let Some(it) = news.next().await {
                let heard = this.update(cx, |this, cx| {
                    let changed = this.controller.hear(it);
                    this.changed(changed, cx);
                });
                if heard.is_err() {
                    return;
                }
            }
            // The thread has ended, also if it panicked.
            let _ = this.update(cx, |this, cx| {
                this.controller.job_ended(number, None);
                cx.notify();
            });
        })
        .detach();
    }

    /// Loops the selected clip, or every clip, and stops looping when a loop
    /// is on (ADR 22).
    fn toggle_loop(&mut self, cx: &mut Context<Self>) {
        self.controller.toggle_loop();
        self.publish();
        cx.notify();
    }

    fn toggle_metronome(&mut self, cx: &mut Context<Self>) {
        self.controller.toggle_metronome();
        self.publish();
        cx.notify();
    }

    fn play_or_stop(&mut self, cx: &mut Context<Self>) {
        // What the snapshot lacked may be there by now.
        if !self.controller.playable() {
            self.publish();
        }
        if !self.controller.playable() {
            cx.notify();
            return;
        }
        if let Ok(output) = &self.output {
            let transport = output.transport();
            if transport.is_playing() {
                transport.stop();
            } else {
                transport.play();
            }
            cx.notify();
        }
    }

    fn rewind(&mut self, cx: &mut Context<Self>) {
        if let Ok(output) = &self.output {
            output.transport().seek(0);
            cx.notify();
        }
    }

    /// The bar at the top: the file, the transport, the readout, the loop and
    /// metronome toggles, the master volume and the meter (ADR 27).
    fn top_bar(&self, width: f32, tick: Tick, frame: u64, cx: &mut Context<Self>) -> Vec<Div> {
        let project = self.controller.editor.history().present();
        let playing = self
            .output
            .as_ref()
            .is_ok_and(|output| output.transport().is_playing());
        let name = self.controller.document_name();
        let modified = self.controller.needs_close_confirmation();
        let time = match &self.output {
            Ok(output) => readout::time_label(frame, output.sample_rate()),
            Err(_) => "-:--.---".into(),
        };
        let mut elements = vec![
            at(Rect {
                x: 0.0,
                y: 0.0,
                width,
                height: TOP_BAR_HEIGHT,
            })
            .bg(rgb(PANEL))
            .border_b_1()
            .border_color(rgb(GRID)),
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
                width: layout::play_rect().x + layout::play_rect().width - layout::home_rect().x
                    + 8.0,
                height: layout::home_rect().height + 6.0,
            })
            .rounded(px(8.0))
            .bg(rgb(BACKGROUND))
            .border_1()
            .border_color(rgb(GRID)),
            at(layout::home_rect())
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .text_color(rgb(SOFT_TEXT))
                .child("⏮")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.rewind(cx);
                    }),
                ),
            at(layout::play_rect())
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .bg(rgb(ACCENT))
                .text_color(rgb(BACKGROUND))
                .child(if playing { "■" } else { "▶" })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.play_or_stop(cx);
                    }),
                ),
            readout_view(
                &readout::position_label(tick),
                &time,
                &readout::tempo_label(project, tick),
            ),
            toggle_view(
                layout::loop_button_rect(),
                "Loop",
                "L",
                self.controller.looping.is_some(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.toggle_loop(cx);
                }),
            ),
            toggle_view(
                layout::metronome_button_rect(),
                "Metronome",
                "K",
                self.controller.metronome,
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.toggle_metronome(cx);
                }),
            ),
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
            .child(caption("Master")),
        );
        elements.push(
            at(master)
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .border_1()
                .border_color(rgb(GRID))
                .bg(rgb(CONTROL))
                .font_family(MONO)
                .child(editor::volume_label(
                    self.controller.editor.volume(Fader::Master),
                )),
        );
        elements.extend(meter_view(width, &self.meter));
        elements
    }
}

/// A small label above a value.
fn caption(text: &'static str) -> Div {
    div()
        .text_size(px(10.0))
        .text_color(rgb(SUBTLE_TEXT))
        .child(text.to_uppercase())
}

/// The position, the time and the tempo, each under its caption.
fn readout_view(position: &str, time: &str, tempo: &str) -> Div {
    let cell = |name: &'static str, value: &str, weight: FontWeight, width: f32| {
        div()
            .w(px(width))
            .h_full()
            .px(px(14.0))
            .flex()
            .flex_col()
            .justify_center()
            .child(caption(name))
            .child(
                div()
                    .font_family(MONO)
                    .font_weight(weight)
                    .text_size(px(16.0))
                    .child(value.to_string()),
            )
    };
    at(layout::readout_rect())
        .flex()
        .rounded(px(8.0))
        .border_1()
        .border_color(rgb(GRID))
        .bg(rgb(READOUT))
        .child(cell("Bar", position, FontWeight::MEDIUM, 92.0))
        .child(div().w(px(1.0)).h_full().bg(rgb(GRID)))
        .child(cell("Time", time, FontWeight::NORMAL, 108.0))
        .child(div().w(px(1.0)).h_full().bg(rgb(GRID)))
        .child(cell("Tempo", tempo, FontWeight::NORMAL, 82.0))
}

/// A button that turns something on and off, with its key.
fn toggle_view(rect: Rect, label: &'static str, key: &'static str, on: bool) -> Div {
    let button = at(rect)
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(px(6.0))
        .border_1()
        .text_sm()
        .child(label)
        .child(key_cap(key));
    if on {
        button
            .bg(rgba(ACCENT << 8 | 0x29))
            .border_color(rgba(ACCENT << 8 | 0xb3))
    } else {
        button
            .bg(rgb(CONTROL))
            .border_color(rgb(GRID))
            .text_color(rgb(SOFT_TEXT))
    }
}

/// The meter of each channel in its zones with a mark at its held peak, a
/// line at full scale and the scale below (ADR 25, ADR 30).
fn meter_view(width: f32, meter: &Meter) -> Vec<Div> {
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
        elements.push(at(rect).rounded(px(2.0)).bg(rgb(GRID)));
        elements.push(zone(0.0, high, METER_LOW));
        elements.push(zone(high, full, METER_HIGH));
        elements.push(zone(full, rect.width, ERROR));
        elements.push(
            at(Rect {
                x: rect.x + full,
                width: 1.0,
                ..rect
            })
            .bg(rgb(PANEL)),
        );
        // The held peak, in the color of its zone (ADR 30).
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
        .font_family(MONO)
        .text_size(px(9.0))
        .text_color(rgb(SUBTLE_TEXT))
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
) -> Vec<Div> {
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
        .bg(rgb(PANEL))
        .border_b_1()
        .border_r_1()
        .border_color(rgb(GRID))
        .child(caption("Tracks"))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_color(rgb(SUBTLE_TEXT))
                .child(key_cap("T"))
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
        .border_color(rgb(GRID)),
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
                .font_family(MONO)
                .text_size(px(11.0))
                .text_color(rgb(SUBTLE_TEXT))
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
            .border_color(rgb(ACCENT)),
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
fn footer(status: Option<(String, bool)>, width: f32, height: f32) -> Div {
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
    .bg(rgb(PANEL))
    .border_t_1()
    .border_color(rgb(GRID))
    .text_color(rgb(SUBTLE_TEXT));
    match status {
        Some((message, error)) => bar
            .text_color(rgb(if error { ERROR } else { SOFT_TEXT }))
            .child(div().truncate().child(message)),
        None => bar.children(KEYS.map(|(key, action)| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .child(key_cap(key))
                .child(action)
        })),
    }
}

impl Render for Pathos {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self
            .controller
            .saved
            .title(self.controller.editor.document());
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        let width = f32::from(window.viewport_size().width);
        let height = f32::from(window.viewport_size().height);
        self.controller.editor.resize(width, height);
        let status = self
            .controller
            .status(self.output.as_ref().err().map(String::as_str));
        if let Ok(output) = &self.output {
            let now = clock();
            let elapsed = self.metered.map_or(Duration::ZERO, |then| now - then);
            self.metered = Some(now);
            self.meter.update(output.transport().take_peaks(), elapsed);
            // Keep drawing until the meter has fallen back after playback.
            if !self.meter.is_empty() {
                window.request_animation_frame();
            }
        }
        let now = self.now();
        self.controller.watch_live(now);
        // Keep drawing while a track says LATE or a plugin waits to start
        // again, which the panel counts down.
        if self.controller.live_changes() {
            window.request_animation_frame();
        }
        let project = self.controller.editor.history().present();
        let selected = self.controller.editor.selected();
        let (tick, frame, playhead) = match &self.output {
            Ok(output) => {
                output.collect();
                let transport = output.transport();
                if transport.is_playing() {
                    window.request_animation_frame();
                }
                let frame = transport.position();
                let tick = layout::tick_at(project, output.sample_rate(), frame);
                let x = layout::playhead_x(project, output.sample_rate(), frame);
                (tick, frame, Some(x))
            }
            Err(_) => (0, 0, None),
        };
        let top_bar = self.top_bar(width, tick, frame, cx);
        let pending = self
            .controller
            .proposals
            .pending(self.controller.editor.document());
        let shown = self
            .controller
            .proposals
            .shown(self.controller.editor.document())
            .cloned();
        let anchor = shown.as_ref().and_then(|proposal| proposal.anchor);
        let proposal = shown.map(|proposal| agent::proposal_card(&proposal, pending, width, cx));
        let project = self.controller.editor.history().present();
        let view = self.controller.editor.view();
        let panel = self.controller.panel().map(|panel| {
            let rect = layout::plugin_panel_rect(&view);
            let format = self.live_format();
            plugin_panel::plugin_panel(panel, &self.controller, &format, rect, cx)
        });
        let shown = layout::lanes_rect(&view, selected.is_some());

        div()
            .size_full()
            .relative()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .text_xs()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let modifiers = &event.keystroke.modifiers;
                let Some(action) = this.controller.route_key(
                    event.keystroke.key.as_str(),
                    modifiers.secondary(),
                    modifiers.shift,
                    event.keystroke.key_char.as_deref(),
                ) else {
                    return;
                };
                match action {
                    Action::ApplyProposal => this.apply_proposal(cx),
                    Action::DismissProposal => this.dismiss_proposal(cx),
                    Action::Save { choose } => {
                        this.save(choose, cx).detach();
                        cx.notify();
                    }
                    Action::Open => {
                        this.open(cx);
                        cx.notify();
                    }
                    Action::PlayOrStop => this.play_or_stop(cx),
                    Action::Rewind => this.rewind(cx),
                    Action::ToggleLoop => this.toggle_loop(cx),
                    Action::ToggleMetronome => this.toggle_metronome(cx),
                    Action::CancelSlide => {
                        // Taking a value back can start the plugin again.
                        this.controller.cancel_slide();
                        this.changed(false, cx);
                    }
                    Action::ClosePanel => {
                        this.controller.close_panel();
                        cx.notify();
                    }
                    Action::Filter(typed) => {
                        this.controller.filter(Some(typed));
                        cx.notify();
                    }
                    Action::ShortenFilter => {
                        this.controller.filter(None);
                        cx.notify();
                    }
                    Action::Editor(key) => this.handle(Input::Key(key), cx),
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                    this.handle(
                        Input::Down {
                            x,
                            y,
                            clicks: event.click_count,
                        },
                        cx,
                    );
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                if this.controller.sliding() {
                    if this.controller.slide_to(x) {
                        this.changed(false, cx);
                    }
                } else if this.controller.editor.pending().is_some() {
                    this.handle(Input::Move { x, y }, cx);
                } else {
                    this.controller.editor.handle(Input::Move { x, y });
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    if this.controller.sliding() {
                        let changed = this.controller.end_slide();
                        this.changed(changed, cx);
                        return;
                    }
                    let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                    this.handle(Input::Up { x, y }, cx);
                }),
            )
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                // A line of a wheel is a third of a lane, so a notch of three
                // lines scrolls one lane.
                let delta = event.delta.pixel_delta(px(LANE_HEIGHT / 3.0));
                if this.controller.editor.scroll(x, y, -f32::from(delta.y)) {
                    cx.notify();
                }
            }))
            .children(top_bar)
            .children(ruler(
                project,
                self.controller.looping.as_ref(),
                playhead,
                width,
            ))
            .child(scrolled(
                shown,
                view.scroll,
                lanes(&self.controller, width)
                    .into_iter()
                    .chain(
                        project
                            .clips()
                            .iter()
                            .map(|clip| clip_view(project, clip, Some(clip.id) == selected)),
                    )
                    .chain(
                        self.controller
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
            .children(selected.map(|id| piano_roll(project, id, width, height)))
            .children(panel)
            .children(proposal)
            .child(footer(status, width, height))
    }
}

/// The color of `track`, `alpha` of 255 opaque.
fn track_color(track: u64, alpha: u8) -> Rgba {
    let color = TRACK_COLORS[(track % TRACK_COLORS.len() as u64) as usize];
    rgba(color << 8 | u32::from(alpha))
}

/// The track headers, the lanes and a line on every beat, stronger on a bar.
/// A control beside the name of each track says whether its plugin is frozen.
/// It stands out when the track would be heard but is silent, since its
/// plugin is not (ADR 41).
fn lanes(controller: &Controller, width: f32) -> Vec<Div> {
    let editor = &controller.editor;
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
            .bg(rgb(PANEL))
            .border_b_1()
            .border_color(rgb(GRID)),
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
                .rounded(px(4.0))
                .border_1()
                .border_color(rgb(CONTROL_BORDER))
                .bg(rgb(CONTROL))
                .text_size(px(10.0))
                .text_color(rgb(if unfrozen.contains(&track) {
                    MUTED
                } else {
                    SUBTLE_TEXT
                }))
                .child(controller.plugin_label(track)),
        );
        let button = |rect, label: &'static str, on: bool, color: u32| {
            let button = at(rect)
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .border_1()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(label);
            if on {
                button
                    .bg(rgb(color))
                    .border_color(rgb(color))
                    .text_color(rgb(BACKGROUND))
            } else {
                button.bg(rgb(CONTROL)).border_color(rgb(CONTROL_BORDER))
            }
        };
        elements.push(button(layout::mute_rect(track), "M", settings.muted, MUTED));
        elements.push(button(layout::solo_rect(track), "S", settings.solo, SOLOED));
        elements.extend(pan_view(track, editor.pan(track)));
        elements.extend(fader_view(track, editor.volume(Fader::Track(track))));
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
fn pan_view(track: u64, pan: u8) -> [Div; 4] {
    let rect = layout::pan_rect(track);
    let bar = Rect {
        y: rect.y + 4.0,
        height: 4.0,
        ..rect
    };
    let center = bar.x + bar.width / 2.0;
    let offset = (f32::from(pan) - f32::from(CENTER_PAN)) / f32::from(CENTER_PAN) * bar.width / 2.0;
    [
        at(bar).rounded(px(2.0)).bg(rgb(GRID)),
        at(Rect {
            x: center,
            y: bar.y - 2.0,
            width: 1.0,
            height: 8.0,
        })
        .bg(rgb(SUBTLE_TEXT)),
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
        .font_family(MONO)
        .text_size(px(10.0))
        .text_color(rgb(SUBTLE_TEXT))
        .child(editor::pan_label(pan)),
    ]
}

/// The volume of `track`: a fader on the meter's scale (ADR 25) and its level
/// in decibels.
fn fader_view(track: u64, volume: u16) -> [Div; 4] {
    const VALUE_WIDTH: f32 = 56.0;
    let rect = layout::volume_rect(track);
    let groove = Rect {
        y: rect.y + rect.height / 2.0 - 2.0,
        width: rect.width - VALUE_WIDTH - 8.0,
        height: 4.0,
        ..rect
    };
    let position = groove.width * meter::fraction(f32::from(volume) / f32::from(UNITY_VOLUME));
    [
        at(groove).rounded(px(2.0)).bg(rgb(GRID)),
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
        .bg(rgb(TEXT)),
        at(Rect {
            x: rect.x + rect.width - VALUE_WIDTH,
            width: VALUE_WIDTH,
            ..rect
        })
        .flex()
        .items_center()
        .justify_end()
        .font_family(MONO)
        .text_size(px(11.0))
        .child(editor::volume_label(volume)),
    ]
}

/// A clip in the color of its track, fainter when the track is muted, with a
/// strip naming its bar and its notes drawn small below it.
fn clip_view(project: &Project, clip: &Clip, selected: bool) -> Div {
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
            .text_color(rgb(if muted { SUBTLE_TEXT } else { TEXT }))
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

/// The height of the strip at the top of a clip.
const CLIP_STRIP: f32 = 16.0;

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
fn piano_roll(project: &Project, id: u64, width: f32, height: f32) -> Div {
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
        .bg(rgb(PANEL))
        .border_t_1()
        .border_color(rgb(GRID)),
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
            .font_family(MONO)
            .text_size(px(10.0))
            .text_color(rgb(SUBTLE_TEXT))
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
            row.border_b_1().border_color(rgb(GRID))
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
                .border_color(rgb(if matches!(pitch % 12, 0 | 5) {
                    SUBTLE_TEXT
                } else {
                    WHITE_KEY_LINE
                }))
                .font_family(MONO)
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

/// The time of a frame. Only the window reads the clock, and passes the
/// elapsed time to the meter (clippy.toml).
#[expect(
    clippy::disallowed_methods,
    reason = "the window is where the clock is read"
)]
fn clock() -> Instant {
    Instant::now()
}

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

fn main() {
    Application::new().run(|cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf")),
                Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf")),
            ])
            .expect("gpui rejected the bundled JetBrains Mono");
        let bounds = Bounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx);
        let (min_width, min_height) = layout::min_window_size();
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
            |window, cx| {
                cx.new(|cx| {
                    let focus = cx.focus_handle();
                    focus.focus(window);
                    let this = cx.entity().downgrade();
                    window.on_window_should_close(cx, move |window, cx| {
                        this.update(cx, |this: &mut Pathos, cx| this.may_close(window, cx))
                            .unwrap_or(true)
                    });
                    let output = Output::open().map_err(|error| error.to_string());
                    if let Err(error) = &output {
                        eprintln!("no audio output: {error}");
                    }
                    let search = plugin_search();
                    let host = search.as_ref().map(|search| search.program.clone());
                    let (live_news, news) = mpsc::unbounded();
                    Pathos::hear_live(news, cx);
                    let mut pathos = Pathos {
                        controller: Controller::default(),
                        focus,
                        output,
                        title: String::new(),
                        asking_to_close: false,
                        meter: Meter::default(),
                        metered: None,
                        host: host.map_err(Clone::clone),
                        live_news,
                        opened: clock(),
                        retry: None,
                    };
                    pathos.controller.search_plugins_with(search);
                    let socket = socket_path();
                    match Listener::bind(&socket) {
                        Ok(listener) => Pathos::listen(listener, cx),
                        Err(error) => {
                            eprintln!("agents cannot connect at {}: {error}", socket.display())
                        }
                    }
                    // A file named on the command line is opened, or created
                    // by the first save if it does not exist yet.
                    if let Some(path) = std::env::args_os().nth(1).map(PathBuf::from)
                        && pathos.controller.open_cli_path(path)
                    {
                        pathos.reset_transport_and_publish();
                    }
                    pathos
                })
            },
        );
        if let Err(error) = opened {
            eprintln!("pathos cannot open its window: {error}");
            cx.quit();
            return;
        }
        cx.activate(true);
    });
}
