//! Pure Elm Architecture (`silon_core::Feature`) for the pathos window.
//!
//! This crate has no dependency on `gpui`, `tokio`, audio devices, filesystems,
//! or plugin host processes. Every user gesture, keystroke, and runtime event
//! flows through [`PathosWindow::update`], producing deterministic state
//! transitions and serializable [`WindowEffect`]s that the application crate
//! carries out.

pub mod editor;
pub mod layout;
pub mod meter;
pub mod readout;
pub mod routing;
pub mod saved;
pub mod view_model;

#[cfg(test)]
mod invariants;

use std::ops::Range;
use std::path::PathBuf;

use pathos_core::{
    Command as CoreCommand, Edit, PluginFormat, PluginIdentifier, ProjectFile, Tick,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use silon_core::{Command, Feature};

use editor::{Editor, Input, Slide};
use layout::Hit;
use meter::Meter;
use routing::{KeyAction, panel_key, route_key};
use saved::{EXTENSION, SavedState};
use view_model::{
    AudioSnapshot, Notice, ParameterView, PluginPanel, PluginsSnapshot, ProposalView, RuntimeSync,
};

/// The Silon [`Feature`] representing the pathos window.
pub struct PathosWindow;

/// Pure, serializable state of the pathos window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub editor: Editor,
    pub saved: SavedState,
    pub notice: Option<Notice>,
    /// The ticks that playback repeats, if any (ADR 22).
    pub looping: Option<Range<Tick>>,
    /// Whether playback clicks on every beat (ADR 23).
    pub metronome: bool,
    /// The plugin panel that was opened. Its track can be gone after an undo.
    pub panel: Option<PluginPanel>,
    /// Active drag of a live plugin's parameter slider in the panel.
    pub slide: Option<(Slide, Option<f64>)>,
    /// Peak meter levels and peak holds (ADR 25, ADR 30).
    pub meter: Meter,
    /// Snapshot of audio output state synced from the runner.
    pub audio: AudioSnapshot,
    /// Why the last playback snapshot could not be built.
    pub unplayable: Option<String>,
    /// Whether the close confirmation dialog is currently open.
    pub asking_to_close: bool,
    /// Whether a save in progress should close the window when it succeeds.
    pub closing_after_save: bool,
    /// Active save-wait subscription generation while waiting for live plugin captures.
    pub saving_live: Option<u64>,
    next_save_generation: u64,
    /// Oldest pending agent proposal shown in the window (ADR 35, ADR 36).
    pub proposal: Option<ProposalView>,
    /// Snapshot of plugin jobs, catalog, and live runs synced from the runner.
    pub plugins: PluginsSnapshot,
}

impl WindowState {
    /// Creates initial window state with the outcome of opening the audio device.
    pub fn with_audio(audio_error: Option<String>, sample_rate: Option<u32>) -> Self {
        Self {
            audio: AudioSnapshot {
                error: audio_error,
                sample_rate,
                playing: false,
                frame: 0,
            },
            ..Self::default()
        }
    }

    /// The open plugin panel, if its track still exists in the project.
    pub fn panel(&self) -> Option<&PluginPanel> {
        let tracks = self.editor.history().present().track_count();
        self.panel.as_ref().filter(|panel| panel.track < tracks)
    }

    /// Whether the window has unsaved edits or unkept live plugin changes.
    pub fn needs_close_confirmation(&self) -> bool {
        self.saved.modified(self.editor.document()) || self.plugins.has_unsaved_live
    }

    /// The file name shown in the top bar and close prompt.
    pub fn document_name(&self) -> String {
        self.saved.document_name()
    }

    /// The window title, marked when there are unsaved changes.
    pub fn title(&self) -> String {
        self.saved.title(self.editor.document())
    }

    /// Whether playback, meter decay, or live-plugin status needs periodic frames.
    pub fn needs_animation(&self) -> bool {
        self.audio.playing || !self.meter.is_empty() || self.plugins.live_animating
    }

    /// The status line for the footer: `(message, is_error)`, or `None` when
    /// nothing overrides the key legend.
    pub fn status(&self) -> Option<(String, bool)> {
        if let Some(error) = self.editor.rejected() {
            return Some((error.to_string(), true));
        }
        match (&self.notice, &self.unplayable, self.audio.error.as_deref()) {
            (Some(Notice::Failed(error)), _, _) | (_, Some(error), _) => {
                Some((error.clone(), true))
            }
            (Some(Notice::Frozen(message)), None, _) => Some((message.clone(), false)),
            (Some(Notice::Saved(path)), None, _) => {
                Some((format!("Saved {}", path.display()), false))
            }
            (None, None, Some(error)) => Some((format!("No audio output: {error}"), true)),
            (None, None, None) => None,
        }
    }

    /// What the header of `track` says about its plugin.
    pub fn plugin_label(&self, track: u64) -> String {
        if let Some(label) = self.plugins.track_labels.get(track as usize) {
            return label.clone();
        }
        let plugin = self.editor.history().present().plugin(track);
        match plugin.map(|plugin| plugin.freeze) {
            None => "PLUGIN".into(),
            Some(None) => "NOT FROZEN".into(),
            Some(Some(_)) => "FROZEN".into(),
        }
    }

    /// Parameters of the live plugin on the panel's track, with any active
    /// slider drag value overlaid.
    pub fn parameters(&self) -> Option<Result<Vec<ParameterView>, String>> {
        let track = self.panel()?.track;
        let listed = self.plugins.live_track.as_ref()?.parameters.as_ref()?;
        match listed {
            Err(reason) => Some(Err(reason.clone())),
            Ok(listed) => Some(Ok(listed
                .iter()
                .map(|parameter| {
                    let dragged = self.slide.and_then(|(slide, reached)| {
                        let same = (slide.track, slide.id) == (track, parameter.id);
                        reached.filter(|_| same)
                    });
                    ParameterView {
                        value: dragged.unwrap_or(parameter.value),
                        ..parameter.clone()
                    }
                })
                .collect())),
        }
    }

    fn route_key(
        &self,
        key: &str,
        secondary: bool,
        shift: bool,
        typed: Option<&str>,
    ) -> Option<KeyAction> {
        if self.slide.is_some() && key == "escape" {
            return Some(KeyAction::CancelSlide);
        }
        let has_proposal = self.proposal.is_some();
        let of_proposal = has_proposal && matches!(key, "enter" | "escape");
        if self.panel().is_some() && !secondary && !of_proposal {
            return panel_key(key, typed);
        }
        route_key(key, secondary, shift, has_proposal)
    }

    fn may_open(&mut self) -> bool {
        if self.needs_close_confirmation()
            || self.closing_after_save
            || self.asking_to_close
            || self.saving_live.is_some()
        {
            self.notice = Some(Notice::Failed(
                "there are unsaved changes or a save in progress; save them first".into(),
            ));
            false
        } else {
            true
        }
    }

    fn start_save(&mut self, choose: bool) -> Command<WindowEffect> {
        if let (Some(path), false) = (self.saved.path(), choose) {
            return Command::perform(WindowEffect::SaveTo(path.to_path_buf()));
        }
        Command::perform(WindowEffect::PromptSavePath {
            suggested_name: format!("untitled.{EXTENSION}"),
        })
    }

    fn apply_editor_input(&mut self, input: Input) -> Command<WindowEffect> {
        let mut effects = Vec::new();
        if let Input::Down { x, y, .. } = input
            && let Hit::Plugin { track } = self.editor.hit(x, y)
        {
            let panel = PluginPanel {
                track,
                filter: String::new(),
            };
            self.panel = Some(panel.clone());
            effects.push(Command::perform(WindowEffect::SyncPanel {
                panel: Some(panel),
            }));
        }
        let before_pending = self.editor.pending();
        if let Some(edit) = self.editor.handle_edit(input) {
            self.notice = None;
            effects.push(Command::perform(WindowEffect::ProjectEdited {
                edit: edit.to_string(),
            }));
        } else {
            let after_pending = self.editor.pending();
            if after_pending != before_pending {
                effects.push(Command::perform(WindowEffect::PreviewAudio {
                    command: after_pending.map(|cmd| Edit::Apply(cmd).to_string()),
                }));
            }
        }
        Command::batch(effects)
    }

    fn apply_panel_command(&mut self, command: CoreCommand) -> Command<WindowEffect> {
        let edit = Edit::Apply(command);
        if self.editor.edit(edit) {
            self.notice = None;
            Command::perform(WindowEffect::ProjectEdited {
                edit: edit.to_string(),
            })
        } else {
            Command::none()
        }
    }

    fn apply_runtime_sync(&mut self, sync: RuntimeSync) -> Command<WindowEffect> {
        if let Some(trace) = sync.replaced_document
            && let Ok(file) = ProjectFile::parse(&trace)
            && let Ok(document) = file.replay()
        {
            self.editor.replace_document(document);
            self.slide = None;
        }
        for line in sync.applied_edits {
            if let Ok(edit) = line.parse::<Edit>() {
                let changed = if sync.preserve_view {
                    self.editor.edit_preserving_view(edit)
                } else {
                    self.editor.edit(edit)
                };
                if changed {
                    self.notice = None;
                }
            }
        }
        if let Some(saved) = sync.saved {
            self.saved = saved;
        }
        if let Some(notice) = sync.notice {
            self.notice = notice;
        }
        self.unplayable = sync.unplayable;
        if sync.clear_looping {
            self.looping = None;
        }
        if sync.clear_panel {
            self.panel = None;
        }
        self.proposal = sync.proposal;
        self.plugins = sync.plugins;
        self.audio = sync.audio;

        if sync.saving_live {
            if self.saving_live.is_none() {
                self.next_save_generation = self.next_save_generation.wrapping_add(1);
                self.saving_live = Some(self.next_save_generation);
            }
        } else {
            self.saving_live = None;
        }

        if self.closing_after_save
            && !sync.saving_live
            && (sync.save_completed || sync.save_failed)
        {
            self.closing_after_save = false;
            if sync.save_completed && !sync.save_failed && !self.needs_close_confirmation() {
                return Command::perform(WindowEffect::CloseWindow);
            }
        }
        Command::none()
    }
}

/// The user's answer to the unsaved-changes prompt on window close.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CloseChoice {
    Save,
    Discard,
    Cancel,
}

/// Every user interaction and async completion handled by [`PathosWindow`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum WindowAction {
    KeyDown {
        key: String,
        secondary: bool,
        shift: bool,
        typed: Option<String>,
    },
    MouseDown {
        x: f32,
        y: f32,
        clicks: usize,
    },
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseUp {
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        delta_y: f32,
    },
    Resized {
        width: f32,
        height: f32,
    },
    PlayOrStop,
    Rewind,
    ToggleLoop,
    ToggleMetronome,
    ApplyProposal,
    DismissProposal,
    Save {
        choose: bool,
    },
    SavePathChosen(Option<PathBuf>),
    SavePromptFailed(String),
    Open,
    OpenPathChosen(Option<PathBuf>),
    OpenPromptFailed(String),
    OpenCliPath(PathBuf),
    CloseRequested,
    CloseChoice(CloseChoice),
    ClosePanel,
    ScanPlugins,
    CancelJob,
    Freeze,
    UseProjectSettings,
    ChoosePlugin {
        format: String,
        identifier: String,
    },
    RemovePlugin,
    LoadPlugin,
    LoadAllPlugins,
    UnloadPlugin,
    KeepSettings,
    OpenPluginWindow,
    ClosePluginWindow,
    BeginSlide {
        id: u32,
        x: f32,
    },
    AgentCallArrived {
        id: u64,
    },
    LiveNewsArrived,
    JobNewsArrived,
    JobThreadEnded {
        number: u64,
    },
    LivePollDue,
    /// Legacy uncorrelated timer actions remain readable in recorded histories.
    SaveWaitTick,
    SaveWaitTimeout,
    SaveWaitTickFor {
        generation: u64,
    },
    SaveWaitTimeoutFor {
        generation: u64,
    },
    FrameTick,
    FrameSynced {
        frame: u64,
        playing: bool,
        meter: Meter,
        live_animating: bool,
    },
    RuntimeSynced(Box<RuntimeSync>),
}

/// Pure, serializable side effects emitted by [`PathosWindow::update`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum WindowEffect {
    ProjectEdited {
        edit: String,
    },
    PreviewAudio {
        command: Option<String>,
    },
    SetPlaybackOptions {
        looping: Option<(Tick, Tick)>,
        metronome: bool,
    },
    SyncPanel {
        panel: Option<PluginPanel>,
    },
    PlayOrStop,
    Rewind,
    PromptSavePath {
        suggested_name: String,
    },
    SaveTo(PathBuf),
    CheckSaveWait,
    FinishSave,
    PromptOpenPath,
    OpenPath(PathBuf),
    OpenCliPath(PathBuf),
    PromptClose {
        name: String,
    },
    CloseWindow,
    /// Close despite unsaved changes, authorized by the active close prompt.
    DiscardAndClose,
    ApplyProposal,
    DismissProposal,
    AnswerAgentCall {
        id: u64,
    },
    ScanPlugins,
    CancelJob,
    Freeze,
    UseProjectSettings,
    LoadPlugin,
    LoadAllPlugins,
    UnloadPlugin,
    KeepSettings,
    OpenPluginWindow,
    ClosePluginWindow,
    PreviewPluginParameter {
        track: u64,
        id: u32,
        value: f64,
    },
    EndSlide {
        track: u64,
        id: u32,
        value: Option<f64>,
    },
    CancelSlide {
        track: u64,
    },
    DrainLiveNews,
    DrainJobNews,
    FinishJob {
        number: u64,
    },
    PollLive,
    PollFrame,
}

/// Long-lived streams managed declaratively by [`PathosWindow::subscriptions`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WindowSubscription {
    /// Local Unix socket for AI agent requests (ADR 35).
    AgentSocket,
    /// News arriving from live plugin host threads (ADR 41).
    LivePlugins,
    /// News arriving from plugin scan / freeze worker threads (ADR 41).
    PluginJobs,
    /// Periodic 60 fps frame tick while playback, meter decay, or live status animates.
    AnimationFrame,
    /// Scheduled retry or capture poll for live plugins at monotonic millisecond `at_ms`.
    LivePoll { at_ms: u64 },
    /// Waiting for live plugin captures to finish a save (up to 12 seconds).
    SaveWait { generation: u64 },
}

impl Feature for PathosWindow {
    type State = WindowState;
    type Action = WindowAction;
    type Effect = WindowEffect;
    type Subscription = WindowSubscription;

    fn update(state: &mut Self::State, action: Self::Action) -> Command<Self::Effect> {
        match action {
            WindowAction::KeyDown {
                key,
                secondary,
                shift,
                typed,
            } => {
                let Some(mapped) = state.route_key(&key, secondary, shift, typed.as_deref()) else {
                    return Command::none();
                };
                match mapped {
                    KeyAction::ApplyProposal => Command::perform(WindowEffect::ApplyProposal),
                    KeyAction::DismissProposal => Command::perform(WindowEffect::DismissProposal),
                    KeyAction::Save { choose } => {
                        Self::update(state, WindowAction::Save { choose })
                    }
                    KeyAction::Open => Self::update(state, WindowAction::Open),
                    KeyAction::PlayOrStop => Command::perform(WindowEffect::PlayOrStop),
                    KeyAction::Rewind => Command::perform(WindowEffect::Rewind),
                    KeyAction::ToggleLoop => Self::update(state, WindowAction::ToggleLoop),
                    KeyAction::ToggleMetronome => {
                        Self::update(state, WindowAction::ToggleMetronome)
                    }
                    KeyAction::CancelSlide => {
                        if let Some((slide, _)) = state.slide.take() {
                            Command::perform(WindowEffect::CancelSlide { track: slide.track })
                        } else {
                            Command::none()
                        }
                    }
                    KeyAction::ClosePanel => Self::update(state, WindowAction::ClosePanel),
                    KeyAction::Filter(ch) => {
                        if let Some(panel) = &mut state.panel {
                            panel.filter.push(ch);
                            let panel = Some(panel.clone());
                            Command::perform(WindowEffect::SyncPanel { panel })
                        } else {
                            Command::none()
                        }
                    }
                    KeyAction::ShortenFilter => {
                        if let Some(panel) = &mut state.panel {
                            panel.filter.pop();
                            let panel = Some(panel.clone());
                            Command::perform(WindowEffect::SyncPanel { panel })
                        } else {
                            Command::none()
                        }
                    }
                    KeyAction::Editor(key) => state.apply_editor_input(Input::Key(key)),
                }
            }
            WindowAction::MouseDown { x, y, clicks } => {
                state.apply_editor_input(Input::Down { x, y, clicks })
            }
            WindowAction::MouseMove { x, y } => {
                if let Some((slide, reached)) = &mut state.slide {
                    let value = slide.value_at(x);
                    if *reached == Some(value) {
                        return Command::none();
                    }
                    *reached = Some(value);
                    return Command::perform(WindowEffect::PreviewPluginParameter {
                        track: slide.track,
                        id: slide.id,
                        value,
                    });
                }
                state.apply_editor_input(Input::Move { x, y })
            }
            WindowAction::MouseUp { x, y } => {
                if let Some((slide, reached)) = state.slide.take() {
                    return Command::perform(WindowEffect::EndSlide {
                        track: slide.track,
                        id: slide.id,
                        value: reached,
                    });
                }
                state.apply_editor_input(Input::Up { x, y })
            }
            WindowAction::Scroll { x, y, delta_y } => {
                state.editor.scroll(x, y, delta_y);
                Command::none()
            }
            WindowAction::Resized { width, height } => {
                state.editor.resize(width, height);
                Command::none()
            }
            WindowAction::PlayOrStop => Command::perform(WindowEffect::PlayOrStop),
            WindowAction::Rewind => Command::perform(WindowEffect::Rewind),
            WindowAction::ToggleLoop => {
                state.looping = match state.looping {
                    Some(_) => None,
                    None => editor::loop_range(
                        state.editor.history().present(),
                        state.editor.selected(),
                    ),
                };
                Command::perform(WindowEffect::SetPlaybackOptions {
                    looping: state.looping.as_ref().map(|r| (r.start, r.end)),
                    metronome: state.metronome,
                })
            }
            WindowAction::ToggleMetronome => {
                state.metronome = !state.metronome;
                Command::perform(WindowEffect::SetPlaybackOptions {
                    looping: state.looping.as_ref().map(|r| (r.start, r.end)),
                    metronome: state.metronome,
                })
            }
            WindowAction::ApplyProposal => Command::perform(WindowEffect::ApplyProposal),
            WindowAction::DismissProposal => Command::perform(WindowEffect::DismissProposal),
            WindowAction::Save { choose } => {
                if state.closing_after_save || state.asking_to_close || state.saving_live.is_some()
                {
                    Command::none()
                } else {
                    state.start_save(choose)
                }
            }
            WindowAction::SavePathChosen(Some(path)) => {
                Command::perform(WindowEffect::SaveTo(path))
            }
            WindowAction::SavePathChosen(None) => {
                state.closing_after_save = false;
                Command::none()
            }
            WindowAction::SavePromptFailed(error) => {
                state.closing_after_save = false;
                state.notice = Some(Notice::Failed(format!("cannot ask for a file: {error}")));
                Command::none()
            }
            WindowAction::Open => {
                if state.may_open() {
                    Command::perform(WindowEffect::PromptOpenPath)
                } else {
                    Command::none()
                }
            }
            WindowAction::OpenPathChosen(Some(path)) => {
                if state.may_open() {
                    Command::perform(WindowEffect::OpenPath(path))
                } else {
                    Command::none()
                }
            }
            WindowAction::OpenPathChosen(None) => Command::none(),
            WindowAction::OpenPromptFailed(error) => {
                state.notice = Some(Notice::Failed(format!("cannot ask for a file: {error}")));
                Command::none()
            }
            WindowAction::OpenCliPath(path) => {
                if state.may_open() {
                    Command::perform(WindowEffect::OpenCliPath(path))
                } else {
                    Command::none()
                }
            }
            WindowAction::CloseRequested => {
                if state.asking_to_close || state.closing_after_save || state.saving_live.is_some()
                {
                    return Command::none();
                }
                if !state.needs_close_confirmation() {
                    return Command::perform(WindowEffect::CloseWindow);
                }
                state.asking_to_close = true;
                Command::perform(WindowEffect::PromptClose {
                    name: state.document_name(),
                })
            }
            WindowAction::CloseChoice(choice) => {
                if !state.asking_to_close {
                    return Command::none();
                }
                state.asking_to_close = false;
                match choice {
                    CloseChoice::Save => {
                        state.closing_after_save = true;
                        if state.saving_live.is_some() {
                            Command::none()
                        } else {
                            state.start_save(false)
                        }
                    }
                    CloseChoice::Discard => {
                        state.closing_after_save = false;
                        Command::perform(WindowEffect::DiscardAndClose)
                    }
                    CloseChoice::Cancel => {
                        state.closing_after_save = false;
                        Command::none()
                    }
                }
            }
            WindowAction::ClosePanel => {
                state.panel = None;
                Command::perform(WindowEffect::SyncPanel { panel: None })
            }
            WindowAction::ScanPlugins => Command::perform(WindowEffect::ScanPlugins),
            WindowAction::CancelJob => Command::perform(WindowEffect::CancelJob),
            WindowAction::Freeze => Command::perform(WindowEffect::Freeze),
            WindowAction::UseProjectSettings => Command::perform(WindowEffect::UseProjectSettings),
            WindowAction::ChoosePlugin { format, identifier } => {
                let Some(track) = state.panel().map(|panel| panel.track) else {
                    return Command::none();
                };
                let (Some(format), Some(identifier)) = (
                    PluginFormat::new(&format),
                    PluginIdentifier::new(&identifier),
                ) else {
                    return Command::none();
                };
                state.apply_panel_command(CoreCommand::SetPlugin {
                    track,
                    format,
                    identifier,
                })
            }
            WindowAction::RemovePlugin => {
                let Some(track) = state.panel().map(|panel| panel.track) else {
                    return Command::none();
                };
                state.apply_panel_command(CoreCommand::RemovePlugin { track })
            }
            WindowAction::LoadPlugin => Command::perform(WindowEffect::LoadPlugin),
            WindowAction::LoadAllPlugins => Command::perform(WindowEffect::LoadAllPlugins),
            WindowAction::UnloadPlugin => Command::perform(WindowEffect::UnloadPlugin),
            WindowAction::KeepSettings => Command::perform(WindowEffect::KeepSettings),
            WindowAction::OpenPluginWindow => Command::perform(WindowEffect::OpenPluginWindow),
            WindowAction::ClosePluginWindow => Command::perform(WindowEffect::ClosePluginWindow),
            WindowAction::BeginSlide { id, x } => {
                let Some(track) = state.panel().map(|panel| panel.track) else {
                    return Command::none();
                };
                let Some(live_track) = state.plugins.live_track.as_ref() else {
                    return Command::none();
                };
                if live_track.fixed.is_some() {
                    return Command::none();
                }
                let Some(Ok(parameters)) = live_track.parameters.as_ref() else {
                    return Command::none();
                };
                let Some(parameter) = parameters.iter().find(|param| param.id == id) else {
                    return Command::none();
                };
                if parameter.read_only {
                    return Command::none();
                }
                let range = (parameter.min, parameter.max);
                state.slide =
                    Slide::new(track, parameter.id, x, parameter.value, range).map(|s| (s, None));
                Command::none()
            }
            WindowAction::AgentCallArrived { id } => {
                Command::perform(WindowEffect::AnswerAgentCall { id })
            }
            WindowAction::LiveNewsArrived => Command::perform(WindowEffect::DrainLiveNews),
            WindowAction::JobNewsArrived => Command::perform(WindowEffect::DrainJobNews),
            WindowAction::JobThreadEnded { number } => {
                Command::perform(WindowEffect::FinishJob { number })
            }
            WindowAction::LivePollDue => Command::perform(WindowEffect::PollLive),
            WindowAction::SaveWaitTick | WindowAction::SaveWaitTimeout => Command::none(),
            WindowAction::SaveWaitTickFor { generation } => {
                if state.saving_live == Some(generation) {
                    Command::perform(WindowEffect::CheckSaveWait)
                } else {
                    Command::none()
                }
            }
            WindowAction::SaveWaitTimeoutFor { generation } => {
                if state.saving_live == Some(generation) {
                    Command::perform(WindowEffect::FinishSave)
                } else {
                    Command::none()
                }
            }
            WindowAction::FrameTick => Command::perform(WindowEffect::PollFrame),
            WindowAction::FrameSynced {
                frame,
                playing,
                meter,
                live_animating,
            } => {
                state.audio.frame = frame;
                state.audio.playing = playing;
                state.meter = meter;
                state.plugins.live_animating = live_animating;
                Command::none()
            }
            WindowAction::RuntimeSynced(sync) => state.apply_runtime_sync(*sync),
        }
    }

    fn subscriptions(state: &Self::State) -> Vec<Self::Subscription> {
        let mut subs = vec![
            WindowSubscription::AgentSocket,
            WindowSubscription::LivePlugins,
            WindowSubscription::PluginJobs,
        ];
        if state.needs_animation() {
            subs.push(WindowSubscription::AnimationFrame);
        }
        if let Some(at_ms) = state.plugins.next_live_poll_ms {
            subs.push(WindowSubscription::LivePoll { at_ms });
        }
        if let Some(generation) = state.saving_live {
            subs.push(WindowSubscription::SaveWait { generation });
        }
        subs
    }

    fn coalesce_key(action: &Self::Action) -> Option<String> {
        match action {
            WindowAction::FrameSynced { .. } => Some("frame".into()),
            WindowAction::FrameTick => Some("frame_tick".into()),
            WindowAction::Resized { .. } => Some("resize".into()),
            WindowAction::MouseMove { .. } => Some("mouse_move".into()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use pathos_core::PPQ;
    use silon_core::TestHarness;

    use super::*;
    use crate::editor::SLIDER_WIDTH;
    use crate::view_model::{LiveStatusView, LiveTrackView};

    fn key(name: &str) -> WindowAction {
        WindowAction::KeyDown {
            key: name.into(),
            secondary: false,
            shift: false,
            typed: (name.len() == 1).then(|| name.into()),
        }
    }

    fn secondary_key(name: &str, shift: bool) -> WindowAction {
        WindowAction::KeyDown {
            key: name.into(),
            secondary: true,
            shift,
            typed: None,
        }
    }

    #[test]
    fn adding_track_via_key_updates_document_and_emits_project_edited() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        assert_eq!(harness.state.editor.history().present().track_count(), 1);
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::ProjectEdited {
                edit: "add-track".into(),
            }]
        );
        assert!(harness.state.needs_close_confirmation());
        assert_eq!(harness.state.title(), "untitled * · pathos");
    }

    #[test]
    fn transport_and_toggle_keys_emit_expected_effects() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        harness.take_effects();

        // Double-click track 0 at beat 0 to add a 1-bar clip so loop has a range.
        let x = layout::HEADER_WIDTH + layout::BEAT_WIDTH * 0.5;
        let y = layout::lane_top(0) + layout::LANE_HEIGHT * 0.5;
        harness.send(WindowAction::MouseDown { x, y, clicks: 2 });
        harness.take_effects();

        harness.send(key("l"));
        assert_eq!(harness.state.looping, Some(0..4 * PPQ));
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::SetPlaybackOptions {
                looping: Some((0, 4 * PPQ)),
                metronome: false,
            }]
        );

        harness.send(key("k"));
        assert!(harness.state.metronome);
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::SetPlaybackOptions {
                looping: Some((0, 4 * PPQ)),
                metronome: true,
            }]
        );

        harness.send(key("space"));
        assert_eq!(harness.take_effects(), vec![WindowEffect::PlayOrStop]);

        harness.send(key("home"));
        assert_eq!(harness.take_effects(), vec![WindowEffect::Rewind]);
    }

    #[test]
    fn proposal_keys_take_priority_over_panel_and_editor() {
        let state = WindowState {
            proposal: Some(ProposalView {
                summary: "Add bass".into(),
                changes: vec!["add track".into()],
                anchor: None,
                has_commands: true,
                pending: 1,
            }),
            ..WindowState::default()
        };
        let mut harness = TestHarness::<PathosWindow>::new(state);
        harness.send(key("t"));
        let rect = layout::plugin_rect(0);
        harness.send(WindowAction::MouseDown {
            x: rect.x + 2.0,
            y: rect.y + 2.0,
            clicks: 1,
        });
        assert!(harness.state.panel().is_some());
        harness.take_effects();

        harness.send(key("enter"));
        assert_eq!(harness.take_effects(), vec![WindowEffect::ApplyProposal]);

        harness.send(key("escape"));
        assert_eq!(harness.take_effects(), vec![WindowEffect::DismissProposal]);
        assert!(harness.state.panel().is_some());
    }

    #[test]
    fn plugin_panel_captures_typing_and_escape_closes_it() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        let rect = layout::plugin_rect(0);
        harness.send(WindowAction::MouseDown {
            x: rect.x + 2.0,
            y: rect.y + 2.0,
            clicks: 1,
        });
        assert_eq!(
            harness.state.panel(),
            Some(&PluginPanel {
                track: 0,
                filter: String::new(),
            })
        );
        harness.take_effects();

        harness.send(key("s"));
        harness.send(key("y"));
        assert_eq!(harness.state.panel().unwrap().filter, "sy");
        assert_eq!(
            harness.take_effects(),
            vec![
                WindowEffect::SyncPanel {
                    panel: Some(PluginPanel {
                        track: 0,
                        filter: "s".into(),
                    }),
                },
                WindowEffect::SyncPanel {
                    panel: Some(PluginPanel {
                        track: 0,
                        filter: "sy".into(),
                    }),
                },
            ]
        );

        harness.send(WindowAction::KeyDown {
            key: "backspace".into(),
            secondary: false,
            shift: false,
            typed: None,
        });
        assert_eq!(harness.state.panel().unwrap().filter, "s");
        harness.take_effects();

        harness.send(WindowAction::KeyDown {
            key: "escape".into(),
            secondary: false,
            shift: false,
            typed: None,
        });
        assert_eq!(harness.state.panel(), None);
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::SyncPanel { panel: None }]
        );
    }

    #[test]
    fn close_confirmation_and_save_before_close_flow() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        // Clean document closes immediately.
        harness.send(WindowAction::CloseRequested);
        assert_eq!(harness.take_effects(), vec![WindowEffect::CloseWindow]);

        // Dirty document asks first, ignoring duplicate close requests.
        harness.send(key("t"));
        harness.take_effects();
        harness.send(WindowAction::CloseRequested);
        assert!(harness.state.asking_to_close);
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::PromptClose {
                name: "untitled".into(),
            }]
        );
        harness.send(WindowAction::CloseRequested);
        assert!(harness.emitted_effects.is_empty());

        // Choosing Save on an untitled document prompts for a path.
        harness.send(WindowAction::CloseChoice(CloseChoice::Save));
        assert!(!harness.state.asking_to_close);
        assert!(harness.state.closing_after_save);
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::PromptSavePath {
                suggested_name: "untitled.pathos".into(),
            }]
        );

        // Picking a path saves it; once runtime reports save completed with
        // nothing left unsaved, the window closes.
        let path = PathBuf::from("/tmp/song.pathos");
        harness.send(WindowAction::SavePathChosen(Some(path.clone())));
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::SaveTo(path.clone())]
        );

        let saved = SavedState::new(path, harness.state.editor.document());
        harness.send(WindowAction::RuntimeSynced(Box::new(RuntimeSync {
            saved: Some(saved),
            saving_live: true,
            save_completed: false,
            ..RuntimeSync::default()
        })));
        assert!(harness.emitted_effects.is_empty());
        assert!(
            harness
                .subscriptions()
                .iter()
                .any(|sub| matches!(sub, WindowSubscription::SaveWait { .. }))
        );

        harness.send(WindowAction::RuntimeSynced(Box::new(RuntimeSync {
            saving_live: false,
            save_completed: true,
            ..RuntimeSync::default()
        })));
        assert_eq!(harness.take_effects(), vec![WindowEffect::CloseWindow]);
        assert!(
            !harness
                .subscriptions()
                .iter()
                .any(|sub| matches!(sub, WindowSubscription::SaveWait { .. }))
        );
    }

    #[test]
    fn open_refuses_with_unsaved_changes_and_prompts_when_clean() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(secondary_key("o", false));
        assert_eq!(harness.take_effects(), vec![WindowEffect::PromptOpenPath]);

        harness.send(key("t"));
        harness.take_effects();
        harness.send(secondary_key("o", false));
        assert!(harness.emitted_effects.is_empty());
        assert!(matches!(harness.state.notice, Some(Notice::Failed(_))));
    }

    #[test]
    fn subscriptions_reflect_animation_and_live_poll_state() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        assert_eq!(
            harness.subscriptions(),
            vec![
                WindowSubscription::AgentSocket,
                WindowSubscription::LivePlugins,
                WindowSubscription::PluginJobs,
            ]
        );

        let mut meter = Meter::default();
        meter.update([0.5, 0.5], Duration::from_millis(16));
        harness.send(WindowAction::FrameSynced {
            frame: 480,
            playing: true,
            meter,
            live_animating: false,
        });
        assert!(
            harness
                .subscriptions()
                .contains(&WindowSubscription::AnimationFrame)
        );

        harness.send(WindowAction::RuntimeSynced(Box::new(RuntimeSync {
            plugins: PluginsSnapshot {
                next_live_poll_ms: Some(1500),
                ..PluginsSnapshot::default()
            },
            ..RuntimeSync::default()
        })));
        assert!(
            harness
                .subscriptions()
                .contains(&WindowSubscription::LivePoll { at_ms: 1500 })
        );

        harness.send(WindowAction::FrameSynced {
            frame: 480,
            playing: false,
            meter: Meter::default(),
            live_animating: false,
        });
        assert!(
            !harness
                .subscriptions()
                .contains(&WindowSubscription::AnimationFrame)
        );
    }

    #[test]
    fn parameter_slide_previews_commits_and_cancels_on_escape() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        let rect = layout::plugin_rect(0);
        harness.send(WindowAction::MouseDown {
            x: rect.x + 2.0,
            y: rect.y + 2.0,
            clicks: 1,
        });
        harness.send(WindowAction::RuntimeSynced(Box::new(RuntimeSync {
            plugins: PluginsSnapshot {
                live_track: Some(LiveTrackView {
                    status: LiveStatusView::Live,
                    fixed: None,
                    parameters: Some(Ok(vec![ParameterView {
                        id: 7,
                        name: "Cutoff".into(),
                        min: 0.0,
                        max: 1.0,
                        value: 0.25,
                        read_only: false,
                    }])),
                    ..LiveTrackView::default()
                }),
                ..PluginsSnapshot::default()
            },
            ..RuntimeSync::default()
        })));
        harness.take_effects();

        harness.send(WindowAction::BeginSlide { id: 7, x: 100.0 });
        harness.send(WindowAction::MouseMove {
            x: 100.0 + SLIDER_WIDTH / 4.0,
            y: 50.0,
        });
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::PreviewPluginParameter {
                track: 0,
                id: 7,
                value: 0.5,
            }]
        );
        let shown = harness.state.parameters().unwrap().unwrap();
        assert_eq!(shown[0].value, 0.5);

        // Escape cancels the slide instead of closing the panel.
        harness.send(WindowAction::KeyDown {
            key: "escape".into(),
            secondary: false,
            shift: false,
            typed: None,
        });
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::CancelSlide { track: 0 }]
        );
        assert!(harness.state.panel().is_some());

        // Dragging and releasing commits the reached value.
        harness.send(WindowAction::BeginSlide { id: 7, x: 100.0 });
        harness.send(WindowAction::MouseMove {
            x: 100.0 + SLIDER_WIDTH / 2.0,
            y: 50.0,
        });
        harness.take_effects();
        harness.send(WindowAction::MouseUp {
            x: 100.0 + SLIDER_WIDTH / 2.0,
            y: 50.0,
        });
        assert_eq!(
            harness.take_effects(),
            vec![WindowEffect::EndSlide {
                track: 0,
                id: 7,
                value: Some(0.75),
            }]
        );
    }

    #[test]
    fn coalesced_actions_are_idempotent_when_applied_back_to_back() {
        let mut base = WindowState::default();
        PathosWindow::update(&mut base, key("t"));
        let pairs = [
            (
                WindowAction::FrameSynced {
                    frame: 100,
                    playing: true,
                    meter: Meter::default(),
                    live_animating: true,
                },
                WindowAction::FrameSynced {
                    frame: 200,
                    playing: false,
                    meter: Meter::default(),
                    live_animating: false,
                },
            ),
            (WindowAction::FrameTick, WindowAction::FrameTick),
            (
                WindowAction::Resized {
                    width: 1000.0,
                    height: 700.0,
                },
                WindowAction::Resized {
                    width: 1400.0,
                    height: 900.0,
                },
            ),
            (
                WindowAction::MouseMove { x: 10.0, y: 20.0 },
                WindowAction::MouseMove { x: 30.0, y: 40.0 },
            ),
        ];
        for (first, second) in pairs {
            assert_eq!(
                PathosWindow::coalesce_key(&first),
                PathosWindow::coalesce_key(&second)
            );
            assert!(PathosWindow::coalesce_key(&first).is_some());
            let mut both = base.clone();
            PathosWindow::update(&mut both, first);
            PathosWindow::update(&mut both, second.clone());
            let mut only_second = base.clone();
            PathosWindow::update(&mut only_second, second);
            assert_eq!(both, only_second);
        }
    }

    fn synced(sync: RuntimeSync) -> WindowAction {
        WindowAction::RuntimeSynced(Box::new(sync))
    }

    /// The footer shows a rejected edit first, then a failure or why the
    /// project cannot play, then the outcome of a save or freeze, and then a
    /// missing audio device.
    #[test]
    fn the_status_shows_the_most_urgent_message() {
        let mut state = WindowState::with_audio(Some("busy".into()), Some(48_000));
        assert_eq!(state.audio.error.as_deref(), Some("busy"));
        assert_eq!(state.audio.sample_rate, Some(48_000));
        let no_audio = Some(("No audio output: busy".into(), true));
        assert_eq!(state.status(), no_audio);

        state.notice = Some(Notice::Saved(PathBuf::from("/song.pathos")));
        assert_eq!(state.status(), Some(("Saved /song.pathos".into(), false)));
        state.notice = Some(Notice::Frozen("Froze track 1".into()));
        assert_eq!(state.status(), Some(("Froze track 1".into(), false)));
        state.unplayable = Some("cannot play".into());
        assert_eq!(state.status(), Some(("cannot play".into(), true)));
        state.unplayable = None;
        state.notice = Some(Notice::Failed("cannot save".into()));
        assert_eq!(state.status(), Some(("cannot save".into(), true)));

        PathosWindow::update(&mut state, WindowAction::RemovePlugin);
        let remove = synced(RuntimeSync {
            applied_edits: vec!["remove-plugin 0".into()],
            notice: Some(Some(Notice::Failed("cannot save".into()))),
            ..RuntimeSync::default()
        });
        PathosWindow::update(&mut state, remove);
        let rejected = state.editor.rejected().unwrap().to_string();
        assert_eq!(state.status(), Some((rejected, true)));

        assert_eq!(WindowState::default().status(), None);
    }

    /// The header of a track names its plugin as the runner says, or else
    /// whether the project has one and whether it is frozen.
    #[test]
    fn the_plugin_label_comes_from_the_runner_or_the_project() {
        let mut state = WindowState::default();
        for line in ["add-track", "add-track", "set-plugin 1 clap a"] {
            assert!(state.editor.edit(line.parse().unwrap()));
        }
        assert_eq!(state.plugin_label(0), "PLUGIN");
        assert_eq!(state.plugin_label(1), "NOT FROZEN");
        state.plugins.track_labels = vec!["Synth".into(), "Bass".into()];
        assert_eq!(state.plugin_label(0), "Synth");
        assert_eq!(state.plugin_label(1), "Bass");
    }

    /// A panel whose track an undo removed is not shown.
    #[test]
    fn the_panel_of_a_removed_track_is_not_shown() {
        let mut state = WindowState::default();
        assert!(state.editor.edit("add-track".parse().unwrap()));
        let panel = |track| PluginPanel {
            track,
            filter: String::new(),
        };
        state.panel = Some(panel(0));
        assert_eq!(state.panel(), Some(&panel(0)));
        state.panel = Some(panel(1));
        assert_eq!(state.panel(), None);
    }

    /// Each of playback, a falling meter and a live plugin's status needs
    /// frames on its own.
    #[test]
    fn each_moving_part_needs_animation_on_its_own() {
        assert!(!WindowState::default().needs_animation());
        let mut playing = WindowState::default();
        playing.audio.playing = true;
        assert!(playing.needs_animation());
        let mut metered = WindowState::default();
        metered.meter.update([0.5, 0.5], Duration::from_millis(16));
        assert!(metered.needs_animation());
        let mut live = WindowState::default();
        live.plugins.live_animating = true;
        assert!(live.needs_animation());
    }

    /// A drag of a volume is heard before it is an edit: each move that
    /// changes it asks for a preview, and one that does not asks nothing.
    #[test]
    fn a_dragged_volume_is_previewed_while_it_changes() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        harness.take_effects();
        let rect = layout::volume_rect(0);
        let (x, y) = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let preview = |volume| WindowEffect::PreviewAudio {
            command: Some(format!("set-track-volume 0 {volume}")),
        };
        harness.send(WindowAction::MouseDown { x, y, clicks: 1 });
        assert_eq!(harness.take_effects(), vec![preview(1000)]);
        harness.send(WindowAction::MouseMove { x, y: y - 24.0 });
        assert_eq!(harness.take_effects(), vec![preview(1995)]);
        harness.send(WindowAction::MouseMove { x, y: y - 24.0 });
        assert!(harness.take_effects().is_empty());
        harness.send(WindowAction::MouseUp { x, y: y - 24.0 });
        let edited = WindowEffect::ProjectEdited {
            edit: "set-track-volume 0 1995".into(),
        };
        assert_eq!(harness.take_effects(), vec![edited]);
    }

    /// The panel sets and removes the plugin of its track as edits, and
    /// an edit that the project rejects is not one.
    #[test]
    fn the_panel_sets_and_removes_the_plugin_of_its_track() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        let choose = WindowAction::ChoosePlugin {
            format: "clap".into(),
            identifier: "a".into(),
        };
        harness.send(choose.clone());
        harness.take_effects();
        assert_eq!(harness.state.editor.document().save(), "add-track\n");

        harness.state.panel = Some(PluginPanel {
            track: 0,
            filter: String::new(),
        });
        harness.state.notice = Some(Notice::Failed("old".into()));
        harness.send(choose);
        let edited = |edit: &str| WindowEffect::ProjectEdited { edit: edit.into() };
        assert_eq!(harness.take_effects(), vec![edited("set-plugin 0 clap a")]);
        assert_eq!(harness.state.notice, None);
        harness.send(WindowAction::RemovePlugin);
        assert_eq!(harness.take_effects(), vec![edited("remove-plugin 0")]);
        harness.send(WindowAction::RemovePlugin);
        assert!(harness.take_effects().is_empty());
        let trace = "add-track\nset-plugin 0 clap a\nremove-plugin 0\n";
        assert_eq!(harness.state.editor.document().save(), trace);
    }

    /// Opening a file replaces the document that the window edits, and ends
    /// a drag of a parameter. The edits of a proposal keep the selection.
    #[test]
    fn the_runner_replaces_the_document_and_applies_edits() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        harness.take_effects();
        harness.state.editor.resize(900.0, 500.0);
        let slide = Slide::new(0, 7, 10.0, 0.5, (0.0, 1.0)).map(|slide| (slide, None));
        harness.state.slide = slide;
        harness.send(synced(RuntimeSync {
            replaced_document: Some("add-track\nadd-track\n".into()),
            ..RuntimeSync::default()
        }));
        assert!(harness.take_effects().is_empty());
        let state = &harness.state;
        assert_eq!(state.editor.history().present().track_count(), 2);
        assert_eq!(state.slide, None);
        assert_eq!(state.editor.view().width, 900.0);

        harness.state.notice = Some(Notice::Failed("old".into()));
        harness.send(synced(RuntimeSync {
            applied_edits: vec!["mute-track 1".into()],
            preserve_view: true,
            notice: None,
            ..RuntimeSync::default()
        }));
        let state = &harness.state;
        assert!(state.editor.history().present().track(1).unwrap().muted);
        assert_eq!(state.notice, None);
    }

    /// The window closes after a save only once the save has finished, and
    /// not while live plugins still capture.
    #[test]
    fn the_window_closes_after_a_save_only_when_it_is_complete() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState {
            closing_after_save: true,
            ..WindowState::default()
        });
        harness.send(synced(RuntimeSync {
            saving_live: false,
            save_completed: false,
            ..RuntimeSync::default()
        }));
        assert!(harness.take_effects().is_empty());
        assert!(harness.state.closing_after_save);
        harness.send(synced(RuntimeSync {
            saving_live: true,
            save_completed: true,
            ..RuntimeSync::default()
        }));
        assert!(harness.take_effects().is_empty());
        assert!(harness.state.closing_after_save);
        harness.send(synced(RuntimeSync {
            saving_live: false,
            save_completed: true,
            ..RuntimeSync::default()
        }));
        assert_eq!(harness.take_effects(), vec![WindowEffect::CloseWindow]);
    }

    /// Only frequent actions that overwrite each other share a history entry.
    #[test]
    fn other_actions_are_not_coalesced() {
        for action in [
            key("t"),
            WindowAction::MouseDown {
                x: 1.0,
                y: 2.0,
                clicks: 1,
            },
            WindowAction::PlayOrStop,
            WindowAction::RuntimeSynced(Box::default()),
        ] {
            assert_eq!(PathosWindow::coalesce_key(&action), None, "{action:?}");
        }
    }

    #[test]
    fn window_state_and_action_schema_serialize_cleanly() {
        let mut harness = TestHarness::<PathosWindow>::new(WindowState::default());
        harness.send(key("t"));
        let json = serde_json::to_string(&harness.state).unwrap();
        let restored: WindowState = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, harness.state);

        let schema = schemars::schema_for!(WindowAction);
        assert!(serde_json::to_value(schema).unwrap().is_object());
    }
}
