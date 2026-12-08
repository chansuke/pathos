//! The audio and the plugin states that a project refers to (ADR 40, ADR 41).
//!
//! An [`Asset`] is a piece of audio that never changes. Its [`AssetId`] is the
//! hash of its samples, so it names the audio and not the file that the audio
//! came from. [`import`] makes an asset from a file, and an [`AssetFolder`]
//! keeps the assets of a project beside it. [`AssetFolder::check`] checks the
//! assets that a project refers to. The folder also keeps each
//! [`PluginState`] under its [`StateId`], the hash of its bytes.

mod asset;
mod flac;
mod folder;
mod id;
mod import;
mod state;
mod wav;

pub use asset::{Asset, AssetRef, Channels, InvalidAsset};
pub use folder::{AssetError, AssetFolder, AssetProblem, StateError, StateProblem};
pub use id::{AssetId, InvalidAssetId};
pub use import::{ImportError, decode, import};
pub use state::{MAX_STATE_BYTES, PluginState, StateId, StateTooLarge};
