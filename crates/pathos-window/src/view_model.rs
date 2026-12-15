//! Pure serializable view models and runtime snapshots for the pathos window.

use std::path::PathBuf;

use pathos_core::{PPQ, Tick};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::saved::SavedState;

/// The ticks of a bar, as the ruler counts them.
const BAR: u64 = 4 * PPQ;

/// The outcome of the last save, open or freeze, shown until the next
/// accepted edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Notice {
    Saved(PathBuf),
    Frozen(String),
    Failed(String),
}

/// Where a finding of a review points on the timeline (ADR 36).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnchorView {
    pub track: Option<u64>,
    pub start: Tick,
    pub end: Tick,
}

/// Where a finding is, as the window names tracks and bars.
pub fn anchor_label(anchor: &AnchorView) -> String {
    let place = match anchor.track {
        Some(track) => format!("Track {}", track + 1),
        None => "Master".into(),
    };
    let (first, last) = (anchor.start / BAR + 1, (anchor.end - 1) / BAR + 1);
    if first == last {
        format!("{place}, bar {first}")
    } else {
        format!("{place}, bars {first} to {last}")
    }
}

/// The oldest pending proposal shown in the window (ADR 35, ADR 36).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProposalView {
    pub summary: String,
    pub changes: Vec<String>,
    pub anchor: Option<AnchorView>,
    pub has_commands: bool,
    pub pending: usize,
}

/// The panel for the plugin of a track (ADR 41).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginPanel {
    pub track: u64,
    /// The panel lists the instruments with this text in their name or
    /// identifier, in any case.
    pub filter: String,
}

/// An instrument listed in the plugin panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginChoiceView {
    pub format: String,
    pub identifier: String,
    pub name: String,
    pub file: PathBuf,
    /// In how many files it was found. The first one is used.
    pub copies: usize,
}

/// The plugin's own window, as its live run last reported it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum PluginWindowView {
    #[default]
    Closed,
    Opening,
    Open,
    Failed(String),
}

/// Whether a track's live plugin is running, waiting to restart, or off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum LiveStatusView {
    #[default]
    Off,
    Starting,
    Live,
    Waiting,
    Failed,
}

/// Unkept changes reported by a live plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum LiveUnkeptView {
    Waiting,
    Offered,
    Other,
}

/// Why a live plugin's parameters cannot be dragged from the panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum EditableErrorView {
    NotLive,
    CannotSave(String),
}

/// A parameter of a live plugin shown in the panel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ParameterView {
    pub id: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub value: f64,
    pub read_only: bool,
}

/// The live-plugin state of the track currently shown in the plugin panel.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LiveTrackView {
    pub status: LiveStatusView,
    pub queued: bool,
    pub said: String,
    pub errors: Vec<String>,
    pub cannot_load: Option<String>,
    pub window: PluginWindowView,
    pub unkept: Option<LiveUnkeptView>,
    pub can_freeze_without_changes: bool,
    pub load_all_count: usize,
    /// Why the plugin's parameters cannot be dragged, or `None` when editable.
    pub fixed: Option<EditableErrorView>,
    pub parameters: Option<Result<Vec<ParameterView>, String>>,
    pub cannot_freeze: Option<String>,
    pub chosen_file: Option<PathBuf>,
    pub has_live_format: bool,
}

/// Snapshot of plugin jobs, catalog, and live runs synced from the runner.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginsSnapshot {
    /// Header badge label for each track (`PLUGIN`, `NOT FROZEN`, `FROZEN`, `LIVE`, `LATE`, ...).
    pub track_labels: Vec<String>,
    pub catalog_searched: bool,
    pub choices: Vec<PluginChoiceView>,
    pub scan_problems: Vec<String>,
    pub job_running: bool,
    pub job_ending: bool,
    pub job_label: Option<String>,
    pub live_track: Option<LiveTrackView>,
    pub has_unsaved_live: bool,
    pub live_animating: bool,
    pub next_live_poll_ms: Option<u64>,
}

/// Snapshot of audio output state synced from the runner.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AudioSnapshot {
    pub error: Option<String>,
    pub sample_rate: Option<u32>,
    pub playing: bool,
    pub frame: u64,
}

/// State updates returned by the runtime runner after carrying out side effects.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeSync {
    /// Edits applied on the runtime side (e.g. proposal, freeze, live plugin gesture/state).
    pub applied_edits: Vec<String>,
    /// Whether `applied_edits` came from an agent proposal (which must not select clips or scroll).
    pub preserve_view: bool,
    /// Full document trace when opening a file replaces the current document.
    pub replaced_document: Option<String>,
    /// Updated saved-file metadata, when file state changed.
    pub saved: Option<SavedState>,
    /// Optional replacement of `notice` (`Some(None)` clears it; `Some(Some(n))` sets it).
    pub notice: Option<Option<Notice>>,
    /// Why playback cannot build a snapshot, or `None` when playable.
    pub unplayable: Option<String>,
    /// Replacement of `looping` when opening a new document clears it.
    pub clear_looping: bool,
    /// Replacement of `panel` when opening a new document clears it.
    pub clear_panel: bool,
    /// Updated proposal view.
    pub proposal: Option<ProposalView>,
    /// Updated plugins snapshot.
    pub plugins: PluginsSnapshot,
    /// Updated audio snapshot.
    pub audio: AudioSnapshot,
    /// Whether a save is still waiting for live plugin captures.
    pub saving_live: bool,
    /// Whether a completed save finished with nothing left unsaved (used by close-after-save).
    pub save_completed: bool,
    /// A terminal save failure (including live changes left unsaved).
    #[serde(default)]
    pub save_failed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bar of 4/4, written here so that the tests do not take the code's.
    const BAR: u64 = 4 * PPQ;

    #[test]
    fn an_anchor_is_named_by_its_track_and_bars() {
        let anchor = |track, start, end| AnchorView { track, start, end };
        assert_eq!(anchor_label(&anchor(Some(0), 0, BAR)), "Track 1, bar 1");
        assert_eq!(
            anchor_label(&anchor(None, BAR + PPQ, 3 * BAR + 1)),
            "Master, bars 2 to 4"
        );
    }

    #[test]
    fn anchor_label_handles_one_tick_ranges_and_exact_bar_boundaries() {
        let anchor = |track, start, end| AnchorView { track, start, end };
        // Single-tick ranges at bar start, bar end, and next bar start.
        assert_eq!(anchor_label(&anchor(Some(0), 0, 1)), "Track 1, bar 1");
        assert_eq!(
            anchor_label(&anchor(Some(1), BAR - 1, BAR)),
            "Track 2, bar 1"
        );
        assert_eq!(anchor_label(&anchor(None, BAR, BAR + 1)), "Master, bar 2");
        // Crossing a bar boundary by one tick spans both bars.
        assert_eq!(
            anchor_label(&anchor(Some(0), BAR - 1, BAR + 1)),
            "Track 1, bars 1 to 2"
        );
        // Exact multi-bar range ends inclusively at the last bar covered.
        assert_eq!(
            anchor_label(&anchor(None, 0, 2 * BAR)),
            "Master, bars 1 to 2"
        );
        assert_eq!(
            anchor_label(&anchor(Some(2), BAR, 2 * BAR)),
            "Track 3, bar 2"
        );
    }
}
