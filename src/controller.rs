//! Non-rendering window state and key routing: ties the editor, file state,
//! transport toggles and agent proposals together without depending on gpui.

use std::io;
use std::num::NonZeroU32;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pathos_agent::{ApplyError, Proposals, Request, Response};
use pathos_core::{AssetRef, Command, ContentHash, Document, Edit, PluginFormat, Project, Tick};
use pathos_folder::{FolderError, load_audio};
use pathos_live::session::{Fixed, NotLoaded, Status, Unkept};
use pathos_live::voice::Voice;
use pathos_playback::engine::Snapshot;
use pathos_playback::live::Format;
use pathos_playback::state::States;
use pathos_plugins::find::{Catalog, InstalledPlugin, PluginSearch};
use pathos_plugins::freeze::{self, FreezeEnd, FreezeProgress, Ready};
use pathos_plugins::jobs::{Job, JobKind, JobNews, Jobs, NotStarted, Outcome};
use pathos_plugins::live::{LiveNews, LiveRun, LiveStart, Parameter};
use pathos_render::{Audio, AudioCache, Score, TrackState};
#[cfg(test)]
use pathos_window::editor::{self, Input};
use pathos_window::editor::{Editor, Slide};
#[cfg(test)]
use pathos_window::layout::Hit;
use pathos_window::readout;
#[cfg(test)]
use pathos_window::routing::{KeyAction as Action, panel_key, route_key};
use pathos_window::view_model::{
    AnchorView, EditableErrorView, LiveStatusView, LiveTrackView, LiveUnkeptView, ParameterView,
    PluginChoiceView, PluginWindowView, PluginsSnapshot, ProposalView,
};
pub use pathos_window::view_model::{Notice, PluginPanel};

use crate::file::{self, Saved};
use crate::live::{Live, Window, window_title};

/// An instrument that the panel lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub plugin: InstalledPlugin,
    /// In how many files it was found. The first one is used.
    pub copies: usize,
}

/// The window's document, file, loop, metronome and agent proposal state.
#[derive(Debug, Default)]
pub struct Controller {
    pub editor: Editor,
    pub saved: Saved,
    pub notice: Option<Notice>,
    /// The ticks that playback repeats, if any (ADR 22).
    pub looping: Option<Range<Tick>>,
    /// Whether playback clicks on every beat (ADR 23).
    pub metronome: bool,
    /// What agents proposed through the socket (ADR 35).
    pub proposals: Proposals,
    /// Pending preview command from a drag running in `PathosWindow`.
    window_pending: Option<Command>,
    /// The states in which playback keeps the sound of the open document's
    /// tracks (ADR 39).
    states: States<TrackState>,
    /// The audio of the frozen tracks that playback plays.
    audio: AudioCache,
    /// The search or freeze that runs, if any (ADR 41).
    jobs: Jobs,
    /// The plugins that the user loaded to play live (ADR 41).
    live: Live,
    /// The panel that was opened. Its track can be gone after an undo.
    panel: Option<PluginPanel>,
    /// The audio of the last freeze, which its thread has loaded and
    /// converted, until the next snapshot.
    prepared: Option<(ContentHash, Arc<Audio>)>,
    /// Why the last snapshot could not be made. Playback stays stopped until
    /// one can, so that no other version of the project is heard.
    unplayable: Option<String>,
    /// The file that a save writes again once the captures of the live
    /// plugins that it asked for have ended.
    saving: Option<PathBuf>,
    /// The track that is frozen, at its playback rate, once the capture of
    /// its live plugin has ended.
    freezing: Option<(u64, Option<NonZeroU32>)>,
    /// A freeze whose plugin's changes could not be kept, which `Use
    /// project settings` freezes without them.
    unkept_freeze: Option<u64>,
    /// The job that the window starts next.
    next_job: Option<Job>,
    /// The track whose `Unload` discards changes of its plugin, once the
    /// user clicks it again.
    unloading: Option<u64>,
    /// The drag of a live plugin's parameter in the panel, and the value it
    /// has reached, once it moved.
    slide: Option<(Slide, Option<f64>)>,
    /// Whether `PathosWindow` is currently sliding a parameter slider.
    window_sliding: bool,
}

impl Controller {
    /// Routes a keystroke, whose text is `typed`. The keys of a proposal that
    /// is shown come first, and then those of an open plugin panel.
    #[cfg(test)]
    pub fn route_key(
        &mut self,
        key: &str,
        secondary: bool,
        shift: bool,
        typed: Option<&str>,
    ) -> Option<Action> {
        if self.slide.is_some() && key == "escape" {
            return Some(Action::CancelSlide);
        }
        let has_proposal = self.proposals.shown(self.editor.document()).is_some();
        let of_proposal = has_proposal && matches!(key, "enter" | "escape");
        if self.panel().is_some() && !secondary && !of_proposal {
            return panel_key(key, typed);
        }
        route_key(key, secondary, shift, has_proposal)
    }

    /// Handles an editor gesture and returns whether a new snapshot should be
    /// published.
    #[cfg(test)]
    pub fn handle(&mut self, input: Input) -> bool {
        if let Input::Down { x, y, .. } = input
            && let Hit::Plugin { track } = self.editor.hit(x, y)
        {
            self.open_panel(track);
        }
        let heard = self.editor.pending();
        if self.editor.handle(input) {
            // Only undo removes tracks, and every undo comes here. Another
            // track may take the place before the next snapshot is made.
            let tracks = self.editor.history().present().track_count();
            self.states.keep(tracks as usize);
            self.notice = None;
            self.edited();
            true
        } else {
            // A dragged volume or pan changed, or was let go without an edit.
            self.editor.pending() != heard
        }
    }

    /// Starts editing `document`, stored in `path`, from the beginning:
    /// clears loop range and notice, invalidates pending agent proposals, and
    /// gives its tracks new states, so that nothing of the tracks of the old
    /// document is heard. A freeze of the old document is cancelled, and its
    /// result is never used, even if the new document is the same.
    pub fn replace(&mut self, document: Document, path: PathBuf) {
        self.saved = Saved::new(path, &document);
        self.editor = Editor::new(document);
        self.states = States::default();
        self.looping = None;
        self.notice = None;
        self.proposals.invalidate();
        self.jobs.cancel();
        self.live.open();
        self.panel = None;
        self.prepared = None;
        self.saving = None;
        self.freezing = None;
        self.unkept_freeze = None;
        self.next_job = None;
        self.unloading = None;
        self.slide = None;
        self.window_pending = None;
        self.window_sliding = false;
    }

    /// Applies an edit already accepted by [`pathos_window::PathosWindow`] to
    /// keep playback states and live plugins in lockstep.
    pub fn apply_window_edit(&mut self, edit: Edit) -> bool {
        self.window_pending = None;
        if self.editor.edit(edit) {
            let tracks = self.editor.history().present().track_count();
            self.states.keep(tracks as usize);
            self.notice = None;
            self.edited();
            true
        } else {
            false
        }
    }

    /// Updates the pending volume/pan drag preview from [`pathos_window::PathosWindow`].
    pub fn set_window_pending(&mut self, pending: Option<Command>) {
        self.window_pending = pending;
    }

    /// Syncs the open plugin panel state from [`pathos_window::PathosWindow`].
    pub fn sync_window_panel(&mut self, panel: Option<PluginPanel>) {
        self.panel = panel;
        self.list_parameters();
    }

    /// Syncs loop and metronome toggles from [`pathos_window::PathosWindow`].
    pub fn sync_window_playback_options(&mut self, looping: Option<Range<Tick>>, metronome: bool) {
        self.looping = looping;
        self.metronome = metronome;
    }

    /// Sends a live parameter preview value while sliding in the panel.
    pub fn preview_parameter(&mut self, track: u64, id: u32, value: f64) {
        self.window_sliding = true;
        let folder = self.saved.folder();
        self.live.preview(track, id, value, folder.as_ref());
    }

    /// Commits a parameter slide that ended in [`pathos_window::PathosWindow`].
    pub fn commit_parameter(&mut self, track: u64, id: u32, value: Option<f64>) -> bool {
        self.window_sliding = false;
        let voice = Voice::of(self.editor.history().present(), track);
        let Some(value) = value else {
            self.live.cancel(track);
            return false;
        };
        let command = self.live.commit(track, (id, value), voice.as_ref());
        let changed = command.is_some_and(|command| self.editor.edit(Edit::Apply(command)));
        if changed {
            self.notice = None;
        }
        // The plugin gets the newest value if it lacks it, or the project's
        // voice if the edit was not accepted.
        self.edited();
        self.list_parameters();
        changed
    }

    /// Cancels a parameter slide after `Escape` in [`pathos_window::PathosWindow`].
    pub fn cancel_parameter_slide(&mut self, track: u64) {
        self.window_sliding = false;
        self.live.cancel(track);
        self.edited();
        self.list_parameters();
    }

    /// Trace lines of edits appended to the document since `before`.
    pub fn edits_since(&self, before: usize) -> Vec<String> {
        self.editor.document().edits()[before..]
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// Why playback cannot build a snapshot, if any.
    pub fn unplayable(&self) -> Option<&str> {
        self.unplayable.as_deref()
    }

    /// Pure serializable projection of the oldest pending agent proposal.
    pub fn proposal_view(&mut self) -> Option<ProposalView> {
        let document = self.editor.document();
        let pending = self.proposals.pending(document);
        let shown = self.proposals.shown(document)?;
        Some(ProposalView {
            summary: shown.summary.clone(),
            changes: shown.changes.clone(),
            anchor: shown.anchor.map(|anchor| AnchorView {
                track: anchor.track,
                start: anchor.start,
                end: anchor.end,
            }),
            has_commands: !shown.commands.is_empty(),
            pending,
        })
    }

    /// Pure serializable projection of plugin catalog, jobs, and live runs
    /// for [`pathos_window::WindowState`].
    pub fn plugins_snapshot(&self, format: &Result<Format, String>) -> PluginsSnapshot {
        let project = self.editor.history().present();
        let track_labels = (0..project.track_count())
            .map(|track| self.plugin_label(track))
            .collect();
        let catalog = self.jobs.catalog();
        let choices = self
            .choices()
            .into_iter()
            .map(|choice| PluginChoiceView {
                format: choice.plugin.format.to_string(),
                identifier: choice.plugin.identifier.to_string(),
                name: choice.plugin.name,
                file: choice.plugin.file,
                copies: choice.copies,
            })
            .collect();
        let scan_problems = catalog
            .map(|catalog| catalog.problems.iter().map(ToString::to_string).collect())
            .unwrap_or_default();
        let live_track = self.panel().map(|panel| {
            let track = panel.track;
            let (status, queued) = self.live_status(track);
            let (said, errors) = self.describe_live(track);
            let chosen_file = project.plugin(track).and_then(|plugin| {
                catalog
                    .and_then(|it| it.find(plugin.format, &plugin.identifier))
                    .map(|found| found.file.clone())
            });
            let parameters = self.parameters().map(|listed| {
                listed.map(|params| {
                    params
                        .into_iter()
                        .map(|parameter| ParameterView {
                            id: parameter.id,
                            name: parameter.name,
                            min: parameter.min,
                            max: parameter.max,
                            value: parameter.value,
                            read_only: parameter.read_only,
                        })
                        .collect()
                })
            });
            LiveTrackView {
                status: match status {
                    Status::Off => LiveStatusView::Off,
                    Status::Loading | Status::Restarting => LiveStatusView::Starting,
                    Status::Live => LiveStatusView::Live,
                    Status::Retry { .. } => LiveStatusView::Waiting,
                    Status::Failed => LiveStatusView::Failed,
                },
                queued,
                said,
                errors,
                cannot_load: self.cannot_load(track, format),
                window: match self.plugin_window(track) {
                    Window::Closed => PluginWindowView::Closed,
                    Window::Opening => PluginWindowView::Opening,
                    Window::Open => PluginWindowView::Open,
                    Window::Failed(reason) => PluginWindowView::Failed(reason),
                },
                unkept: self.live_unkept(track).map(|unkept| match unkept {
                    Unkept::Waiting => LiveUnkeptView::Waiting,
                    Unkept::Offered(_) => LiveUnkeptView::Offered,
                    Unkept::Checking => LiveUnkeptView::Other,
                }),
                can_freeze_without_changes: self.can_freeze_without_changes(track),
                load_all_count: self.load_all_count(),
                fixed: match self.editable(track) {
                    Ok(()) => None,
                    Err(Fixed::NotLive) => Some(EditableErrorView::NotLive),
                    Err(Fixed::CannotSave(reason)) => Some(EditableErrorView::CannotSave(reason)),
                },
                parameters,
                cannot_freeze: self.cannot_freeze(track),
                chosen_file,
                has_live_format: format.is_ok(),
            }
        });
        PluginsSnapshot {
            track_labels,
            catalog_searched: catalog.is_some(),
            choices,
            scan_problems,
            job_running: self.jobs.running().is_some(),
            job_ending: self.jobs.is_ending(),
            job_label: self.job_label(),
            live_track,
            has_unsaved_live: !self.live.modified_tracks().is_empty(),
            live_animating: self.live_changes(),
            next_live_poll_ms: self.next_live_poll().map(|duration| {
                duration
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(u128::from(u64::MAX)) as u64
            }),
        }
    }

    /// Brings the live plugins to the project after an accepted edit, an
    /// undo or a redo, before another one can come.
    fn edited(&mut self) {
        let project = self.editor.history().present();
        self.live.keep(project.track_count() as usize);
        let folder = self.saved.folder();
        let voice_of = |track| Voice::of(project, track);
        self.live.sync(voice_of, folder.as_ref());
    }

    /// Looks for plugins as `search` says from now on, or cannot for its
    /// reason. This looks for none yet.
    pub fn search_plugins_with(&mut self, search: Result<PluginSearch, String>) {
        self.jobs = Jobs::new(search);
    }

    #[cfg(test)]
    pub fn jobs(&self) -> &Jobs {
        &self.jobs
    }

    /// The panel that is open.
    pub fn panel(&self) -> Option<&PluginPanel> {
        let tracks = self.editor.history().present().track_count();
        self.panel.as_ref().filter(|panel| panel.track < tracks)
    }

    #[cfg(test)]
    fn open_panel(&mut self, track: u64) {
        let filter = String::new();
        self.panel = Some(PluginPanel { track, filter });
        self.list_parameters();
    }

    /// Asks the live plugin of the panel's track for its parameters, if it
    /// said something since it last listed them, unless the user drags one.
    fn list_parameters(&mut self) {
        if let Some(track) = self.panel().map(|panel| panel.track)
            && self.slide.is_none()
            && !self.window_sliding
        {
            self.live.list(track);
        }
    }

    /// The parameters of the live plugin of the panel's track that pass the
    /// filter of the panel, each with the value that the panel shows: the
    /// one that the user drags, else the project's, else the plugin's last
    /// one. `None` if the plugin has not listed them, or why it could not.
    pub fn parameters(&self) -> Option<Result<Vec<Parameter>, String>> {
        let panel = self.panel()?;
        let track = panel.track;
        let listed = match self.live.parameters(track)? {
            Ok(listed) => listed,
            Err(reason) => return Some(Err(reason.clone())),
        };
        let filter = panel.filter.to_lowercase();
        let project = self.editor.history().present();
        let stored: Vec<_> = project.parameters(track).collect();
        let shown = listed
            .iter()
            .filter(|it| it.name.to_lowercase().contains(&filter));
        let shown = shown.map(|parameter| {
            let dragged = self.slide.and_then(|(slide, reached)| {
                let same = (slide.track, slide.id) == (track, parameter.id);
                reached.filter(|_| same)
            });
            let stored = stored.iter().find(|it| it.id == parameter.id);
            let stored = stored.map(|it| f64::from_bits(it.value));
            Parameter {
                value: dragged.or(stored).unwrap_or(parameter.value),
                ..parameter.clone()
            }
        });
        Some(Ok(shown.collect()))
    }

    /// Whether the user can drag the values of the live plugin of `track`,
    /// or why not.
    pub fn editable(&self, track: u64) -> Result<(), Fixed> {
        self.live.editable(track)
    }

    /// Starts a drag at `x` of `parameter` of the live plugin of the panel's
    /// track, if it may be set and its range is finite. Returns whether it
    /// started.
    #[cfg(test)]
    pub fn begin_slide(&mut self, parameter: &Parameter, x: f32) -> bool {
        let Some(track) = self.panel().map(|panel| panel.track) else {
            return false;
        };
        if parameter.read_only || self.live.editable(track).is_err() {
            return false;
        }
        let range = (parameter.min, parameter.max);
        let slide = Slide::new(track, parameter.id, x, parameter.value, range);
        self.slide = slide.map(|slide| (slide, None));
        self.slide.is_some()
    }

    /// Whether the user drags a parameter of a live plugin.
    #[cfg(test)]
    pub fn sliding(&self) -> bool {
        self.slide.is_some()
    }

    /// Moves the drag to `x`, which the plugin hears. Returns whether its
    /// value changed.
    #[cfg(test)]
    pub fn slide_to(&mut self, x: f32) -> bool {
        let Some((slide, reached)) = &mut self.slide else {
            return false;
        };
        let value = slide.value_at(x);
        if *reached == Some(value) {
            return false;
        }
        *reached = Some(value);
        let (track, id) = (slide.track, slide.id);
        self.preview_parameter(track, id, value);
        true
    }

    /// Ends the drag: its value becomes one edit, unless the project has it
    /// or it did not move. Returns whether the project changed.
    #[cfg(test)]
    pub fn end_slide(&mut self) -> bool {
        let Some((slide, reached)) = self.slide.take() else {
            return false;
        };
        self.commit_parameter(slide.track, slide.id, reached)
    }

    /// Ends the drag after `Escape`: the plugin goes back to the project's
    /// voice, and the project does not change.
    #[cfg(test)]
    pub fn cancel_slide(&mut self) {
        if let Some((slide, _)) = self.slide.take() {
            self.cancel_parameter_slide(slide.track);
        }
    }

    #[cfg(test)]
    pub fn close_panel(&mut self) {
        self.panel = None;
    }

    /// Adds a character to the filter of the panel, or removes the last one.
    #[cfg(test)]
    pub fn filter(&mut self, typed: Option<char>) {
        if let Some(panel) = &mut self.panel {
            match typed {
                Some(one) => panel.filter.push(one),
                None => drop(panel.filter.pop()),
            }
        }
    }

    /// The instruments of the last scan that pass the filter of the panel.
    pub fn choices(&self) -> Vec<Choice> {
        match (self.panel(), self.jobs.catalog()) {
            (Some(panel), Some(catalog)) => choices(catalog, &panel.filter),
            _ => Vec::new(),
        }
    }

    /// Sets the plugin of the track of the panel, which starts without a
    /// state, parameters and a freeze. Returns whether the project changed.
    #[cfg(test)]
    pub fn choose(&mut self, plugin: &InstalledPlugin) -> bool {
        self.edit_panel_track(|track| Command::SetPlugin {
            track,
            format: plugin.format,
            identifier: plugin.identifier,
        })
    }

    /// Removes the plugin of the track of the panel. Returns whether the
    /// project changed.
    #[cfg(test)]
    pub fn remove_plugin(&mut self) -> bool {
        self.edit_panel_track(|track| Command::RemovePlugin { track })
    }

    #[cfg(test)]
    fn edit_panel_track(&mut self, command: impl FnOnce(u64) -> Command) -> bool {
        let Some(track) = self.panel().map(|panel| panel.track) else {
            return false;
        };
        let changed = self.editor.edit(Edit::Apply(command(track)));
        if changed {
            self.notice = None;
            self.edited();
        }
        changed
    }

    /// What the running search or freeze does.
    pub fn job_label(&self) -> Option<String> {
        let (kind, progress) = self.jobs.running()?;
        let JobKind::Freeze { track } = kind else {
            return Some("Searching for plugins".to_owned());
        };
        let step = match progress {
            None => "starting".to_owned(),
            Some(FreezeProgress::Scanning) => "searching for its plugin".to_owned(),
            Some(FreezeProgress::Loading) => "loading its plugin".to_owned(),
            Some(FreezeProgress::Rendering(percent)) => format!("{percent}%"),
            Some(FreezeProgress::Saving) => "saving".to_owned(),
            Some(FreezeProgress::Checking) => "checking".to_owned(),
        };
        Some(format!("Freezing Track {}: {step}", track + 1))
    }

    /// What the header of `track` says about its plugin, also while the track
    /// is muted.
    pub fn plugin_label(&self, track: u64) -> String {
        if let Some((JobKind::Freeze { track: frozen }, progress)) = self.jobs.running()
            && frozen == track
        {
            return freezing_label(progress);
        }
        let plugin = self.editor.history().present().plugin(track);
        let frozen = plugin.is_some_and(|plugin| plugin.freeze.is_some());
        if let Some(label) = plugin.and(self.live.label(track, frozen)) {
            return label.into();
        }
        match plugin.map(|plugin| plugin.freeze) {
            None => "PLUGIN".into(),
            Some(None) => "NOT FROZEN".into(),
            Some(Some(_)) => "FROZEN".into(),
        }
    }

    /// Why `track` cannot be frozen now, as far as the project shows.
    pub fn cannot_freeze(&self, track: u64) -> Option<String> {
        let project = self.editor.history().present();
        let checked = freeze::check(project, track, self.saved.folder().as_ref());
        checked.err().map(|error| error.to_string())
    }

    /// Makes the job that lists the installed plugins, for the window to
    /// start. If it cannot, [`status`](Self::status) says why.
    pub fn scan_plugins(&mut self) -> Option<Job> {
        let job = self.jobs.scan();
        self.begun("list the plugins", job)
    }

    /// Makes the job that freezes the track of the panel, as
    /// [`scan_plugins`](Self::scan_plugins) does. Its audio is prepared for
    /// playback at `playback_rate`.
    /// If its live plugin changed something that the project does not have,
    /// that is kept first, and the job comes from
    /// [`take_job`](Self::take_job) once it is; a freeze never freezes
    /// other settings than the project's.
    pub fn freeze(&mut self, playback_rate: Option<NonZeroU32>) -> Option<Job> {
        let track = self.panel()?.track;
        self.unkept_freeze = None;
        if self.live.modified(track) {
            let folder = self.saved.folder();
            self.live.keep_settings(track, folder.as_ref());
            if self.live.is_capturing(track) {
                self.freezing = Some((track, playback_rate));
                let keeping = format!(
                    "Keeping the changes in the plugin of Track {} before the freeze",
                    track + 1
                );
                self.notice = Some(Notice::Frozen(keeping));
            } else {
                self.refuse_freeze(track);
            }
            return None;
        }
        self.freeze_track(track, playback_rate)
    }

    fn freeze_track(&mut self, track: u64, playback_rate: Option<NonZeroU32>) -> Option<Job> {
        let folder = self.saved.folder();
        let document = self.editor.document();
        let job = self.jobs.freeze(document, track, folder, playback_rate);
        self.begun(&freeze_of(track), job)
    }

    fn begun(&mut self, what: &str, job: Result<Job, NotStarted>) -> Option<Job> {
        match job {
            Ok(job) => {
                self.notice = None;
                Some(job)
            }
            Err(error) => {
                self.fail(what, &error);
                None
            }
        }
    }

    /// Cancels the search or freeze that runs.
    pub fn cancel_job(&mut self) {
        self.jobs.cancel();
        self.load_found();
    }

    /// Takes what a job says, and returns whether a new snapshot should be
    /// published. A freeze that still fits is one edit.
    pub fn hear(&mut self, news: JobNews) -> bool {
        let folder = self.saved.folder();
        let document = self.editor.document();
        let changed = match self.jobs.hear(news, document, folder.as_ref()) {
            Outcome::Nothing | Outcome::Scanned(Ok(())) => false,
            Outcome::Scanned(Err(error)) => self.fail("list the plugins", &error),
            Outcome::Frozen { track, result } => match result {
                Ok(ready) => self.put(track, ready),
                Err(error) => self.fail(&freeze_of(track), &error),
            },
        };
        self.load_found();
        changed
    }

    /// Says that the thread of the job `number` has ended, or could not start
    /// for the reason `error`.
    pub fn job_ended(&mut self, number: u64, error: Option<io::Error>) {
        let what = match self.jobs.ended(number) {
            None => return,
            Some(JobKind::Scan) => "list the plugins".to_owned(),
            Some(JobKind::Freeze { track }) => freeze_of(track),
        };
        let stopped = || io::Error::other("it stopped unexpectedly");
        self.fail(&what, &error.unwrap_or_else(stopped));
        self.load_found();
    }

    /// Whether `track`'s plugin cannot be loaded now, and why, as far as
    /// the project and the audio device, whose blocks are `format`, show.
    pub fn cannot_load(&self, track: u64, format: &Result<Format, String>) -> Option<String> {
        let project = self.editor.history().present();
        if let Err(reason) = playable_live(project, track) {
            return Some(reason);
        }
        format.as_ref().err().cloned()
    }

    /// Starts the plugin of the panel's track after the user's click on
    /// `Load`, with blocks of `format`. The panel says why it cannot. If no
    /// search has listed the plugins, this gives that search for the window
    /// to start, and the plugin starts once the search has found it.
    pub fn load(&mut self, format: Result<Format, String>) -> Option<Job> {
        let track = self.panel()?.track;
        let what = format!("load the plugin of Track {}", track + 1);
        if let Some(reason) = self.cannot_load(track, &format) {
            self.notice = Some(Notice::Failed(format!("cannot {what}: {reason}")));
            return None;
        }
        let voice = Voice::of(self.editor.history().present(), track)?;
        let clicks = vec![self.live.click(track, &voice)];
        self.queue_loads(clicks, format.ok()?, &what)
    }

    /// Puts the user's `clicks` in the queue, after a search if none has
    /// listed the plugins yet, which this gives for the window to start.
    fn queue_loads(
        &mut self,
        clicks: Vec<pathos_live::session::Click>,
        format: Format,
        what: &str,
    ) -> Option<Job> {
        if self.jobs.catalog().is_some() {
            self.notice = None;
            self.live.queue(clicks, format);
            self.load_found();
            return None;
        }
        let job = self.jobs.scan();
        let job = self.begun(what, job)?;
        self.live.queue(clicks, format);
        Some(job)
    }

    /// Counts the late blocks of the live plugins at the window's time
    /// `now`, once a frame.
    pub fn watch_live(&mut self, now: Duration) {
        self.live.watch(now);
    }

    /// Whether the panel changes with time: a plugin that ended starts
    /// again, or a track says `LATE`.
    pub fn live_changes(&self) -> bool {
        self.live.next_poll().is_some() || self.live.shows_late()
    }

    /// How many plugins a click on `Load all` would start now.
    pub fn load_all_count(&self) -> usize {
        let project = self.editor.history().present();
        self.live.to_load_all(project).len()
    }

    /// Starts every unfrozen CLAP plugin that is not loaded, one after
    /// another, after the user's click on `Load all`, as
    /// [`load`](Self::load) does.
    pub fn load_all(&mut self, format: Result<Format, String>) -> Option<Job> {
        let what = "load the plugins";
        let format = match format {
            Ok(format) => format,
            Err(reason) => {
                self.notice = Some(Notice::Failed(format!("cannot {what}: {reason}")));
                return None;
            }
        };
        let clicks = self.live.to_load_all(self.editor.history().present());
        self.queue_loads(clicks, format, what)
    }

    /// Ends the plugin of the panel's track, after the user's click on
    /// `Unload`. If its plugin changed something that the project does not
    /// have, the first click only says so, and a second one discards it.
    /// Returns whether playback changes.
    pub fn unload(&mut self) -> bool {
        let Some(track) = self.panel().map(|panel| panel.track) else {
            return false;
        };
        if self.live.modified(track) && self.unloading != Some(track) {
            self.unloading = Some(track);
            self.notice = Some(Notice::Failed(format!(
                "the plugin of Track {} changed what the project does not have; \
                 Keep settings keeps it, Unload again discards it",
                track + 1
            )));
            return false;
        }
        self.unloading = None;
        self.live.unload(track);
        true
    }

    /// Keeps in the project what the plugin of the panel's track changed,
    /// after the user's click on `Keep settings`, also if that takes the
    /// redo away.
    pub fn keep_settings(&mut self) {
        let Some(track) = self.panel().map(|panel| panel.track) else {
            return;
        };
        let folder = self.saved.folder();
        self.live.keep_settings(track, folder.as_ref());
    }

    /// The own window of `track`'s live plugin.
    pub fn plugin_window(&self, track: u64) -> Window {
        self.live.window(track)
    }

    /// Opens the own window of the live plugin of the panel's track, after
    /// the user's click on `Open window`. Its title names the plugin as the
    /// last search found it, or by its identifier, and the track.
    pub fn open_plugin_window(&mut self) {
        let Some(track) = self.panel().map(|panel| panel.track) else {
            return;
        };
        let project = self.editor.history().present();
        let Some(plugin) = project.plugin(track) else {
            return;
        };
        let catalog = self.jobs.catalog();
        let found = catalog.and_then(|it| it.find(plugin.format, &plugin.identifier));
        let name = found.map_or_else(|| plugin.identifier.to_string(), |it| it.name.clone());
        self.live.open_window(track, window_title(&name, track));
    }

    /// Closes the own window of the plugin of the panel's track, after the
    /// user's click on `Close window`.
    pub fn close_plugin_window(&mut self) {
        if let Some(track) = self.panel().map(|panel| panel.track) {
            self.live.close_window(track);
        }
    }

    /// What the plugin of `track` changed that the project does not have,
    /// if anything.
    pub fn live_unkept(&self, track: u64) -> Option<Unkept> {
        self.live.unkept(track)
    }

    /// Whether `Use project settings` freezes `track` without the changes
    /// of its plugin, which could not be kept.
    pub fn can_freeze_without_changes(&self, track: u64) -> bool {
        self.unkept_freeze == Some(track)
    }

    /// Starts the plugin of the panel's track again with the project's
    /// settings, without what it changed, and makes the job that freezes
    /// the track, after the user's click on `Use project settings`.
    pub fn use_project_settings(&mut self, playback_rate: Option<NonZeroU32>) -> Option<Job> {
        let track = self.panel()?.track;
        self.unkept_freeze = None;
        let voice = Voice::of(self.editor.history().present(), track)?;
        let folder = self.saved.folder();
        self.live.restart(track, voice, folder.as_ref());
        self.freeze_track(track, playback_rate)
    }

    /// The job that the window starts next, such as a freeze that waited
    /// for the capture of its live plugin.
    pub fn take_job(&mut self) -> Option<Job> {
        self.next_job.take()
    }

    /// Goes on with what waited for captures of live plugins: a save, and
    /// a freeze, which does not freeze settings that the project lacks.
    fn after_captures(&mut self) {
        if self.saving.is_some() && !self.live.capturing() {
            self.finish_save();
        }
        let Some((track, rate)) = self.freezing else {
            return;
        };
        if self.live.is_capturing(track) {
            return;
        }
        self.freezing = None;
        if self.live.modified(track) {
            self.refuse_freeze(track);
        } else {
            self.next_job = self.freeze_track(track, rate);
        }
    }

    /// Says why `track` is not frozen: its plugin has changes that the
    /// project does not have.
    fn refuse_freeze(&mut self, track: u64) {
        self.unkept_freeze = Some(track);
        self.notice = Some(Notice::Failed(format!(
            "cannot {}: {}; Keep settings, or Use project settings to freeze without the changes",
            freeze_of(track),
            self.live.describe(track),
        )));
    }

    /// Starts the plugins that wait for their turn, from the files that the
    /// last search found, or forgets them if no search can find them.
    fn load_found(&mut self) {
        let Some(catalog) = self.jobs.catalog() else {
            if self.jobs.running().is_none() {
                self.live.clear_queue();
            }
            return;
        };
        let project = self.editor.history().present();
        let folder = self.saved.folder();
        let found =
            |click: &pathos_live::session::Click| plugin_file(project, catalog, click.track());
        self.live.advance(found, folder.as_ref());
    }

    /// The runs that the window starts on threads of their own, and passes
    /// to [`live_spawned`](Self::live_spawned).
    pub fn take_live_starts(&mut self) -> Vec<LiveStart> {
        self.live.take_starts()
    }

    /// Takes the thread of `track`'s `run`, or why it did not start, at the
    /// window's time `now`.
    pub fn live_spawned(
        &mut self,
        track: u64,
        run: u64,
        thread: io::Result<LiveRun>,
        now: Duration,
    ) {
        self.live.spawned(track, run, thread, now);
        self.load_found();
    }

    /// Takes what a live run says at `now`. A clean gesture of its plugin
    /// becomes an edit of the project, as one of the user's would: it is one
    /// step of undo and clears the redo. Returns whether playback changes.
    /// A captured state that the project lacks becomes one edit too, unless
    /// it would take the redo away and the user did not ask with `Keep
    /// settings`. A save or a freeze that waited for the capture goes on.
    pub fn hear_live(&mut self, news: LiveNews, now: Duration) -> bool {
        let redo = self.editor.history().redo_depth() > 0;
        let folder = self.saved.folder();
        let mut changed = self.live.hear(news, now, redo, folder.as_ref());
        for command in self.live.take_edits() {
            if self.editor.edit(Edit::Apply(command)) {
                self.edited();
                changed = true;
            }
        }
        self.after_captures();
        self.load_found();
        self.list_parameters();
        changed
    }

    /// Starts each run that ended and whose wait is over at `now`, and asks
    /// for each capture that is due.
    pub fn poll_live(&mut self, now: Duration) {
        let folder = self.saved.folder();
        self.live.poll(now, folder.as_ref());
    }

    /// When the window calls [`poll_live`](Self::poll_live) next.
    pub fn next_live_poll(&self) -> Option<Duration> {
        self.live.next_poll()
    }

    /// Whether `track`'s plugin may run: the user allowed it, or a click
    /// waits for its turn.
    pub fn live_status(&self, track: u64) -> (Status, bool) {
        (self.live.status(track), self.live.is_queued(track))
    }

    /// What the panel says of `track`'s live plugin, and why it ended or
    /// did not start.
    pub fn describe_live(&self, track: u64) -> (String, Vec<String>) {
        (self.live.describe(track), self.live.errors(track))
    }

    /// Shows why something failed. It returns `false`, since nothing changed.
    fn fail(&mut self, what: &str, error: &dyn std::error::Error) -> bool {
        self.notice = Some(Notice::Failed(format!("cannot {what}: {error}")));
        false
    }

    /// Puts a freeze into the document.
    fn put(&mut self, track: u64, ready: Ready) -> bool {
        let changed = ready.edit.is_some_and(|edit| self.editor.edit(edit));
        if ready.edit.is_some() && !changed {
            return false;
        }
        let plugin = self.editor.history().present().plugin(track);
        let freeze = plugin.and_then(|plugin| plugin.freeze);
        self.notice = Some(Notice::Frozen(frozen_notice(track, ready.end, freeze)));
        if changed {
            self.prepared = ready.playback.map(|audio| (ready.hash, audio));
            self.edited();
        }
        changed
    }

    /// Opens `path` from disk, replacing the current document on success or
    /// recording a failure notice on error. Returns whether the document was
    /// replaced.
    pub fn open_path(&mut self, path: PathBuf) -> bool {
        match file::open(&path) {
            Ok(document) => {
                self.replace(document, path);
                true
            }
            Err(error) => {
                self.notice = Some(Notice::Failed(format!(
                    "cannot open {}: {error}",
                    path.display()
                )));
                false
            }
        }
    }

    /// Opens a file passed on the command line, or binds the new empty
    /// document to that path if it does not exist yet. Returns whether an
    /// existing document was loaded.
    pub fn open_cli_path(&mut self, path: PathBuf) -> bool {
        if path.exists() {
            self.open_path(path)
        } else {
            self.saved = Saved::planned(path, self.editor.document());
            false
        }
    }

    /// Checks whether opening another file is allowed; if there are unsaved
    /// changes, records a failure notice and returns `false`.
    pub fn can_open(&mut self) -> bool {
        if self.needs_close_confirmation() || self.saving_live() {
            self.notice = Some(Notice::Failed(
                "there are unsaved changes; save them first".into(),
            ));
            false
        } else {
            true
        }
    }

    /// Saves the open document to `path`, updating `notice` with the outcome.
    /// Then it asks the live plugins for the changes that the project does
    /// not have yet, also those that waited for the project's folder, and
    /// the save is written again once they have answered
    /// ([`saving_live`](Self::saving_live)).
    pub fn save_to(&mut self, path: PathBuf) -> bool {
        let saved = self.write(path.clone());
        let folder = self.saved.folder();
        if saved && self.live.capture_all(folder.as_ref()) {
            self.saving = Some(path);
        }
        saved
    }

    fn write(&mut self, path: PathBuf) -> bool {
        let saved = self.saved.save(path.clone(), self.editor.document());
        self.notice = Some(match &saved {
            Ok(()) => Notice::Saved(path),
            Err(error) => Notice::Failed(format!("cannot save {}: {error}", path.display())),
        });
        saved.is_ok()
    }

    /// Whether a save waits for live plugins to answer.
    pub fn saving_live(&self) -> bool {
        self.saving.is_some()
    }

    /// Ends the save that waited for the live plugins, also if one did not
    /// answer: writes the edits that their changes made, and names the
    /// plugins whose changes the project does not have. Returns whether
    /// nothing is left unsaved.
    pub fn finish_save(&mut self) -> bool {
        if let Some(path) = self.saving.take() {
            let written = !self.saved.modified(self.editor.document()) || self.write(path.clone());
            let unkept = self.live.modified_tracks();
            if written && !unkept.is_empty() {
                let tracks: Vec<_> = unkept.iter().map(|track| (track + 1).to_string()).collect();
                self.notice = Some(Notice::Failed(format!(
                    "saved {}, but not the changes in the plugins of Track {}; \
                     Keep settings keeps them",
                    path.display(),
                    tracks.join(", ")
                )));
            }
        }
        !self.needs_close_confirmation()
    }

    /// Applies the shown proposal to the document (ADR 35) and returns whether
    /// the project changed. Records a failure notice when the folder no
    /// longer has what it refers to.
    pub fn apply_proposal(&mut self) -> bool {
        let proposals = &mut self.proposals;
        let saved = &self.saved;
        let applied = self.editor.apply_document_batch(|document| {
            proposals
                .apply(document, saved)
                .map_err(|error| match error {
                    ApplyError::Rejected(edit_error) => Ok(edit_error),
                    ApplyError::Reference(problem) => Err(problem),
                })
        });
        match applied {
            Ok(changed) => {
                if changed {
                    self.notice = None;
                    self.edited();
                }
                changed
            }
            Err(problem) => {
                self.notice = Some(Notice::Failed(problem));
                false
            }
        }
    }

    pub fn dismiss_proposal(&mut self) {
        self.proposals.dismiss(self.editor.document());
    }

    /// Answers an agent request against the current document.
    pub fn handle_request(&mut self, request: Request) -> Response {
        self.proposals
            .handle(self.editor.document(), &self.saved, request)
    }

    /// Loops the selected clip, or every clip, and stops looping when a loop
    /// is on (ADR 22).
    #[cfg(test)]
    pub fn toggle_loop(&mut self) {
        self.looping = match self.looping {
            Some(_) => None,
            None => editor::loop_range(self.editor.history().present(), self.editor.selected()),
        };
    }

    #[cfg(test)]
    pub fn toggle_metronome(&mut self) {
        self.metronome = !self.metronome;
    }

    /// Builds what playback plays for the current project, loop and metronome
    /// settings, at the one sample rate of playback. It goes on with the
    /// sound of the tracks that stay. When the audio of a frozen track cannot
    /// be played, there is no snapshot: stop playback, and make one before it
    /// starts again. [`status`](Self::status) says why.
    pub fn snapshot(&mut self, sample_rate: NonZeroU32) -> Option<Snapshot> {
        let score = self.score(sample_rate);
        // A score that plays it keeps it.
        self.prepared = None;
        match score {
            Ok(score) => {
                self.unplayable = None;
                let live = self.live.ends();
                Some(Snapshot::with_live(score, &mut self.states, live))
            }
            Err(error) => {
                self.unplayable = Some(format!("cannot play: {error}"));
                None
            }
        }
    }

    /// Whether the last snapshot could be made.
    pub fn playable(&self) -> bool {
        self.unplayable.is_none()
    }

    fn score(&mut self, sample_rate: NonZeroU32) -> Result<Score, FolderError> {
        let pending = self.window_pending.or_else(|| self.editor.pending());
        let heard = self.editor.heard_with(pending);
        let folder = self.saved.folder();
        let prepared = self.prepared.as_ref();
        let load = |asset: &AssetRef| match prepared {
            Some((hash, audio)) if *hash == asset.hash && audio.rate == sample_rate => {
                Ok(audio.clone())
            }
            _ => load_audio(folder.as_ref(), asset),
        };
        let mut score = Score::cached(&heard, sample_rate, &mut self.audio, load)?;
        if let Some(ticks) = &self.looping {
            score = score.looped(ticks.clone());
        }
        if self.metronome {
            score = score.with_metronome();
        }
        Ok(score)
    }

    /// Whether the document has unsaved changes that require confirmation
    /// before closing the window, which include changes of live plugins that
    /// the project does not have.
    pub fn needs_close_confirmation(&self) -> bool {
        self.saved.modified(self.editor.document()) || !self.live.modified_tracks().is_empty()
    }

    /// The file name shown in the top bar and close prompt.
    #[cfg(test)]
    pub fn document_name(&self) -> String {
        self.saved
            .path()
            .and_then(|path| path.file_name())
            .map_or("untitled".into(), |name| {
                name.to_string_lossy().into_owned()
            })
    }

    /// The status line for the footer: `(message, is_error)`, or `None` when
    /// nothing overrides the key legend. What just failed comes first, and
    /// then that the project cannot be played.
    #[cfg(test)]
    pub fn status(&self, audio_error: Option<&str>) -> Option<(String, bool)> {
        if let Some(error) = self.editor.rejected() {
            return Some((error.to_string(), true));
        }
        match (&self.notice, &self.unplayable, audio_error) {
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
}

/// The instruments of `catalog` with `filter` in their name or identifier, in
/// any case.
fn choices(catalog: &Catalog, filter: &str) -> Vec<Choice> {
    let filter = filter.to_lowercase();
    let passes = |text: &str| text.to_lowercase().contains(&filter);
    let instruments = catalog.instruments();
    let passing = instruments.filter(|it| passes(&it.name) || passes(&it.identifier.to_string()));
    let choice = |plugin: &InstalledPlugin| Choice {
        plugin: plugin.clone(),
        copies: catalog.copies(plugin.format, &plugin.identifier).count(),
    };
    passing.map(choice).collect()
}

/// Whether `track` of `project` has a plugin that can play live, or why
/// not.
fn playable_live(project: &Project, track: u64) -> Result<(), String> {
    let plugin = project.plugin(track).ok_or("the track has no plugin")?;
    if plugin.format != PluginFormat::Clap {
        return Err(NotLoaded::NotClap(plugin.format).to_string());
    }
    if plugin.freeze.is_some() {
        return Err("the track is frozen, so it plays its frozen audio".to_owned());
    }
    Ok(())
}

/// The voice of `track`'s plugin now and the file that `catalog` has of
/// it, or why it cannot play live.
fn plugin_file(
    project: &Project,
    catalog: &Catalog,
    track: u64,
) -> Result<(Voice, PathBuf), String> {
    playable_live(project, track)?;
    let voice = Voice::of(project, track).ok_or("the track has no plugin")?;
    let Some(found) = catalog.find(voice.format, &voice.identifier) else {
        let (format, identifier) = (voice.format, voice.identifier);
        return Err(format!(
            "{format} plugin {identifier} was not found by the last search"
        ));
    };
    Ok((voice, found.file.clone()))
}

/// What the header of a track says while it is frozen, as far as `progress`.
fn freezing_label(progress: Option<FreezeProgress>) -> String {
    match progress {
        Some(FreezeProgress::Rendering(percent)) => format!("FREEZING {percent}%"),
        Some(FreezeProgress::Saving | FreezeProgress::Checking) => "SAVING".into(),
        None | Some(FreezeProgress::Scanning | FreezeProgress::Loading) => "FREEZING".into(),
    }
}

fn freeze_of(track: u64) -> String {
    format!("freeze Track {}", track + 1)
}

/// What the footer says about a freeze. The user is told about a cut, since
/// the end of the sound can be missing.
fn frozen_notice(track: u64, end: FreezeEnd, freeze: Option<AssetRef>) -> String {
    let track = track + 1;
    let rate = freeze.and_then(|asset| NonZeroU32::new(asset.rate));
    match (end, freeze, rate) {
        (FreezeEnd::Cut, Some(asset), Some(rate)) => {
            let time = readout::time_label(asset.frames.into(), rate);
            format!(
                "Track {track} is frozen, but its sound was cut at {time}, where its plugin had \
                 not been quiet for 5 seconds"
            )
        }
        _ => format!("Track {track} is frozen"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use pathos_agent::Status;
    use pathos_assets::{Asset, AssetFolder, Channels, MAX_STATE_BYTES, PluginState};
    use pathos_core::{Command, Edit, PPQ};
    use pathos_folder::{freeze, set_state};
    use pathos_playback::engine::{Engine, Transport};
    use pathos_playback::handoff::{Publisher, handoff};
    use pathos_playback::live::LiveState;
    use pathos_plugins::live::Said;
    use pathos_window::editor::Key;

    use super::*;

    const RATE: NonZeroU32 = NonZeroU32::new(48_000).unwrap();

    /// Playback without an audio device.
    struct Playback {
        publisher: Publisher<Snapshot>,
        engine: Engine,
    }

    impl Playback {
        fn new() -> Self {
            let (publisher, player) = handoff();
            let transport = Arc::new(Transport::default());
            transport.play();
            let engine = Engine::new(player, transport);
            Self { publisher, engine }
        }

        /// Publishes what `controller` plays, and returns whether the next
        /// block sounds.
        fn sounds(&mut self, controller: &mut Controller) -> bool {
            self.publisher.publish(controller.snapshot(RATE).unwrap());
            self.publisher.collect();
            self.block().iter().any(|&sample| sample != 0.0)
        }

        /// The next block.
        fn block(&mut self) -> [f32; 256] {
            let mut out = [0.0; 256];
            self.engine.fill(&mut out, 2);
            out
        }
    }

    /// A track whose note sounds for four beats.
    const NOTE: [&str; 3] = ["add-track", "add-clip 0 0 3840", "add-note 0 0 3840 60 100"];

    /// The states belong to a document: another one, even with the same
    /// tracks and notes, does not go on with what sounds.
    #[test]
    fn another_document_does_not_inherit_the_sound_of_the_one_before() {
        let mut controller = Controller::default();
        let mut playback = Playback::new();
        controller.replace(document(&NOTE), PathBuf::from("a.pathos"));
        assert!(playback.sounds(&mut controller));
        assert!(playback.sounds(&mut controller));
        controller.replace(document(&NOTE), PathBuf::from("b.pathos"));
        assert!(!playback.sounds(&mut controller));
    }

    /// Undo removes the track that sounds, and then another track takes its
    /// place. Without a snapshot in between, it still gets its own state, so
    /// not even the end of the old note is heard on it.
    #[test]
    fn a_new_track_does_not_inherit_the_sound_of_one_at_its_place() {
        let mut controller = Controller::default();
        let mut playback = Playback::new();
        controller.replace(document(&NOTE), PathBuf::from("a.pathos"));
        assert!(playback.sounds(&mut controller));
        for _ in NOTE {
            assert!(controller.handle(Input::Key(Key::Undo)));
        }
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert!(!playback.sounds(&mut controller));

        // An edit that leaves the track leaves its sound.
        controller.replace(document(&NOTE), PathBuf::from("a.pathos"));
        playback = Playback::new();
        assert!(playback.sounds(&mut controller));
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert!(playback.sounds(&mut controller));
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("pathos-controller-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn document(lines: &[&str]) -> Document {
        let mut doc = Document::default();
        for line in lines {
            doc.edit(line.parse::<Edit>().unwrap()).unwrap();
        }
        doc
    }

    /// The runner hands the controller each edit that the window accepted,
    /// and the controller says whether its copy of the project took it.
    #[test]
    fn an_edit_of_the_window_is_made_in_the_controller() {
        let mut controller = Controller {
            notice: Some(Notice::Failed("old".into())),
            ..Controller::default()
        };
        assert!(controller.apply_window_edit("add-track".parse().unwrap()));
        assert_eq!(controller.notice, None);
        assert!(!controller.apply_window_edit("remove-plugin 0".parse().unwrap()));
        assert!(controller.apply_window_edit("mute-track 0".parse().unwrap()));
        assert_eq!(controller.edits_since(0), ["add-track", "mute-track 0"]);
        assert_eq!(controller.edits_since(1), ["mute-track 0"]);
        assert_eq!(controller.edits_since(2), Vec::<String>::new());
    }

    /// A volume that the window drags is heard before it is an edit.
    #[test]
    fn what_the_window_drags_is_heard() {
        let mut controller = Controller::default();
        let mut playback = Playback::new();
        controller.replace(document(&NOTE), PathBuf::from("a.pathos"));
        assert!(playback.sounds(&mut controller));
        let silent = Command::SetTrackVolume {
            track: 0,
            volume: 0,
        };
        controller.set_window_pending(Some(silent));
        assert!(!playback.sounds(&mut controller));
        controller.set_window_pending(None);
        assert!(playback.sounds(&mut controller));
    }

    /// The panel, the loop and the metronome of the window reach playback.
    #[test]
    fn the_window_syncs_its_panel_and_playback_options() {
        let mut controller = Controller::default();
        controller.replace(document(&["add-track"]), PathBuf::from("a.pathos"));
        let panel = PluginPanel {
            track: 0,
            filter: "syn".into(),
        };
        controller.sync_window_panel(Some(panel.clone()));
        assert_eq!(controller.panel(), Some(&panel));
        controller.sync_window_panel(None);
        assert_eq!(controller.panel(), None);

        controller.sync_window_playback_options(Some(0..PPQ), true);
        assert_eq!(controller.looping, Some(0..PPQ));
        assert!(controller.metronome);
        controller.sync_window_playback_options(None, false);
        assert_eq!(controller.looping, None);
        assert!(!controller.metronome);
    }

    /// The window shows the oldest proposal of an agent, and whether it has
    /// commands to apply.
    #[test]
    fn the_window_is_shown_the_oldest_proposal() {
        let mut controller = Controller::default();
        controller.replace(document(&["add-track"]), PathBuf::from("a.pathos"));
        assert_eq!(controller.proposal_view(), None);
        for (summary, command) in [("mute", "mute-track 0"), ("track", "add-track")] {
            let request = Request::Propose {
                summary: summary.into(),
                commands: vec![command.into()],
                anchor: None,
            };
            let proposed = controller.handle_request(request);
            assert!(matches!(proposed, Response::Proposed { .. }));
        }
        let shown = controller.proposal_view().unwrap();
        assert_eq!(shown.summary, "mute");
        assert!(shown.has_commands);
        assert_eq!(shown.pending, 2);
        controller.dismiss_proposal();
        let shown = controller.proposal_view().unwrap();
        assert_eq!(shown.summary, "track");
        assert_eq!(shown.pending, 1);
    }

    /// The window lists a label for the plugin of each track, and is told
    /// whether live plugins have changes that the project does not keep.
    #[test]
    fn the_window_is_given_the_plugins_of_the_project() {
        let scratch = Scratch::new("snapshot");
        let controller = with_panel(&scratch, &["add-track", "add-track", "set-plugin 1 clap a"]);
        let snapshot = controller.plugins_snapshot(&Err("no live plugins".into()));
        assert_eq!(snapshot.track_labels, ["PLUGIN", "NOT FROZEN"]);
        assert!(!snapshot.has_unsaved_live);
        let live = snapshot.live_track.unwrap();
        assert!(!live.has_live_format);
    }

    #[test]
    fn replace_clears_looping_notice_and_invalidates_pending_proposals() {
        let mut controller = Controller::default();
        controller.replace(
            document(&["add-track", "add-clip 0 0 3840"]),
            PathBuf::from("a.pathos"),
        );
        controller.toggle_loop();
        assert_eq!(controller.looping, Some(0..4 * PPQ));
        controller.notice = Some(Notice::Saved(PathBuf::from("a.pathos")));

        // Submit a proposal against document A (2 edits).
        let Response::Proposed { id } = controller.handle_request(Request::Propose {
            summary: "mute".into(),
            commands: vec!["mute-track 0".into()],
            anchor: None,
        }) else {
            panic!("expected Proposed");
        };
        assert_eq!(
            controller.route_key("enter", false, false, None),
            Some(Action::ApplyProposal)
        );

        // Replace with a different document B that also has 2 edits.
        let doc_b = document(&["add-track", "set-master-volume 500"]);
        assert_eq!(doc_b.edits().len(), 2);
        controller.replace(doc_b, PathBuf::from("b.pathos"));

        assert_eq!(controller.looping, None);
        assert_eq!(controller.notice, None);
        assert_eq!(controller.document_name(), "b.pathos");
        assert!(!controller.needs_close_confirmation());
        assert_eq!(controller.proposals.status(id), Some(Status::Stale));
        assert_eq!(controller.route_key("enter", false, false, None), None);
        // Applying does nothing to B.
        assert!(!controller.apply_proposal());
        assert_eq!(
            controller.editor.document().save(),
            "add-track\nset-master-volume 500\n"
        );
    }

    #[test]
    fn replace_with_an_identical_document_still_invalidates_proposals() {
        let mut controller = Controller::default();
        let Response::Proposed { id } = controller.handle_request(Request::Propose {
            summary: "add track".into(),
            commands: vec!["add-track".into()],
            anchor: None,
        }) else {
            panic!("expected Proposed");
        };
        controller.replace(Document::default(), PathBuf::from("fresh.pathos"));
        assert_eq!(controller.proposals.status(id), Some(Status::Stale));
        assert_eq!(
            controller.proposals.pending(controller.editor.document()),
            0
        );
    }

    #[test]
    fn open_save_and_status_precedence_work_end_to_end() {
        let scratch = Scratch::new("open-save");
        let path = scratch.0.join("song.pathos");
        let mut controller = Controller::default();
        assert_eq!(controller.document_name(), "untitled");
        assert!(!controller.needs_close_confirmation());
        assert_eq!(controller.status(None), None);
        assert_eq!(
            controller.status(Some("no device")),
            Some(("No audio output: no device".into(), true))
        );

        // Editing marks the document modified and blocks opening until saved.
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert!(controller.needs_close_confirmation());
        assert!(!controller.can_open());
        assert_eq!(
            controller.status(Some("no device")),
            Some(("there are unsaved changes; save them first".into(), true))
        );

        // Saving clears modified state and shows a Saved notice.
        assert!(controller.save_to(path.clone()));
        assert!(!controller.needs_close_confirmation());
        assert!(controller.can_open());
        assert_eq!(
            controller.status(None),
            Some((format!("Saved {}", path.display()), false))
        );

        // A rejected edit overrides the notice in status().
        let _ = controller.handle(Input::Key(Key::Redo));
        assert_eq!(
            controller.status(None),
            Some(("nothing to redo".into(), true))
        );

        // An accepted edit clears both the rejection and the notice.
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert_eq!(controller.status(None), None);

        // Opening an existing file replaces the document; opening a missing file sets a Failed notice.
        assert!(controller.open_path(path.clone()));
        assert_eq!(controller.editor.history().present().track_count(), 1);
        assert_eq!(controller.status(None), None);

        let missing = scratch.0.join("missing.pathos");
        assert!(!controller.open_path(missing.clone()));
        assert!(matches!(controller.notice, Some(Notice::Failed(_))));

        // CLI path that does not exist binds Saved without error; existing path loads.
        let mut cli = Controller::default();
        assert!(!cli.open_cli_path(missing.clone()));
        assert_eq!(cli.saved.path(), Some(missing.as_path()));
        assert!(cli.open_cli_path(path));
        assert_eq!(cli.editor.history().present().track_count(), 1);
    }

    #[test]
    fn proposal_apply_dismiss_and_transport_toggles_update_state() {
        let mut controller = Controller {
            notice: Some(Notice::Saved(PathBuf::from("x.pathos"))),
            ..Controller::default()
        };
        let Response::Proposed { id } = controller.handle_request(Request::Propose {
            summary: "setup".into(),
            commands: vec!["add-track".into(), "add-clip 0 0 3840".into()],
            anchor: None,
        }) else {
            panic!("expected Proposed");
        };
        assert!(controller.apply_proposal());
        assert_eq!(controller.notice, None);
        assert_eq!(controller.proposals.status(id), Some(Status::Applied));

        let Response::Proposed { id: second } = controller.handle_request(Request::Propose {
            summary: "mute".into(),
            commands: vec!["mute-track 0".into()],
            anchor: None,
        }) else {
            panic!("expected Proposed");
        };
        controller.dismiss_proposal();
        assert_eq!(controller.proposals.status(second), Some(Status::Dismissed));

        // Loop and metronome toggles and score creation.
        assert_eq!(controller.looping, None);
        controller.toggle_loop();
        assert_eq!(controller.looping, Some(0..4 * PPQ));
        assert!(!controller.metronome);
        controller.toggle_metronome();
        assert!(controller.metronome);

        let score = controller.score(RATE).unwrap();
        let mut block = [[0.0_f32; 2]; 64];
        // Metronome is on, so the start of bar 1 produces a non-silent click.
        score.render(&mut score.new_state(), 0, &mut block);
        assert!(block.iter().any(|&[l, r]| l != 0.0 || r != 0.0));

        controller.toggle_loop();
        assert_eq!(controller.looping, None);
        controller.toggle_metronome();
        assert!(!controller.metronome);

        // Verify Editor::apply_proposal with a single command works after toggling.
        assert!(controller.editor.document().edits().iter().any(|e| {
            *e == Edit::Apply(Command::AddClip {
                track: 0,
                start: 0,
                length: 3840,
            })
        }));
    }

    /// A quarter of a second at 24 kHz on both channels.
    fn recording() -> Asset {
        let rate = NonZeroU32::new(24_000).unwrap();
        let samples = (0..6_000u16).map(|index| f32::from(index % 50) / 100.0);
        Asset::new(rate, Channels::Mono, samples.collect()).unwrap()
    }

    fn plugin_state() -> PluginState {
        PluginState::new(b"state".to_vec()).unwrap()
    }

    /// A track with a plugin that has a state and is frozen.
    fn frozen() -> Document {
        let mut document = document(&["add-track", "set-plugin 0 clap synth"]);
        for command in [set_state(0, &plugin_state()), freeze(0, &recording())] {
            document.edit(Edit::Apply(command)).unwrap();
        }
        document
    }

    /// The file `name` with the project `frozen` and its folder.
    fn store_frozen(scratch: &Scratch, name: &str) -> (PathBuf, AssetFolder) {
        let path = scratch.0.join(name);
        fs::write(&path, frozen().save()).unwrap();
        let folder = AssetFolder::beside(&path).unwrap();
        folder.store(&recording()).unwrap();
        folder.store_state(&plugin_state()).unwrap();
        (path, folder)
    }

    /// Whatever is wrong in the folder of a file, the error names it, nothing
    /// opens, nothing on the disk changes, and the open document, what is
    /// shown of it and what is heard stay as they were.
    #[test]
    fn a_file_whose_references_are_wrong_does_not_open() {
        let scratch = Scratch::new("references");
        let (open_path, _) = store_frozen(&scratch, "open.pathos");
        let (asset, state) = (recording(), plugin_state());
        let stating = |frames: u64, rate: u64, channels: u64| {
            let hash = asset.id();
            format!("freeze-track 0 {hash} {frames} {rate} {channels}\n")
        };
        let right = Edit::Apply(freeze(0, &asset)).to_string() + "\n";
        type Damage<'a> = &'a dyn Fn(&std::path::Path, &AssetFolder);
        let replace = |path: &std::path::Path, with: String| {
            let text = fs::read_to_string(path).unwrap().replace(&right, &with);
            fs::write(path, text).unwrap();
        };
        let no_state: Damage = &|_, folder| fs::remove_file(folder.state_file(state.id())).unwrap();
        let frames: Damage = &|path, _| replace(path, stating(6_001, 24_000, 1));
        let rate: Damage = &|path, _| replace(path, stating(6_000, 24_001, 1));
        let channels: Damage = &|path, _| replace(path, stating(6_000, 24_000, 2));
        // The second one is undone.
        let disagree: Damage =
            &|path, _| replace(path, format!("{right}{}undo\n", stating(1, 24_000, 1)));
        let no_folder: Damage = &|_, folder| fs::remove_dir_all(folder.path()).unwrap();
        let undone: Damage = &|path, folder| {
            replace(path, format!("{right}undo\n"));
            fs::remove_file(folder.file(asset.id())).unwrap();
        };
        let sample: Damage = &|_, folder| {
            let file = folder.file(asset.id());
            let mut bytes = fs::read(&file).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(file, bytes).unwrap();
        };
        let cut: Damage = &|_, folder| {
            let file = folder.file(asset.id());
            let bytes = fs::read(&file).unwrap();
            fs::write(file, &bytes[..bytes.len() - 1]).unwrap();
        };
        let byte: Damage = &|_, folder| {
            fs::write(folder.state_file(state.id()), b"statf").unwrap();
        };
        let large: Damage = &|_, folder| {
            let file = fs::File::create(folder.state_file(state.id())).unwrap();
            file.set_len(MAX_STATE_BYTES as u64 + 1).unwrap();
        };
        let cases: [(&str, Damage, &str); 11] = [
            ("asset", undone, "its file is missing"),
            ("asset", no_folder, "its file is missing"),
            ("asset", sample, "its file holds other audio"),
            ("asset", cut, "its file is damaged: the file is cut off"),
            ("asset", frames, "it has 6000 frames and not 6001"),
            (
                "asset",
                rate,
                "its sample rate is 24000 Hz and not 24001 Hz",
            ),
            ("asset", channels, "its number of channels is 1 and not 2"),
            ("asset", disagree, "it has 6000 frames and not 1"),
            ("plugin state", no_state, "its file is missing"),
            ("plugin state", byte, "its file holds another state"),
            ("plugin state", large, "its file has more than 64 MiB"),
        ];
        for (case, (kind, damage, problem)) in cases.into_iter().enumerate() {
            let mut controller = Controller::default();
            assert!(controller.open_path(open_path.clone()));
            let mut playback = Playback::new();
            let mut undisturbed = Playback::new();
            assert!(playback.sounds(&mut controller));
            assert!(undisturbed.sounds(&mut controller));
            controller.toggle_loop();
            let looping = controller.looping.clone();
            let Response::Proposed { id } = controller.handle_request(Request::Propose {
                summary: String::new(),
                commands: vec!["mute-track 0".into()],
                anchor: None,
            }) else {
                panic!("expected Proposed");
            };

            let name = format!("wrong-{case}.pathos");
            let (path, folder) = store_frozen(&scratch, &name);
            damage(&path, &folder);
            let listing = || {
                let entries = fs::read_dir(folder.path());
                let entries = entries.into_iter().flatten().map(|entry| entry.unwrap());
                let mut files: Vec<_> = entries
                    .map(|entry| {
                        let data = entry.metadata().unwrap();
                        (entry.path(), data.len(), data.modified().unwrap())
                    })
                    .collect();
                files.sort();
                files
            };
            let (files, text) = (listing(), fs::read_to_string(&path).unwrap());
            assert!(!controller.open_path(path.clone()), "case {case}");
            let id_of = if kind == "asset" {
                asset.id().to_string()
            } else {
                state.id().to_string()
            };
            let expected = format!("cannot open {}: {kind} {id_of}: {problem}", path.display());
            assert_eq!(controller.status(None), Some((expected, true)));
            assert_eq!(listing(), files);
            assert_eq!(fs::read_to_string(&path).unwrap(), text);

            assert_eq!(controller.editor.document(), &frozen());
            assert_eq!(controller.saved.path(), Some(open_path.as_path()));
            assert_eq!(controller.looping, looping);
            assert_eq!(controller.proposals.status(id), Some(Status::Pending));
            assert!(controller.playable());
            assert!(playback.sounds(&mut controller));
            let expected = undisturbed.block();
            assert_eq!(playback.block(), undisturbed.block());
            assert_ne!(expected, [0.0; 256]);
        }
    }

    /// A frozen track plays from the folder, whatever edit follows. What it
    /// plays is loaded once, so an edit does not need its file again, until
    /// nothing plays it. Then playback cannot go on until the file is back.
    #[test]
    fn a_frozen_track_plays_from_the_folder() {
        let scratch = Scratch::new("plays");
        let (path, folder) = store_frozen(&scratch, "song.pathos");
        let file = folder.file(recording().id());
        let aside = scratch.0.join("aside");
        let mut controller = Controller::default();
        let mut playback = Playback::new();
        assert!(controller.open_path(path));
        assert!(playback.sounds(&mut controller));

        fs::rename(&file, &aside).unwrap();
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert!(playback.sounds(&mut controller));
        for _ in 0..2 {
            assert!(controller.handle(Input::Key(Key::Undo)));
        }
        // The second one took the freeze back, so its track is silent.
        assert!(!playback.sounds(&mut controller));
        assert_eq!(controller.status(None), None);

        // The snapshot that the engine retired is the last with the audio.
        playback.publisher.collect();
        assert!(controller.handle(Input::Key(Key::Redo)));
        assert!(controller.snapshot(RATE).is_none());
        assert!(!controller.playable());
        let missing = format!(
            "cannot play: asset {}: its file is missing",
            recording().id()
        );
        assert_eq!(
            controller.status(Some("no device")),
            Some((missing.clone(), true))
        );
        // A saved file does not hide it, and a failure comes first.
        controller.notice = Some(Notice::Saved(PathBuf::from("x")));
        assert_eq!(controller.status(None), Some((missing, true)));
        controller.notice = Some(Notice::Failed("no".into()));
        assert_eq!(controller.status(None), Some(("no".into(), true)));
        controller.notice = None;

        fs::rename(&aside, &file).unwrap();
        assert!(playback.sounds(&mut controller));
        assert!(controller.playable());
        assert_eq!(controller.status(None), None);
    }

    /// A search that finds nothing and starts no host.
    fn nowhere() -> Result<PluginSearch, String> {
        Ok(PluginSearch {
            program: pathos_plugins::HostProgram::new("/nonexistent/pathos-plugin-host"),
            system: pathos_plugins::find::System::CURRENT,
            folders: Vec::new(),
        })
    }

    /// A controller with a saved project, whose panel is that of track 0.
    fn with_panel(scratch: &Scratch, lines: &[&str]) -> Controller {
        let mut controller = Controller::default();
        controller.search_plugins_with(nowhere());
        controller.replace(document(lines), scratch.0.join("song.pathos"));
        let rect = pathos_window::layout::plugin_rect(0);
        let (x, y) = (rect.x + 1.0, rect.y + 1.0);
        assert!(!controller.handle(Input::Down { x, y, clicks: 1 }));
        assert_eq!(controller.panel().map(|panel| panel.track), Some(0));
        controller
    }

    /// What a freeze gives, with the audio converted to `rate` beforehand.
    fn ready(rate: NonZeroU32, end: FreezeEnd) -> Ready {
        let edit = Edit::Apply(freeze(0, &recording()));
        let Some(pathos_core::Reference::Asset(asset)) = edit.reference() else {
            panic!("no asset");
        };
        let samples = recording().samples().iter().map(|&it| [it]).collect();
        let audio = Audio {
            rate: NonZeroU32::new(24_000).unwrap(),
            samples: pathos_render::Samples::Mono(samples),
        };
        let playback = pathos_render::at_rate(&asset, Arc::new(audio), rate).unwrap();
        Ready {
            edit: Some(edit),
            hash: asset.hash,
            playback: Some(playback),
            end,
        }
    }

    const FROZEN: [&str; 2] = ["add-track", "set-plugin 0 clap synth"];

    /// The file of the asset is not there, so only the audio that the thread
    /// prepared can be what plays. No other asset is played in its place, and
    /// it is not kept once a score has it.
    #[test]
    fn a_freeze_is_one_edit_that_plays_the_prepared_audio() {
        let scratch = Scratch::new("prepared");
        let mut controller = with_panel(&scratch, &FROZEN);
        let mut playback = Playback::new();
        assert!(!playback.sounds(&mut controller));
        let ready_at = ready(RATE, FreezeEnd::Quiet);
        let audio = Arc::downgrade(ready_at.playback.as_ref().unwrap());
        let before = controller.editor.document().edits().len();
        assert!(controller.put(0, ready_at));
        assert_eq!(controller.editor.document().edits().len(), before + 1);
        assert_eq!(
            controller.status(None),
            Some(("Track 1 is frozen".into(), false))
        );
        assert_eq!(controller.plugin_label(0), "FROZEN");
        let snapshot = controller.snapshot(RATE).unwrap();
        assert_eq!(audio.strong_count(), 1, "only the score has it");
        playback.publisher.publish(snapshot);
        playback.publisher.collect();
        assert!(playback.block().iter().any(|&sample| sample != 0.0));

        // The same asset again is no edit, and nothing new plays.
        let same = Ready {
            edit: None,
            ..ready(RATE, FreezeEnd::Quiet)
        };
        assert!(!controller.put(0, same));
        assert!(controller.prepared.is_none());
        assert_eq!(controller.editor.document().edits().len(), before + 1);

        // Another track plays an asset that is not there either.
        controller.replace(document(&FROZEN), scratch.0.join("song.pathos"));
        assert!(controller.put(0, ready(RATE, FreezeEnd::Quiet)));
        let other = "a".repeat(64);
        for line in [
            "add-track".to_owned(),
            "set-plugin 1 clap synth".to_owned(),
            format!("freeze-track 1 {other} 5 48000 2"),
        ] {
            assert!(controller.editor.edit(line.parse().unwrap()));
        }
        assert!(controller.snapshot(RATE).is_none());
        let expected = format!("cannot play: asset {other}: its file is missing");
        assert_eq!(controller.unplayable, Some(expected));
    }

    /// Audio at another rate would be converted twice, or played at the wrong
    /// speed. So the score loads the asset, which is not there.
    #[test]
    fn prepared_audio_is_played_only_at_its_rate() {
        let scratch = Scratch::new("prepared-rate");
        let low = NonZeroU32::new(24_000).unwrap();
        for (prepared, played) in [(low, RATE), (RATE, low)] {
            let mut controller = with_panel(&scratch, &FROZEN);
            assert!(controller.put(0, ready(prepared, FreezeEnd::Quiet)));
            assert!(controller.snapshot(played).is_none(), "{prepared}");
            assert!(controller.snapshot(prepared).is_none(), "it was kept");
        }
        let mut controller = with_panel(&scratch, &FROZEN);
        assert!(controller.put(0, ready(low, FreezeEnd::Quiet)));
        assert!(controller.snapshot(low).is_some());
    }

    #[test]
    fn the_user_is_told_where_a_sound_was_cut() {
        let scratch = Scratch::new("cut");
        let mut controller = with_panel(&scratch, &FROZEN);
        assert!(controller.put(0, ready(RATE, FreezeEnd::Cut)));
        let expected = "Track 1 is frozen, but its sound was cut at 0:00.250, where its plugin \
                        had not been quiet for 5 seconds";
        assert_eq!(controller.status(None), Some((expected.into(), false)));
        assert!(controller.snapshot(RATE).is_some());
        // Playback that cannot go on comes first, and an edit ends both.
        controller.unplayable = Some("cannot play".into());
        assert_eq!(controller.status(None), Some(("cannot play".into(), true)));
        controller.unplayable = None;
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert_eq!(controller.status(None), None);

        // The freeze of a track that is gone is rejected.
        let edit = "freeze-track 9 ".to_owned() + &"a".repeat(64) + " 1 48000 2";
        let gone = Ready {
            edit: Some(edit.parse().unwrap()),
            ..ready(RATE, FreezeEnd::Cut)
        };
        assert!(!controller.put(9, gone));
        assert!(controller.prepared.is_none());
        let rejected = Some(("no such track".into(), true));
        assert_eq!(controller.status(None), rejected);
    }

    /// Takes all that the thread of `job` says, as the window does. Returns
    /// whether the window should publish.
    fn run(controller: &mut Controller, job: Job) -> bool {
        let number = job.number();
        let (sender, news) = std::sync::mpsc::channel();
        job.start(move |it| sender.send(it).unwrap()).unwrap();
        let mut changed = false;
        for it in news {
            changed |= controller.hear(it);
        }
        controller.job_ended(number, None);
        changed
    }

    /// A freeze that fails changes nothing. The plugin is looked for in no
    /// folder, so no host starts.
    #[test]
    fn a_failed_job_is_shown_and_changes_nothing() {
        let scratch = Scratch::new("failed-job");
        let mut controller = with_panel(&scratch, &FROZEN);
        let before = controller.editor.document().clone();
        let job = controller.freeze(Some(RATE)).unwrap();
        assert_eq!(controller.plugin_label(0), "FREEZING");
        let starting = Some("Freezing Track 1: starting".into());
        assert_eq!(controller.job_label(), starting);
        let busy = controller.scan_plugins();
        assert!(busy.is_none());
        let shown = controller.status(None).unwrap().0;
        assert!(shown.starts_with("cannot list the plugins: another"));
        assert!(!run(&mut controller, job));
        let shown = controller.status(None).unwrap();
        let expected = "cannot freeze Track 1: clap plugin synth was not found in ";
        assert_eq!(shown, (expected.into(), true));
        assert_eq!(controller.editor.document(), &before);
        assert_eq!(controller.job_label(), None);

        // The catalog of the failed freeze is there, and a scan is no edit.
        assert!(controller.jobs().catalog().is_some());
        let job = controller.scan_plugins().unwrap();
        assert_eq!(controller.status(None), None, "the failure is old");
        let searching = Some("Searching for plugins".into());
        assert_eq!(controller.job_label(), searching);
        assert!(!run(&mut controller, job));
        assert_eq!(controller.status(None), None);

        // Neither can start without a program, and a thread can fail to start.
        controller.search_plugins_with(Err("no program".into()));
        assert!(controller.freeze(None).is_none());
        let shown = controller.status(None).unwrap();
        assert_eq!(shown, ("cannot freeze Track 1: no program".into(), true));
        controller.search_plugins_with(nowhere());
        for (kind, what) in [
            (JobKind::Scan, "list the plugins"),
            (JobKind::Freeze { track: 0 }, "freeze Track 1"),
        ] {
            for (error, why) in [
                (None, "it stopped unexpectedly"),
                (Some(io::Error::other("no threads")), "no threads"),
            ] {
                let job = match kind {
                    JobKind::Scan => controller.scan_plugins(),
                    JobKind::Freeze { .. } => controller.freeze(None),
                };
                controller.job_ended(job.unwrap().number(), error);
                let expected = format!("cannot {what}: {why}");
                assert_eq!(controller.status(None), Some((expected, true)));
                assert!(controller.jobs().running().is_none());
            }
        }
    }

    /// Opening the same project again cancels the freeze, whose result would
    /// fit, and closes the panel. A save does not.
    #[test]
    fn another_document_cancels_the_freeze_and_a_save_does_not() {
        let scratch = Scratch::new("replace-job");
        let path = scratch.0.join("song.pathos");
        let mut controller = with_panel(&scratch, &FROZEN);
        let job = controller.freeze(None).unwrap();
        assert!(controller.save_to(path.clone()));
        assert!(controller.save_to(scratch.0.join("other.pathos")));
        assert!(controller.jobs().running().is_some());
        // A file that cannot be opened keeps it too.
        assert!(!controller.open_path(scratch.0.join("missing.pathos")));
        assert!(controller.jobs().running().is_some());
        assert!(controller.open_path(path));
        assert!(controller.jobs().running().is_none());
        assert!(controller.jobs().is_ending());
        assert_eq!(controller.panel(), None);
        assert_eq!(controller.plugin_label(0), "NOT FROZEN");
        assert!(!run(&mut controller, job));
        assert_eq!(controller.status(None), None, "nobody waits for it");
        assert!(!controller.jobs().is_ending());

        // So does the user, whose document stays.
        let mut controller = with_panel(&scratch, &FROZEN);
        let job = controller.freeze(None).unwrap();
        controller.cancel_job();
        assert!(controller.jobs().is_ending());
        assert!(!run(&mut controller, job));
        assert!(controller.panel().is_some());
    }

    /// A project that was never saved can get a plugin, but not a freeze. It
    /// says so before anything starts.
    #[test]
    fn the_panel_says_why_a_track_cannot_be_frozen() {
        let mut controller = Controller::default();
        controller.search_plugins_with(nowhere());
        assert!(controller.freeze(None).is_none(), "there is no panel");
        assert_eq!(controller.status(None), None);
        controller.editor = Editor::new(document(&FROZEN));
        controller.open_panel(0);
        let unsaved = "save the project before freezing".to_owned();
        assert_eq!(controller.cannot_freeze(0), Some(unsaved.clone()));
        assert!(controller.freeze(None).is_none());
        let expected = format!("cannot freeze Track 1: {unsaved}");
        assert_eq!(controller.status(None), Some((expected, true)));

        let scratch = Scratch::new("cannot");
        let lines = ["add-track", "set-plugin 0 au synth"];
        let controller = with_panel(&scratch, &lines);
        let reason = controller.cannot_freeze(0).unwrap();
        assert!(reason.starts_with("au plugins cannot be loaded yet"));
        assert_eq!(with_panel(&scratch, &FROZEN).cannot_freeze(0), None);
    }

    /// Each click is one edit. The panel closes when its track is gone.
    #[test]
    fn the_panel_sets_and_removes_the_plugin_of_its_track() {
        let scratch = Scratch::new("choose");
        let mut controller = with_panel(&scratch, &["add-track"]);
        assert_eq!(controller.plugin_label(0), "PLUGIN");
        let plugin = InstalledPlugin {
            format: pathos_core::PluginFormat::Clap,
            identifier: pathos_core::PluginIdentifier::new("org.synth").unwrap(),
            name: "Synth".into(),
            file: PathBuf::from("/synth.clap"),
            instrument: true,
        };
        controller.notice = Some(Notice::Saved(PathBuf::from("x")));
        assert!(controller.choose(&plugin));
        assert_eq!(controller.status(None), None);
        assert_eq!(controller.plugin_label(0), "NOT FROZEN");
        assert!(controller.remove_plugin());
        assert!(!controller.remove_plugin());
        assert_eq!(
            controller.status(None),
            Some(("the track has no plugin".into(), true))
        );
        assert_eq!(
            controller.editor.document().save(),
            "add-track\nset-plugin 0 clap org.synth\nremove-plugin 0\n"
        );
        for _ in 0..3 {
            assert!(controller.handle(Input::Key(Key::Undo)));
        }
        assert_eq!(controller.panel(), None);
        assert!(!controller.choose(&plugin));
        assert!(controller.choices().is_empty());
    }

    #[test]
    fn the_list_has_the_instruments_that_pass_the_filter() {
        let plugin = |identifier: &str, name: &str, file: &str, instrument| InstalledPlugin {
            format: pathos_core::PluginFormat::Clap,
            identifier: pathos_core::PluginIdentifier::new(identifier).unwrap(),
            name: name.into(),
            file: PathBuf::from(file),
            instrument,
        };
        let catalog = Catalog {
            plugins: vec![
                plugin("org.one", "Big Synth", "/1", true),
                plugin("org.effect", "Synth Echo", "/1", false),
                plugin("org.two", "Piano", "/2", true),
                plugin("org.one", "Old Synth", "/2", true),
            ],
            problems: Vec::new(),
        };
        let listed = |filter: &str| {
            let choices = choices(&catalog, filter).into_iter();
            let names = choices.map(|choice| (choice.plugin.name, choice.copies));
            names.collect::<Vec<_>>()
        };
        let synth = || ("Big Synth".to_owned(), 2);
        let piano = || ("Piano".to_owned(), 1);
        assert_eq!(listed(""), [synth(), piano()]);
        assert_eq!(listed("SYNTH"), [synth()]);
        assert_eq!(listed("Org.T"), [piano()]);
        assert_eq!(listed("g s"), [synth()]);
        assert!(listed("old").is_empty(), "that copy is not used");
    }

    /// While the panel is open, keys type in its filter and not in the
    /// project. The keys of a proposal and those with a modifier stay.
    #[test]
    fn keys_type_in_the_filter_of_an_open_panel() {
        let scratch = Scratch::new("filter");
        let mut controller = with_panel(&scratch, &["add-track"]);
        for (key, typed, expected) in [
            ("t", Some("t"), Some(Action::Filter('t'))),
            ("t", Some("T"), Some(Action::Filter('T'))),
            ("space", Some(" "), Some(Action::Filter(' '))),
            ("backspace", None, Some(Action::ShortenFilter)),
            ("escape", None, Some(Action::ClosePanel)),
            ("delete", None, None),
            ("enter", Some("\n"), None),
            ("x", Some("xy"), None),
            ("x", Some(""), None),
        ] {
            assert_eq!(controller.route_key(key, false, false, typed), expected);
        }
        let undo = Some(Action::Editor(Key::Undo));
        assert_eq!(controller.route_key("z", true, false, Some("z")), undo);

        controller.filter(Some('a'));
        controller.filter(Some('b'));
        controller.filter(None);
        assert_eq!(controller.panel().unwrap().filter, "a");

        let request = Request::Propose {
            summary: String::new(),
            commands: vec!["mute-track 0".into()],
            anchor: None,
        };
        let proposed = controller.handle_request(request);
        assert!(matches!(proposed, Response::Proposed { .. }));
        let mut route = |key, typed| controller.route_key(key, false, false, typed);
        assert_eq!(route("enter", None), Some(Action::ApplyProposal));
        assert_eq!(route("escape", None), Some(Action::DismissProposal));
        assert_eq!(route("t", Some("t")), Some(Action::Filter('t')));
        controller.close_panel();
        controller.filter(Some('c'));
        assert_eq!(controller.panel(), None);
        let add = Some(Action::Editor(Key::AddTrack));
        assert_eq!(controller.route_key("t", false, false, Some("t")), add);
    }

    /// Audio that cannot be converted to the rate of the device is an error
    /// that is shown, and the project opens.
    #[test]
    fn audio_that_cannot_be_converted_is_shown() {
        let scratch = Scratch::new("ratio");
        let (path, _) = store_frozen(&scratch, "song.pathos");
        let mut controller = Controller::default();
        assert!(controller.open_path(path));
        let rate = NonZeroU32::new(32 * 24_000 + 1).unwrap();
        assert!(controller.snapshot(rate).is_none());
        let expected = format!(
            "cannot play: asset {}: it cannot be converted from 24000 Hz to 768001 Hz: \
             one sample rate is more than 32 times the other",
            recording().id()
        );
        assert_eq!(controller.unplayable(), Some(expected.as_str()));
        assert_eq!(controller.status(None), Some((expected, true)));
        assert!(controller.snapshot(RATE).is_some());
        assert_eq!(controller.unplayable(), None);
    }

    /// An agent can name only what is in the folder of the open project, and
    /// nothing before the project was saved. What goes missing before the
    /// user applies the proposal is an error that changes nothing. Once it is
    /// back, the proposal applies and its audio plays.
    #[test]
    fn a_proposal_names_only_what_is_in_the_folder() {
        let scratch = Scratch::new("proposals");
        let path = scratch.0.join("song.pathos");
        let folder = AssetFolder::beside(&path).unwrap();
        let freezing = Request::Propose {
            summary: String::new(),
            commands: vec![Edit::Apply(freeze(0, &recording())).to_string()],
            anchor: None,
        };
        let setting = Request::Propose {
            summary: String::new(),
            commands: vec![Edit::Apply(set_state(0, &plugin_state())).to_string()],
            anchor: None,
        };
        let plugged = || Editor::new(document(&["add-track", "set-plugin 0 clap synth"]));

        // The files are there, but the project was never saved.
        folder.store(&recording()).unwrap();
        folder.store_state(&plugin_state()).unwrap();
        let mut unnamed = Controller::default();
        let mut named = Controller::default();
        assert!(!named.open_cli_path(path.clone()));
        for controller in [&mut unnamed, &mut named] {
            controller.editor = plugged();
            for request in [&freezing, &setting] {
                let refused = "save the project first: its assets and plugin states are kept \
                               beside its file";
                let response = controller.handle_request(request.clone());
                assert_eq!(response, Response::error(refused));
            }
            let Response::File { path: None, .. } = controller.handle_request(Request::File) else {
                panic!("a path before the first save");
            };
        }

        let mut controller = named;
        assert!(controller.save_to(path.clone()));
        let Response::File { path: sent, .. } = controller.handle_request(Request::File) else {
            panic!("not a file");
        };
        assert_eq!(sent.as_deref(), path.to_str());
        let file = folder.file(recording().id());
        let aside = scratch.0.join("aside");
        fs::rename(&file, &aside).unwrap();
        let missing = format!("asset {}: its file is missing", recording().id());
        let response = controller.handle_request(freezing.clone());
        assert_eq!(response, Response::error(&missing));
        fs::rename(&aside, &file).unwrap();
        let Response::Proposed { id } = controller.handle_request(freezing) else {
            panic!("expected Proposed");
        };

        let mut playback = Playback::new();
        assert!(!playback.sounds(&mut controller));
        fs::rename(&file, &aside).unwrap();
        let before = controller.editor.document().clone();
        assert!(!controller.apply_proposal());
        assert_eq!(controller.status(None), Some((missing, true)));
        assert_eq!(controller.editor.document(), &before);
        assert_eq!(controller.proposals.status(id), Some(Status::Pending));
        assert!(!playback.sounds(&mut controller));

        fs::rename(&aside, &file).unwrap();
        assert!(controller.apply_proposal());
        assert_eq!(controller.status(None), None);
        assert_eq!(controller.proposals.status(id), Some(Status::Applied));
        assert!(playback.sounds(&mut controller));
        let Response::Proposed { .. } = controller.handle_request(setting) else {
            panic!("expected Proposed");
        };
    }

    const FORMAT: Format = Format {
        rate: RATE,
        block: 512,
    };

    /// Whether `track`'s plugin is off and no click on it waits.
    fn is_off(controller: &Controller, track: u64) -> bool {
        controller.live_status(track) == (pathos_live::session::Status::Off, false)
    }

    /// Without an audio device nothing loads. The first click searches, and
    /// starts the plugin once the search has found it. Neither a search
    /// that does not find it nor a click after it starts a run.
    #[test]
    fn load_searches_first_and_starts_only_what_it_finds() {
        let scratch = Scratch::new("load");
        let mut controller = with_panel(&scratch, &FROZEN);
        let no_device = Err("there is no audio output: gone".to_owned());
        assert!(controller.load(no_device).is_none());
        let said = "cannot load the plugin of Track 1: there is no audio output: gone";
        assert_eq!(controller.status(None), Some((said.into(), true)));
        assert!(controller.jobs().running().is_none());
        assert!(is_off(&controller, 0));

        let job = controller.load(Ok(FORMAT)).unwrap();
        assert_eq!(controller.status(None), None);
        assert_eq!(controller.job_label(), Some("Searching for plugins".into()));
        let waits = (pathos_live::session::Status::Off, true);
        assert_eq!(controller.live_status(0), waits);
        assert!(controller.take_live_starts().is_empty());
        assert!(!run(&mut controller, job));
        assert!(controller.take_live_starts().is_empty());
        assert!(is_off(&controller, 0));
        let missing = "clap plugin synth was not found by the last search";
        assert_eq!(controller.describe_live(0).1, [missing]);

        assert!(controller.load(Ok(FORMAT)).is_none(), "it has searched");
        assert!(controller.take_live_starts().is_empty());
        assert_eq!(controller.describe_live(0).1, [missing]);
    }

    /// A search that is cancelled, or one that cannot start since a freeze
    /// runs, starts nothing.
    #[test]
    fn a_click_whose_search_does_not_run_starts_nothing() {
        let scratch = Scratch::new("load-cancel");
        let mut controller = with_panel(&scratch, &FROZEN);
        let job = controller.load(Ok(FORMAT)).unwrap();
        controller.cancel_job();
        assert!(is_off(&controller, 0));
        assert!(!run(&mut controller, job));
        assert!(controller.take_live_starts().is_empty());

        let mut controller = with_panel(&scratch, &FROZEN);
        let freezing = controller.freeze(None).unwrap();
        assert!(controller.load(Ok(FORMAT)).is_none());
        let busy =
            "cannot load the plugin of Track 1: another search or freeze runs; cancel it first";
        assert_eq!(controller.status(None), Some((busy.into(), true)));
        assert!(is_off(&controller, 0));
        assert!(!run(&mut controller, freezing));
        assert!(controller.take_live_starts().is_empty());
    }

    /// Only an unfrozen CLAP plugin can play live, from the first file of
    /// the search that has it.
    #[test]
    fn only_an_unfrozen_clap_plugin_plays_live_from_its_file() {
        let project = document(&[
            "add-track",
            "set-plugin 0 clap synth",
            "add-track",
            "set-plugin 1 au synth",
            "add-track",
            "add-track",
            "set-plugin 3 clap other",
        ]);
        let project = project.history().present();
        let installed = |identifier, file: &str| InstalledPlugin {
            format: pathos_core::PluginFormat::Clap,
            identifier: pathos_core::PluginIdentifier::new(identifier).unwrap(),
            name: identifier.into(),
            file: PathBuf::from(file),
            instrument: true,
        };
        let catalog = Catalog {
            plugins: vec![installed("synth", "/a.clap"), installed("synth", "/b.clap")],
            problems: Vec::new(),
        };
        let (voice, file) = plugin_file(project, &catalog, 0).unwrap();
        assert_eq!(
            (voice, file),
            (Voice::of(project, 0).unwrap(), "/a.clap".into())
        );
        let au = "only a CLAP plugin can play live, and this one is au";
        assert_eq!(plugin_file(project, &catalog, 1).unwrap_err(), au);
        let none = "the track has no plugin";
        assert_eq!(plugin_file(project, &catalog, 2).unwrap_err(), none);
        let missing = "clap plugin other was not found by the last search";
        assert_eq!(plugin_file(project, &catalog, 3).unwrap_err(), missing);

        let frozen = Controller {
            editor: Editor::new(frozen()),
            ..Controller::default()
        };
        let reason = "the track is frozen, so it plays its frozen audio";
        assert_eq!(frozen.cannot_load(0, &Ok(FORMAT)), Some(reason.into()));
        let project = frozen.editor.history().present();
        assert_eq!(plugin_file(project, &catalog, 0).unwrap_err(), reason);
        let unfrozen = Controller {
            editor: Editor::new(document(&FROZEN)),
            ..Controller::default()
        };
        assert_eq!(unfrozen.cannot_load(0, &Ok(FORMAT)), None);
        let no_device = Err("no device".to_owned());
        assert_eq!(
            unfrozen.cannot_load(0, &no_device),
            Some("no device".into())
        );
    }

    const TWO_PLUGINS: [&str; 4] = [
        "add-track",
        "set-plugin 0 clap synth",
        "add-track",
        "set-plugin 1 clap bass",
    ];

    const NOW: Duration = Duration::from_secs(1);

    /// Starts track 0's plugin as a click does once a search has found it,
    /// and returns its start.
    fn loaded(controller: &mut Controller) -> LiveStart {
        let project = controller.editor.history().present();
        let voice = Voice::of(project, 0).unwrap();
        let click = controller.live.click(0, &voice);
        controller.live.queue(vec![click], FORMAT);
        let file = |_: &pathos_live::session::Click| Ok((voice.clone(), "/synth.clap".into()));
        controller.live.advance(file, None);
        let mut started = controller.take_live_starts();
        assert_eq!(started.len(), 1);
        started.remove(0)
    }

    fn propose(controller: &mut Controller, command: &str) {
        let request = Request::Propose {
            summary: String::new(),
            commands: vec![command.to_owned()],
            anchor: None,
        };
        let Response::Proposed { .. } = controller.handle_request(request) else {
            panic!("not proposed");
        };
        assert!(controller.apply_proposal());
    }

    /// Playing, an agent's proposal, undo, redo and opening a project start
    /// no plugin. A plugin that is gone ends, and coming back does not start
    /// it. A new voice of a loaded plugin whose run has no thread yet starts
    /// it again with that voice, and news of another document changes
    /// nothing.
    #[test]
    fn only_a_click_starts_a_plugin() {
        let scratch = Scratch::new("only-click");
        let mut controller = with_panel(&scratch, &TWO_PLUGINS);
        let mut playback = Playback::new();
        assert!(!playback.sounds(&mut controller));
        assert_eq!(controller.load_all_count(), 2);
        loaded(&mut controller);
        assert_eq!(controller.load_all_count(), 1);
        assert_eq!(controller.plugin_label(0), "LOADING");
        assert_eq!(controller.plugin_label(1), "NOT FROZEN");
        assert!(!playback.sounds(&mut controller));
        propose(&mut controller, "set-plugin-parameter 1 3 0");
        assert!(controller.handle(Input::Key(Key::Undo)));
        assert!(controller.handle(Input::Key(Key::Redo)));
        assert!(controller.take_live_starts().is_empty());
        assert!(is_off(&controller, 1));

        assert!(controller.remove_plugin());
        assert!(is_off(&controller, 0));
        assert!(controller.handle(Input::Key(Key::Undo)));
        assert!(controller.take_live_starts().is_empty());
        assert!(is_off(&controller, 0));

        let first = loaded(&mut controller);
        propose(&mut controller, "set-plugin-parameter 0 3 0");
        let again = controller.take_live_starts();
        assert_eq!(again.len(), 1);
        assert_eq!((again[0].track, again[0].run), (0, first.run + 1));
        let voice = Voice::of(controller.editor.history().present(), 0);
        assert_eq!(Some(&again[0].voice), voice.as_ref());

        let path = scratch.0.join("song.pathos");
        controller.replace(document(&TWO_PLUGINS), path);
        assert!(controller.take_live_starts().is_empty());
        assert!(is_off(&controller, 0));
        let said = Said::Failed("old".into());
        let (document, track, run) = (again[0].document, 0, again[0].run);
        let old = LiveNews {
            document,
            track,
            run,
            said,
        };
        assert!(!controller.hear_live(old, NOW));
        let nothing = ("Not loaded".to_owned(), Vec::new());
        assert_eq!(controller.describe_live(0), nothing);
        assert!(controller.take_live_starts().is_empty());
    }

    /// `Load all` starts only the unfrozen CLAP plugins, searches first,
    /// and starts nothing without an audio device. A freeze leaves a loaded
    /// plugin, whose track says `FROZEN`.
    #[test]
    fn load_all_leaves_frozen_tracks_and_needs_a_device() {
        let scratch = Scratch::new("load-all");
        let mut controller = with_panel(&scratch, &["add-track"]);
        let mut document = frozen();
        for line in ["add-track", "set-plugin 1 clap bass", "add-track"] {
            document.edit(line.parse().unwrap()).unwrap();
        }
        controller.editor = Editor::new(document);
        assert_eq!(controller.load_all_count(), 1);
        let no_device = Err("there is no audio output: gone".to_owned());
        assert!(controller.load_all(no_device).is_none());
        let said = "cannot load the plugins: there is no audio output: gone";
        assert_eq!(controller.status(None), Some((said.into(), true)));
        assert!(controller.jobs().running().is_none());

        let job = controller.load_all(Ok(FORMAT)).unwrap();
        let off = pathos_live::session::Status::Off;
        assert_eq!(controller.live_status(0), (off, false));
        assert_eq!(controller.live_status(1), (off, true));
        assert!(!run(&mut controller, job));
        assert!(controller.take_live_starts().is_empty());
        let missing = "clap plugin bass was not found by the last search";
        assert_eq!(controller.describe_live(1).1, [missing]);

        let mut controller = with_panel(&scratch, &FROZEN);
        let start = loaded(&mut controller);
        assert_eq!(controller.load_all_count(), 0);
        let end = |format, report| LiveState::new(Box::new(NoHost), format, report);
        assert!(
            controller
                .live
                .ready(start.document, 0, start.run, 0, NOW, end)
        );
        assert_eq!(controller.plugin_label(0), "LIVE");
        assert!(controller.put(0, ready(RATE, FreezeEnd::Quiet)));
        assert_eq!(controller.plugin_label(0), "FROZEN");
        assert!(controller.take_live_starts().is_empty());
        let live = pathos_live::session::Status::Live;
        assert_eq!(controller.live_status(0).0, live);
    }

    /// A clean gesture of a live plugin becomes one edit of the project,
    /// which is not sent back to the plugin and which an undo takes back.
    /// Any other change of the plugin makes its track say `MODIFIED`.
    #[test]
    fn a_clean_gesture_of_a_live_plugin_is_one_edit() {
        use pathos_plugins::live::Change;

        let scratch = Scratch::new("gesture");
        let mut controller = with_panel(&scratch, &TWO_PLUGINS);
        let start = loaded(&mut controller);
        let end = |format, report| LiveState::new(Box::new(NoHost), format, report);
        let (document, run, number) = (start.document, start.run, start.number);
        assert!(controller.live.ready(document, 0, run, 0, NOW, end));
        let say = |change| LiveNews {
            document,
            track: 0,
            run,
            said: Said::Changed { number, change },
        };
        assert!(!controller.hear_live(say(Change::Begin(3)), NOW));
        let value = Change::Value { id: 3, value: 0.5 };
        assert!(!controller.hear_live(say(value), NOW));
        let parameters = |controller: &Controller| {
            let voice = Voice::of(controller.editor.history().present(), 0);
            voice.unwrap().parameters
        };
        assert_eq!(parameters(&controller), []);
        let end = Change::End { id: 3, value: 0.5 };
        assert!(controller.hear_live(say(end), NOW));
        let kept = pathos_core::Parameter {
            id: 3,
            value: 0.5_f64.to_bits(),
        };
        assert_eq!(parameters(&controller), [kept]);
        assert!(
            controller.take_live_starts().is_empty(),
            "nothing is sent back"
        );
        assert_eq!(controller.plugin_label(0), "LIVE");

        assert!(!controller.hear_live(say(Change::Other), NOW));
        assert_eq!(controller.plugin_label(0), "MODIFIED");
        // This run has not said whether its saves compare, so only `Keep
        // settings` keeps the change.
        let said = "Live - changed in the plugin; its saves differ, so only Keep settings keeps it";
        assert_eq!(controller.describe_live(0).0, said);

        assert!(controller.handle(Input::Key(Key::Undo)));
        assert_eq!(parameters(&controller), []);
    }

    /// Track 0's plugin, playing with a thread and comparable saves, which
    /// has listed its gain and a read-only count. Gives what its run says.
    fn listed(scratch: &Scratch) -> (Controller, impl Fn(Said) -> LiveNews) {
        use pathos_live::settled::Saves;
        use pathos_plugin_ipc::app::HostProgram;

        let mut controller = with_panel(scratch, &TWO_PLUGINS);
        let start = loaded(&mut controller);
        let (document, run) = (start.document, start.run);
        let thread = start.spawn(HostProgram::new("/nonexistent/pathos-plugin-host"), |_| {});
        controller.live_spawned(0, run, thread, NOW);
        let end = |format, report| LiveState::new(Box::new(NoHost), format, report);
        assert!(controller.live.ready(document, 0, run, 0, NOW, end));
        let say = move |said| LiveNews {
            document,
            track: 0,
            run,
            said,
        };
        assert_eq!(controller.parameters(), None);
        assert!(!controller.hear_live(say(Said::Saves(Saves::Comparable)), NOW));
        let gain = Parameter {
            id: 3,
            name: "Gain".to_owned(),
            min: 0.0,
            max: 2.0,
            default: 1.0,
            value: 1.0,
            read_only: false,
        };
        let count = Parameter {
            id: 4,
            name: "Count".to_owned(),
            read_only: true,
            ..gain.clone()
        };
        assert!(
            controller.live.asks_list(0),
            "the panel of its track is open"
        );
        let listed = Said::Parameters(Ok(vec![gain, count]));
        assert!(!controller.hear_live(say(listed), NOW));
        (controller, say)
    }

    /// `Open window` asks the live plugin of the panel's track, and `Close
    /// window` closes it.
    #[test]
    fn the_panel_opens_and_closes_the_plugins_window() {
        let scratch = Scratch::new("window");
        let (mut controller, say) = listed(&scratch);
        assert_eq!(controller.plugin_window(0), Window::Closed);
        controller.open_plugin_window();
        assert_eq!(controller.plugin_window(0), Window::Opening);
        assert!(!controller.hear_live(say(Said::Window(Ok(()))), NOW));
        assert_eq!(controller.plugin_window(0), Window::Open);
        controller.close_plugin_window();
        assert_eq!(controller.plugin_window(0), Window::Closed);
    }

    /// A link whose host never has a block ready in time.
    struct Late;

    impl pathos_plugin_ipc::ring::Link for Late {
        fn exchange(
            &mut self,
            _: &[pathos_plugin_ipc::block::Event],
            _: Option<pathos_plugin_ipc::block::Transport>,
            _: bool,
            _: &mut [pathos_plugin_ipc::block::Frame],
        ) -> pathos_plugin_ipc::ring::Played {
            use pathos_plugin_ipc::ring::{Exchanged, Played, Taken};
            let taken = Taken::Late;
            Played::Exchanged(Exchanged {
                taken,
                sent: Ok(()),
            })
        }
    }

    /// The panel changes with time while a track says `LATE`, and while a
    /// plugin that ended waits to start again, which a poll then starts.
    #[test]
    fn the_panel_follows_a_late_plugin_and_one_that_starts_again() {
        let scratch = Scratch::new("late");
        let mut controller = with_panel(&scratch, &TWO_PLUGINS);
        let start = loaded(&mut controller);
        let (document, run) = (start.document, start.run);
        let mut report = None;
        let end = |format, it: Arc<pathos_playback::live::LiveReport>| {
            report = Some(it.clone());
            LiveState::new(Box::new(NoHost), format, it)
        };
        assert!(controller.live.ready(document, 0, run, 0, NOW, end));
        controller.watch_live(NOW);
        assert!(!controller.live_changes());
        assert_eq!(controller.next_live_poll(), None);

        let mut state = LiveState::new(Box::new(Late), FORMAT, report.unwrap());
        let project = controller.editor.history().present();
        let assets = pathos_render::Assets::new();
        let score = Score::new(project, RATE, &assets).unwrap();
        let mut out = [[0.0; 2]; 512];
        state.pull(score.live(0).unwrap(), &score, 0, 0, 0, &mut out);
        controller.watch_live(NOW);
        assert_eq!(controller.plugin_label(0), "LATE");
        assert!(controller.live_changes());
        assert_eq!(controller.next_live_poll(), None);

        let later = NOW + crate::live::LATE_SHOWN;
        let ended = LiveNews {
            document,
            track: 0,
            run,
            said: Said::Ended("it crashed".into()),
        };
        assert!(controller.hear_live(ended, later));
        controller.watch_live(later);
        assert_eq!(controller.plugin_label(0), "ENDED");
        assert!(controller.live_changes());
        let (pathos_live::session::Status::Retry { at }, false) = controller.live_status(0) else {
            panic!("it does not start again");
        };
        assert!(at > later);
        assert_eq!(controller.next_live_poll(), Some(at));
        controller.poll_live(at);
        let again = controller.take_live_starts();
        assert_eq!(again.len(), 1);
        assert_eq!((again[0].track, again[0].run), (0, run + 1));
    }

    /// `Keep settings` asks the plugin of the panel's track for its change,
    /// which the project then keeps.
    #[test]
    fn keep_settings_keeps_what_the_plugin_changed() {
        let scratch = Scratch::new("keep-settings");
        let (mut controller, say, hash) = changed_live(&scratch);
        controller.keep_settings();
        assert_eq!(controller.plugin_label(0), "CHECKING");
        let captured = Said::Captured {
            ask: 1,
            number: 1,
            state: Some(hash),
        };
        assert!(controller.hear_live(say(captured), NOW));
        assert_eq!(state_of(&controller), Some(hash));
        assert_eq!(controller.plugin_label(0), "LIVE");
    }

    /// The panel lists the instruments of the last search that pass its
    /// filter.
    #[test]
    fn the_panel_lists_the_instruments_of_the_last_search() {
        let scratch = Scratch::new("choices");
        let mut controller = with_panel(&scratch, &["add-track"]);
        let plugin = |identifier: &str, name: &str| InstalledPlugin {
            format: pathos_core::PluginFormat::Clap,
            identifier: pathos_core::PluginIdentifier::new(identifier).unwrap(),
            name: name.into(),
            file: PathBuf::from(format!("/{identifier}.clap")),
            instrument: true,
        };
        let catalog = Catalog {
            plugins: vec![plugin("org.synth", "Synth"), plugin("org.piano", "Piano")],
            problems: Vec::new(),
        };
        assert!(controller.choices().is_empty(), "nothing was searched");
        controller.jobs = Jobs::with_catalog(nowhere(), catalog);
        let names = |controller: &Controller| {
            let choices = controller.choices().into_iter();
            choices.map(|it| it.plugin.name).collect::<Vec<_>>()
        };
        assert_eq!(names(&controller), ["Synth", "Piano"]);
        controller.filter(Some('p'));
        assert_eq!(names(&controller), ["Piano"]);
        controller.close_panel();
        assert!(controller.choices().is_empty());
    }

    /// The header of a track that is frozen says how far the freeze is.
    #[test]
    fn a_freezing_track_says_how_far_its_freeze_is() {
        let label = |progress| freezing_label(progress);
        assert_eq!(label(None), "FREEZING");
        assert_eq!(label(Some(FreezeProgress::Scanning)), "FREEZING");
        assert_eq!(label(Some(FreezeProgress::Loading)), "FREEZING");
        let rendering = Some(FreezeProgress::Rendering(42));
        assert_eq!(label(rendering), "FREEZING 42%");
        assert_eq!(label(Some(FreezeProgress::Saving)), "SAVING");
        assert_eq!(label(Some(FreezeProgress::Checking)), "SAVING");
    }

    /// The values that the panel shows of the parameters of track 0's plugin.
    fn shown(controller: &Controller) -> Vec<(u32, f64)> {
        let shown = controller.parameters().unwrap().unwrap();
        shown.iter().map(|it| (it.id, it.value)).collect()
    }

    /// A drag of a parameter's slider is heard while it moves, and becomes
    /// one edit when it is let go, which an undo takes back. A drag that
    /// `Escape` ends, or that ends where it began, makes no edit. The panel
    /// shows the dragged value, then the project's.
    #[test]
    fn a_drag_of_a_parameter_is_one_edit() {
        let scratch = Scratch::new("slide");
        let (mut controller, _) = listed(&scratch);
        assert_eq!(shown(&controller), [(3, 1.0), (4, 1.0)]);
        let list = controller.parameters().unwrap().unwrap();
        assert!(!controller.begin_slide(&list[1], 10.0), "read-only");
        assert!(!controller.sliding());
        let gain = &list[0];
        assert!(controller.begin_slide(gain, 10.0));
        assert!(controller.sliding());
        assert!(controller.slide_to(10.0 + editor::SLIDER_WIDTH / 4.0));
        assert!(!controller.slide_to(10.0 + editor::SLIDER_WIDTH / 4.0));
        assert_eq!(shown(&controller), [(3, 1.5), (4, 1.0)]);
        assert_eq!(controller.editor.history().undo_depth(), 4);
        let escape = controller.route_key("escape", false, false, None);
        assert_eq!(escape, Some(Action::CancelSlide));
        assert!(controller.end_slide());
        assert!(!controller.sliding());
        assert_eq!(controller.editor.history().undo_depth(), 5);
        let value = |controller: &Controller| {
            let voice = Voice::of(controller.editor.history().present(), 0).unwrap();
            voice
                .parameters
                .iter()
                .map(|it| (it.id, f64::from_bits(it.value)))
                .collect::<Vec<_>>()
        };
        assert_eq!(value(&controller), [(3, 1.5)]);
        assert_eq!(shown(&controller), [(3, 1.5), (4, 1.0)]);
        assert!(controller.take_live_starts().is_empty(), "no restart");

        assert!(controller.begin_slide(gain, 10.0));
        assert!(controller.slide_to(0.0));
        controller.cancel_slide();
        assert!(!controller.sliding());
        assert_eq!(value(&controller), [(3, 1.5)]);
        assert!(
            controller.take_live_starts().is_empty(),
            "the project has a value"
        );
        assert_eq!(
            controller.route_key("escape", false, false, None),
            Some(Action::ClosePanel)
        );

        assert!(controller.begin_slide(&shown_gain(&controller), 10.0));
        assert!(!controller.end_slide(), "it did not move");
        // The undo of the first value of a parameter loads the whole voice
        // again, which the plugin lists anew.
        assert!(controller.handle(Input::Key(Key::Undo)));
        assert_eq!(value(&controller), []);
        assert_eq!(controller.take_live_starts().len(), 1);
        assert_eq!(controller.parameters(), None);
    }

    /// A value that the window previews reaches the plugin: one whose run
    /// has no thread yet starts again with it. `Escape` takes the plugin
    /// back to the project's voice.
    #[test]
    fn a_previewed_value_reaches_the_plugin_and_escape_takes_it_back() {
        use pathos_live::settled::Saves;

        let scratch = Scratch::new("preview");
        let mut controller = with_panel(&scratch, &TWO_PLUGINS);
        let start = loaded(&mut controller);
        let (document, run) = (start.document, start.run);
        let end = |format, report| LiveState::new(Box::new(NoHost), format, report);
        assert!(controller.live.ready(document, 0, run, 0, NOW, end));
        let saves = LiveNews {
            document,
            track: 0,
            run,
            said: Said::Saves(Saves::Comparable),
        };
        controller.hear_live(saves, NOW);
        assert!(controller.take_live_starts().is_empty());

        controller.preview_parameter(0, 3, 0.5);
        let restarted = controller.take_live_starts();
        let dragged = pathos_core::Parameter {
            id: 3,
            value: 0.5_f64.to_bits(),
        };
        let parameters: Vec<_> = restarted
            .iter()
            .map(|it| it.voice.parameters.clone())
            .collect();
        assert_eq!(parameters, [vec![dragged]]);

        controller.cancel_parameter_slide(0);
        let restarted = controller.take_live_starts();
        let parameters: Vec<_> = restarted
            .iter()
            .map(|it| it.voice.parameters.clone())
            .collect();
        assert_eq!(parameters, [vec![]]);
    }

    fn shown_gain(controller: &Controller) -> Parameter {
        controller.parameters().unwrap().unwrap().remove(0)
    }

    /// The filter of the panel lists the parameters with its text in their
    /// names. A plugin that cannot save its state takes no drag, and the
    /// list of an old run is not kept.
    #[test]
    fn the_panel_filters_the_parameters_and_a_plugin_without_state_takes_no_drag() {
        use pathos_live::settled::Saves;

        let scratch = Scratch::new("slide-filter");
        let (mut controller, say) = listed(&scratch);
        let gain = shown_gain(&controller);
        for typed in "GA".chars() {
            controller.filter(Some(typed));
        }
        assert_eq!(shown(&controller), [(3, 1.0)]);
        controller.filter(Some('x'));
        assert_eq!(shown(&controller), []);

        let failed = Saves::Failed("the plugin has no state".to_owned());
        assert!(!controller.hear_live(say(Said::Saves(failed)), NOW));
        let fixed = Fixed::CannotSave("the plugin has no state".to_owned());
        assert_eq!(controller.editable(0), Err(fixed));
        assert!(!controller.begin_slide(&gain, 10.0));

        let old = LiveNews {
            run: 99,
            ..say(Said::Parameters(Err("old".to_owned())))
        };
        assert!(!controller.hear_live(old, NOW));
        let failed = say(Said::Parameters(Err("it hung".to_owned())));
        assert!(!controller.hear_live(failed, NOW));
        assert_eq!(controller.parameters(), Some(Err("it hung".to_owned())));
    }

    /// Track 0's plugin of a saved project, ready and with comparable saves,
    /// which has changed something that one value cannot say. Gives what
    /// its run says next, and the state that a capture of it stores.
    fn changed_live(scratch: &Scratch) -> (Controller, impl Fn(Said) -> LiveNews, ContentHash) {
        use pathos_live::settled::Saves;
        use pathos_plugins::live::Change;

        let mut controller = with_panel(scratch, &TWO_PLUGINS);
        let start = loaded(&mut controller);
        let end = |format, report| LiveState::new(Box::new(NoHost), format, report);
        let (document, run) = (start.document, start.run);
        assert!(controller.live.ready(document, 0, run, 0, NOW, end));
        let say = move |said| LiveNews {
            document,
            track: 0,
            run,
            said,
        };
        assert!(!controller.hear_live(say(Said::Saves(Saves::Comparable)), NOW));
        let number = start.number;
        let other = Said::Changed {
            number,
            change: Change::Other,
        };
        assert!(!controller.hear_live(say(other), NOW));
        assert_eq!(controller.plugin_label(0), "MODIFIED");
        let state = plugin_state();
        controller
            .saved
            .folder()
            .unwrap()
            .store_state(&state)
            .unwrap();
        let hash = ContentHash::from_bytes(state.id().to_bytes());
        (controller, say, hash)
    }

    fn state_of(controller: &Controller) -> Option<ContentHash> {
        let project = controller.editor.history().present();
        project.plugin(0).and_then(|plugin| plugin.state)
    }

    /// A save writes the project, asks the live plugin for its change, and
    /// writes the project again with it. Until then, closing the window
    /// asks first.
    #[test]
    fn a_save_keeps_what_a_live_plugin_changed() {
        let scratch = Scratch::new("live-save");
        let (mut controller, say, hash) = changed_live(&scratch);
        assert!(controller.needs_close_confirmation());
        let path = scratch.0.join("song.pathos");
        assert!(controller.save_to(path.clone()));
        assert!(controller.saving_live());
        assert_eq!(controller.plugin_label(0), "CHECKING");
        assert!(controller.needs_close_confirmation());
        // Other news does not end the save that waits for the capture.
        assert!(!controller.hear_live(say(Said::Parameters(Ok(Vec::new()))), NOW));
        assert!(controller.saving_live());

        let captured = Said::Captured {
            ask: 1,
            number: 1,
            state: Some(hash),
        };
        assert!(controller.hear_live(say(captured), NOW));
        assert!(!controller.saving_live());
        assert_eq!(state_of(&controller), Some(hash));
        assert!(!controller.needs_close_confirmation());
        assert_eq!(
            controller.status(None),
            Some((format!("Saved {}", path.display()), false))
        );
        let opened = file::open(&path).unwrap();
        let plugin = opened.history().present().plugin(0).copied();
        assert_eq!(plugin.and_then(|plugin| plugin.state), Some(hash));
    }

    /// A save does not take the redo away to keep a plugin's change: it says
    /// which plugin's changes it did not keep, and the window still asks
    /// before it closes.
    #[test]
    fn a_save_names_the_plugins_whose_changes_it_did_not_keep() {
        let scratch = Scratch::new("live-save-redo");
        let (mut controller, say, hash) = changed_live(&scratch);
        assert!(controller.handle(Input::Key(Key::AddTrack)));
        assert!(controller.handle(Input::Key(Key::Undo)));
        let path = scratch.0.join("song.pathos");
        assert!(controller.save_to(path.clone()));
        let captured = Said::Captured {
            ask: 1,
            number: 1,
            state: Some(hash),
        };
        assert!(!controller.hear_live(say(captured), NOW));
        assert!(!controller.saving_live());
        assert_eq!(state_of(&controller), None);
        let said = format!(
            "saved {}, but not the changes in the plugins of Track 1; Keep settings keeps them",
            path.display()
        );
        assert_eq!(controller.status(None), Some((said, true)));
        assert!(controller.needs_close_confirmation());
        assert!(!controller.finish_save());
        assert!(!controller.can_open());
    }

    /// A freeze first keeps what the live plugin changed, and only then
    /// freezes, with it.
    #[test]
    fn a_freeze_keeps_what_a_live_plugin_changed_first() {
        let scratch = Scratch::new("live-freeze");
        let (mut controller, say, hash) = changed_live(&scratch);
        assert!(controller.freeze(Some(RATE)).is_none());
        let keeping = "Keeping the changes in the plugin of Track 1 before the freeze";
        assert_eq!(controller.status(None), Some((keeping.into(), false)));
        assert!(controller.take_job().is_none());
        let captured = Said::Captured {
            ask: 1,
            number: 1,
            state: Some(hash),
        };
        assert!(controller.hear_live(say(captured), NOW));
        assert_eq!(state_of(&controller), Some(hash));
        assert!(controller.take_job().is_some(), "no freeze");
        let running = controller.jobs().running().map(|(kind, _)| kind);
        assert_eq!(running, Some(JobKind::Freeze { track: 0 }));
        assert!(controller.take_job().is_none());
    }

    /// A freeze whose plugin's changes cannot be kept does not freeze the
    /// project's settings by itself: the user chooses `Keep settings` or
    /// `Use project settings`, which starts the plugin again without them.
    #[test]
    fn a_freeze_does_not_freeze_other_settings_than_the_plugin_has() {
        let scratch = Scratch::new("live-freeze-failed");
        let (mut controller, say, _) = changed_live(&scratch);
        assert!(controller.freeze(Some(RATE)).is_none());
        let failed = Said::NotCaptured {
            ask: 1,
            reason: "the plugin could not save its state".into(),
        };
        assert!(!controller.hear_live(say(failed), NOW));
        assert!(controller.take_job().is_none());
        let said = "cannot freeze Track 1: Live - changed in the plugin, not kept: \
                    the plugin could not save its state; Keep settings, or Use project \
                    settings to freeze without the changes";
        assert_eq!(controller.status(None), Some((said.into(), true)));
        assert!(controller.can_freeze_without_changes(0));
        assert!(controller.live_unkept(0).is_some());

        assert!(
            controller.use_project_settings(Some(RATE)).is_some(),
            "no freeze"
        );
        let running = controller.jobs().running().map(|(kind, _)| kind);
        assert_eq!(running, Some(JobKind::Freeze { track: 0 }));
        assert!(!controller.can_freeze_without_changes(0));
        let restarted = controller.take_live_starts();
        assert_eq!(restarted.len(), 1);
        assert_eq!(controller.live_unkept(0), None);
    }

    /// `Unload` of a plugin with changes that the project lacks says so
    /// first, and discards them only at a second click.
    #[test]
    fn unload_asks_before_it_discards_a_plugins_changes() {
        let scratch = Scratch::new("live-unload");
        let (mut controller, _, _) = changed_live(&scratch);
        assert!(!controller.unload());
        let said = "the plugin of Track 1 changed what the project does not have; \
                    Keep settings keeps it, Unload again discards it";
        assert_eq!(controller.status(None), Some((said.into(), true)));
        assert!(controller.live_unkept(0).is_some());
        assert!(controller.unload());
        assert!(is_off(&controller, 0));
        assert!(!controller.needs_close_confirmation());
    }

    #[test]
    fn a_proposal_is_applied_only_while_the_project_is_as_it_was() {
        let mut controller = Controller::default();
        let lines = ["add-track".to_string(), "add-clip 0 0 3840".to_string()];
        controller
            .proposals
            .propose(
                controller.editor.document(),
                &controller.saved,
                String::new(),
                &lines,
            )
            .unwrap();
        assert!(controller.apply_proposal());
        assert_eq!(
            controller.editor.document().save(),
            "add-track\nadd-clip 0 0 3840\n"
        );
        assert_eq!(controller.editor.rejected(), None);

        controller
            .proposals
            .propose(
                controller.editor.document(),
                &controller.saved,
                String::new(),
                &lines[..1],
            )
            .unwrap();
        controller.handle(Input::Key(pathos_window::editor::Key::AddTrack));
        // The new track made the proposal stale.
        assert!(!controller.apply_proposal());
        assert_eq!(controller.editor.history().present().track_count(), 2);
    }

    #[test]
    fn a_proposal_whose_references_are_wrong_is_not_applied() {
        struct Right;
        impl pathos_agent::Folder for Right {
            fn project(&self) -> Option<PathBuf> {
                None
            }

            fn check(&self, _: &[pathos_core::Reference]) -> Result<(), String> {
                Ok(())
            }
        }
        let mut controller = Controller::default();
        let state = format!("set-plugin-state 0 {}", "a".repeat(64));
        let lines = ["add-track", "set-plugin 0 clap synth", &state].map(String::from);
        controller
            .proposals
            .propose(controller.editor.document(), &Right, String::new(), &lines)
            .unwrap();
        controller.handle(Input::Key(pathos_window::editor::Key::Redo));
        assert_eq!(
            controller.editor.rejected(),
            Some(pathos_core::EditError::NothingToRedo)
        );
        assert!(!controller.apply_proposal());
        assert!(matches!(
            controller.notice,
            Some(Notice::Failed(ref msg)) if msg.starts_with("save the project first")
        ));
        assert_eq!(controller.editor.document(), &Document::default());
        assert_eq!(controller.editor.rejected(), None);
    }

    #[test]
    fn a_rejected_add_clip_does_not_select_a_clip_created_later_with_that_id() {
        use pathos_window::layout::{BEAT_WIDTH, HEADER_WIDTH, LANE_HEIGHT, lane_top};
        let in_lane = |track, beats: f32| {
            (
                HEADER_WIDTH + beats * BEAT_WIDTH,
                lane_top(track) + LANE_HEIGHT / 2.0,
            )
        };
        let mut controller = Controller::default();
        controller.handle(Input::Key(pathos_window::editor::Key::AddTrack));
        let (x, y) = in_lane(0, 4.0);
        controller.handle(Input::Down { x, y, clicks: 2 });
        controller.handle(Input::Up { x, y });
        assert_eq!(controller.editor.selected(), Some(0));
        let (x, y) = in_lane(0, 0.5);
        controller.handle(Input::Down { x, y, clicks: 1 });
        controller.handle(Input::Up { x, y });
        assert_eq!(controller.editor.selected(), None);

        let (x, y) = in_lane(0, 2.0);
        assert!(!controller.handle(Input::Down { x, y, clicks: 2 }));
        assert_eq!(
            controller.editor.rejected(),
            Some(pathos_core::EditError::Overlap)
        );
        assert_eq!(controller.editor.selected(), None);

        let lines = ["add-clip 0 7680 3840".to_string()];
        controller
            .proposals
            .propose(
                controller.editor.document(),
                &controller.saved,
                "second clip".into(),
                &lines,
            )
            .unwrap();
        assert!(controller.apply_proposal());
        assert_eq!(controller.editor.history().present().clips().len(), 2);
        assert_eq!(controller.editor.selected(), None);
    }

    /// A link to a host that has ended.
    struct NoHost;

    impl pathos_plugin_ipc::ring::Link for NoHost {
        fn exchange(
            &mut self,
            _: &[pathos_plugin_ipc::block::Event],
            _: Option<pathos_plugin_ipc::block::Transport>,
            _: bool,
            _: &mut [pathos_plugin_ipc::block::Frame],
        ) -> pathos_plugin_ipc::ring::Played {
            pathos_plugin_ipc::ring::Played::Ended
        }
    }
}
