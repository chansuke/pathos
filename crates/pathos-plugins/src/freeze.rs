//! Freezing a track. The window makes a [`FreezeRequest`], which holds
//! everything that the work needs. The result is a [`FrozenTrack`], and only
//! [`FrozenTrack::ready`] gives its edit, if it still fits the document.

use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pathos_assets::{AssetFolder, InvalidAsset};
use pathos_core::{
    Command, ContentHash, Document, Edit, EditError, PluginFormat, Project, Reference,
};
use pathos_folder::FolderError;
use pathos_plugin_ipc::app::{HostError, OfflineError};
use pathos_render::{Audio, AudioError};

use crate::find::{ScanError, ScanProblem};

mod plan;
mod played;
#[cfg(test)]
pub(crate) mod traces;
mod worker;

pub use plan::FreezeEnd;
use plan::PlanError;
pub use played::Played;
pub use worker::{FreezeDone, FreezeLimits, FreezeProgress, freeze};
pub(crate) use worker::{Voice, parameters};

/// The rate at which plugins render. It does not depend on an audio device,
/// so a project is frozen the same way on every machine.
pub const FREEZE_RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("it is not 0");

// A state that the folder accepts fits in a message to the host.
const _: () = assert!(pathos_assets::MAX_STATE_BYTES == pathos_plugin_ipc::message::MAX_BODY);

/// What a plugin was asked when it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Load,
    State,
    Parameters,
    Activate,
    /// Counted with the latency of the plugin.
    Render {
        frame: u64,
    },
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load => write!(f, "cannot load it"),
            Self::State => write!(f, "cannot load its state"),
            Self::Parameters => write!(f, "cannot set its parameters"),
            Self::Activate => write!(f, "cannot prepare it"),
            Self::Render { frame } => write!(f, "cannot render it from frame {frame} on"),
        }
    }
}

#[derive(Debug)]
pub enum PluginFailure {
    Host(HostError),
    Block(OfflineError),
    /// The file that was chosen for it is gone.
    Gone,
    /// A larger latency could take all memory or hours.
    Latency {
        seconds: f64,
        most: Duration,
    },
}

impl fmt::Display for PluginFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(error) => error.fmt(f),
            Self::Block(error) => error.fmt(f),
            Self::Gone => write!(f, "its file is gone"),
            Self::Latency { seconds, most } => write!(
                f,
                "its latency is {seconds:.3} s, and at most {} s are supported",
                most.as_secs_f64()
            ),
        }
    }
}

/// Why there is no freeze, for the user.
#[derive(Debug)]
pub enum FreezeError {
    NoPlugin,
    /// The project was never saved, so it has no folder for the audio.
    Unsaved,
    /// There is no host for plugins of this format.
    Format(PluginFormat),
    /// A parameter has a value that is infinite or not a number.
    Parameter {
        id: u32,
        value: f64,
    },
    TooManyParameters(usize),
    /// The last note ends after the longest freeze.
    TooLong(Duration),
    TooManyNotes,
    /// The project refuses to play the track alone.
    Edit(EditError),
    Scan(ScanError),
    NotFound {
        format: PluginFormat,
        identifier: String,
        folders: Vec<PathBuf>,
        problems: Vec<ScanProblem>,
    },
    /// The program that loads plugins does not start.
    Host {
        program: PathBuf,
        error: HostError,
    },
    Plugin {
        identifier: String,
        file: PathBuf,
        step: Step,
        failure: PluginFailure,
    },
    /// There is no memory for the sound.
    Memory,
    Sound(InvalidAsset),
    Store {
        folder: PathBuf,
        error: io::Error,
    },
    /// The folder does not have the state of the plugin, or the asset that
    /// was just stored.
    Folder(FolderError),
    /// The sound needs too much memory to be converted to this rate.
    TooLargeToPlay(NonZeroU32),
    Audio(AudioError),
    Cancelled,
    Io(io::Error),
}

impl FreezeError {
    fn of_plan(error: PlanError, total: Duration) -> Self {
        match error {
            PlanError::TooLong => Self::TooLong(total),
            PlanError::TooManyNotes => Self::TooManyNotes,
            PlanError::Edit(error) => Self::Edit(error),
        }
    }
}

impl fmt::Display for FreezeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPlugin => write!(f, "the track has no plugin"),
            Self::Unsaved => write!(f, "save the project before freezing"),
            Self::Format(format) => write!(
                f,
                "{format} plugins cannot be loaded yet; this version can freeze only CLAP plugins"
            ),
            Self::Parameter { id, value } => {
                write!(f, "parameter {id} of the plugin cannot be {value}")
            }
            Self::TooManyParameters(count) => {
                write!(
                    f,
                    "the plugin has values for {count} parameters, which are too many"
                )
            }
            Self::TooLong(most) => write!(
                f,
                "its last note ends after {} s, the longest freeze",
                most.as_secs_f64()
            ),
            Self::TooManyNotes => write!(f, "it has too many notes"),
            Self::Edit(error) => error.fmt(f),
            Self::Scan(error) => error.fmt(f),
            Self::NotFound {
                format,
                identifier,
                folders,
                problems,
            } => {
                let folders: Vec<_> = folders.iter().map(|it| it.display().to_string()).collect();
                write!(
                    f,
                    "{format} plugin {identifier} was not found in {}",
                    folders.join(", ")
                )?;
                if let Some((first, rest)) = problems.split_first() {
                    write!(f, " ({first}")?;
                    if !rest.is_empty() {
                        write!(f, ", and {} more problems", rest.len())?;
                    }
                    write!(f, ")")?;
                }
                Ok(())
            }
            Self::Host { program, error } => write!(f, "{}: {error}", program.display()),
            Self::Plugin {
                identifier,
                file,
                step,
                failure,
            } => write!(f, "{identifier} in {}: {step}: {failure}", file.display()),
            Self::Memory => write!(f, "there is not enough memory for the sound"),
            Self::Sound(error) => error.fmt(f),
            Self::Store { folder, error } => {
                write!(f, "cannot store the sound in {}: {error}", folder.display())
            }
            Self::Folder(error) => error.fmt(f),
            Self::TooLargeToPlay(rate) => write!(
                f,
                "the sound is too long to be converted to {rate} Hz: choose a lower sample rate \
                 for the audio device"
            ),
            Self::Audio(error) => error.fmt(f),
            Self::Cancelled => write!(f, "it was cancelled"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for FreezeError {}

impl From<ScanError> for FreezeError {
    fn from(error: ScanError) -> Self {
        match error {
            ScanError::Cancelled => Self::Cancelled,
            error => Self::Scan(error),
        }
    }
}

impl From<InvalidAsset> for FreezeError {
    fn from(error: InvalidAsset) -> Self {
        Self::Sound(error)
    }
}

impl From<FolderError> for FreezeError {
    fn from(error: FolderError) -> Self {
        Self::Folder(error)
    }
}

impl From<AudioError> for FreezeError {
    fn from(error: AudioError) -> Self {
        Self::Audio(error)
    }
}

/// Whether `track` can be frozen, as far as the project and its folder show.
/// This is fast, so the window can ask it for each frame that it draws.
pub fn check(
    project: &Project,
    track: u64,
    folder: Option<&AssetFolder>,
) -> Result<(), FreezeError> {
    let plugin = project.plugin(track).ok_or(FreezeError::NoPlugin)?;
    if plugin.format != PluginFormat::Clap {
        return Err(FreezeError::Format(plugin.format));
    }
    folder.map(drop).ok_or(FreezeError::Unsaved)
}

/// What to freeze, all of it from one moment, so that the sound, its folder
/// and the document that it was made for cannot be mixed up.
#[derive(Debug)]
pub struct FreezeRequest {
    track: u64,
    project: Project,
    played: Played,
    /// The edits of the document.
    edits: usize,
    folder: AssetFolder,
    playback_rate: Option<NonZeroU32>,
}

impl FreezeRequest {
    /// Freezes `track` of `document` as it is now. `folder` is where its
    /// assets are kept. `playback_rate` is the rate for which to prepare the
    /// audio, which changes nothing of what is rendered and stored.
    pub fn new(
        document: &Document,
        track: u64,
        folder: Option<AssetFolder>,
        playback_rate: Option<NonZeroU32>,
    ) -> Result<Self, FreezeError> {
        let project = document.history().present();
        check(project, track, folder.as_ref())?;
        let played = Played::of(project, track).ok_or(FreezeError::NoPlugin)?;
        Ok(Self {
            track,
            project: project.clone(),
            played,
            edits: document.edits().len(),
            folder: folder.ok_or(FreezeError::Unsaved)?,
            playback_rate,
        })
    }

    pub fn track(&self) -> u64 {
        self.track
    }

    /// The result, once its asset is in the folder and was checked there.
    pub(crate) fn finished(
        self,
        hash: ContentHash,
        command: Command,
        playback: Option<Arc<Audio>>,
        end: FreezeEnd,
    ) -> FrozenTrack {
        FrozenTrack {
            track: self.track,
            played: self.played,
            edits: self.edits,
            folder: self.folder,
            ready: Ready {
                edit: Some(Edit::Apply(command)),
                hash,
                playback,
                end,
            },
        }
    }
}

/// A frozen track, whose asset is stored and was checked. It is not in the
/// document yet, which can have changed since the request.
#[derive(Debug)]
pub struct FrozenTrack {
    track: u64,
    played: Played,
    edits: usize,
    folder: AssetFolder,
    ready: Ready,
}

/// How a frozen track gets into its document.
#[derive(Debug)]
pub struct Ready {
    /// The freeze, or nothing if the track has this very asset already.
    pub edit: Option<Edit>,
    pub hash: ContentHash,
    /// The audio of the asset at the rate of the request, if it had one.
    pub playback: Option<Arc<Audio>>,
    pub end: FreezeEnd,
}

/// Why a frozen track is not put into the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleFreeze {
    /// The project has another folder, which does not have the asset.
    FolderChanged,
    /// The track would not play this any more.
    TrackChanged,
    /// The edit would remove steps of redo that came up meanwhile.
    WouldClearRedo,
}

impl fmt::Display for StaleFreeze {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FolderChanged => "the project was saved elsewhere meanwhile",
            Self::TrackChanged => "its notes, tempo or plugin changed meanwhile",
            Self::WouldClearRedo => "it would remove the edits that were undone meanwhile",
        })
    }
}

impl std::error::Error for StaleFreeze {}

impl FrozenTrack {
    /// How to put it into `document`, whose folder is `folder` now, if it
    /// still fits. The caller makes sure that the document is the one of the
    /// request: another one can have the same tracks. This reads no file,
    /// since the asset was checked after it was stored.
    ///
    /// The track must play exactly what was rendered. An edit clears redo, so
    /// there is none if an undo since the request left something to redo.
    /// What could be redone before is lost as with each edit.
    pub fn ready(
        self,
        document: &Document,
        folder: Option<&AssetFolder>,
    ) -> Result<Ready, StaleFreeze> {
        if !folder.is_some_and(|folder| is_same(folder.path(), self.folder.path())) {
            return Err(StaleFreeze::FolderChanged);
        }
        let project = document.history().present();
        // The edits of a document only grow.
        let edits = document.edits().get(self.edits..);
        let (Some(edits), true) = (edits, Played::of(project, self.track) == Some(self.played))
        else {
            return Err(StaleFreeze::TrackChanged);
        };
        let mut ready = self.ready;
        let freeze = project.plugin(self.track).and_then(|plugin| plugin.freeze);
        ready.edit = ready
            .edit
            .filter(|edit| edit.reference() != freeze.map(Reference::Asset));
        let undone = edits.contains(&Edit::Undo) && document.history().redo_depth() > 0;
        if ready.edit.is_some() && undone {
            return Err(StaleFreeze::WouldClearRedo);
        }
        Ok(ready)
    }
}

/// Whether two paths are the same from the working directory.
fn is_same(a: &Path, b: &Path) -> bool {
    let absolute = std::path::absolute::<&Path>;
    absolute(a).is_ok_and(|a| absolute(b).is_ok_and(|b| a == b))
}

#[cfg(test)]
mod tests;
