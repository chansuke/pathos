//! The assets and plugin states that the edits of a project refer to, in the
//! folder beside its file (ADR 40, ADR 41).
//!
//! The core knows them by their hashes and reads no files, and
//! `pathos-assets` knows nothing of the project. This crate converts between
//! the hashes of the two, and nothing else does. A project that was never
//! saved has no folder, so nothing can refer to one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;

use pathos_assets::{
    Asset, AssetError, AssetFolder, AssetId, Channels, PluginState, StateError, StateId,
};
use pathos_core::{AssetRef, Command, ContentHash, Project, Reference};
use pathos_render::{Assets, Audio, AudioError, Samples};

/// Why the folder of a project cannot give what an edit refers to.
#[derive(Debug)]
pub enum FolderError {
    /// The project was never saved, so it has no folder.
    Unsaved,
    Asset(AssetError),
    State(StateError),
    /// An asset or a state cannot be stored in another folder.
    Copy {
        item: String,
        error: io::Error,
    },
    /// The render cannot play the audio of an asset.
    Audio(AudioError),
}

impl fmt::Display for FolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsaved => f.write_str(
                "save the project first: its assets and plugin states are kept beside its file",
            ),
            Self::Asset(error) => error.fmt(f),
            Self::State(error) => error.fmt(f),
            Self::Copy { item, error } => write!(f, "{item}: it cannot be copied: {error}"),
            Self::Audio(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for FolderError {}

impl From<AssetError> for FolderError {
    fn from(error: AssetError) -> Self {
        Self::Asset(error)
    }
}

impl From<StateError> for FolderError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<AudioError> for FolderError {
    fn from(error: AudioError) -> Self {
        Self::Audio(error)
    }
}

/// The command that freezes `track` to `asset`. Store the asset first.
pub fn freeze(track: u64, asset: &Asset) -> Command {
    Command::FreezeTrack {
        track,
        hash: ContentHash::from_bytes(asset.id().to_bytes()),
        frames: asset.frames(),
        rate: asset.rate().get().into(),
        channels: asset.channels().count().into(),
    }
}

/// The command that sets the state of the plugin of `track` to `state`.
/// Store the state first.
pub fn set_state(track: u64, state: &PluginState) -> Command {
    Command::SetPluginState {
        track,
        state: ContentHash::from_bytes(state.id().to_bytes()),
    }
}

fn asset_ref(asset: &AssetRef) -> pathos_assets::AssetRef {
    pathos_assets::AssetRef {
        id: AssetId::from_bytes(asset.hash.to_bytes()),
        frames: asset.frames.into(),
        rate: NonZeroU32::new(asset.rate).expect("the rate of an AssetRef is not 0"),
        channels: Channels::new(asset.channels.into()).expect("an AssetRef has 1 or 2 channels"),
    }
}

/// The assets and the states that `references` refer to.
fn split(references: &[Reference]) -> (Vec<pathos_assets::AssetRef>, BTreeSet<StateId>) {
    let mut assets = Vec::new();
    let mut states = BTreeSet::new();
    for reference in references {
        match reference {
            Reference::Asset(asset) => assets.push(asset_ref(asset)),
            Reference::State(hash) => {
                states.insert(StateId::from_bytes(hash.to_bytes()));
            }
        }
    }
    (assets, states)
}

/// Checks that `folder` has everything that `references` refer to, and that
/// each asset has the numbers that every reference to it states. It gives the
/// first problem, the assets before the states. Each file is read once, and
/// nothing on the disk changes. Without references it needs no folder.
pub fn check(folder: Option<&AssetFolder>, references: &[Reference]) -> Result<(), FolderError> {
    if references.is_empty() {
        return Ok(());
    }
    let folder = folder.ok_or(FolderError::Unsaved)?;
    let (assets, states) = split(references);
    folder.check(&assets)?;
    for state in states {
        folder.load_state(state)?;
    }
    Ok(())
}

/// Copies everything that `references` refer to from one folder to another.
/// It first [checks](check) all of it in `from`, so that nothing is stored
/// when something there is wrong, and at the end all of it in `to`.
///
/// Files are stored as [`AssetFolder::store`] stores them: right ones that
/// `to` has are kept, damaged ones are replaced, and no file gets its name
/// before it is whole. What was stored before a failure stays. `from` does
/// not change.
pub fn copy(
    from: Option<&AssetFolder>,
    to: &AssetFolder,
    references: &[Reference],
) -> Result<(), FolderError> {
    check(from, references)?;
    if let Some(from) = from {
        let (assets, states) = split(references);
        // Every reference to an asset is the same once it was checked.
        let assets: BTreeMap<_, _> = assets.iter().map(|asset| (asset.id, asset)).collect();
        for (id, asset) in assets {
            to.store(&from.load(asset)?)
                .map_err(|error| FolderError::Copy {
                    item: format!("asset {id}"),
                    error,
                })?;
        }
        for id in states {
            to.store_state(&from.load_state(id)?)
                .map_err(|error| FolderError::Copy {
                    item: format!("plugin state {id}"),
                    error,
                })?;
        }
    }
    check(Some(to), references)
}

/// The state of a plugin in `folder`, once its file is checked.
pub fn load_state(
    folder: Option<&AssetFolder>,
    state: ContentHash,
) -> Result<PluginState, FolderError> {
    let folder = folder.ok_or(FolderError::Unsaved)?;
    Ok(folder.load_state(StateId::from_bytes(state.to_bytes()))?)
}

/// The audio of `asset` in `folder`, once its file and its numbers are
/// checked, for a render to play.
pub fn load_audio(
    folder: Option<&AssetFolder>,
    asset: &AssetRef,
) -> Result<Arc<Audio>, FolderError> {
    let folder = folder.ok_or(FolderError::Unsaved)?;
    let asset = folder.load(&asset_ref(asset))?;
    let samples = match asset.channels() {
        Channels::Mono => Samples::Mono(asset.samples().as_chunks().0.to_vec()),
        Channels::Stereo => Samples::Stereo(asset.samples().as_chunks().0.to_vec()),
    };
    Ok(Arc::new(Audio {
        rate: asset.rate(),
        samples,
    }))
}

/// The assets that a render of `project` plays: those of its frozen tracks,
/// heard or not, from the folder beside its file at `path`.
pub fn load_assets(path: &Path, project: &Project) -> Result<Assets, FolderError> {
    let folder = AssetFolder::beside(path);
    let mut assets = Assets::new();
    for track in 0..project.track_count() {
        if let Some(asset) = project.plugin(track).and_then(|plugin| plugin.freeze)
            && !assets.contains_key(&asset.hash)
        {
            assets.insert(asset.hash, load_audio(folder.as_ref(), &asset)?);
        }
    }
    Ok(assets)
}
