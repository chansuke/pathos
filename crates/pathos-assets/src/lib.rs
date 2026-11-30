//! The audio that a project refers to (ADR 40).
//!
//! An [`Asset`] is a piece of audio that never changes. Its [`AssetId`] is the
//! hash of its samples, so it names the audio and not the file that the audio
//! came from. [`import`] makes an asset from a file, and an [`AssetFolder`]
//! keeps the assets of a project beside it. [`AssetFolder::check`] checks the
//! assets that a project refers to.

mod asset;
mod flac;
mod folder;
mod id;
mod import;
mod wav;

pub use asset::{Asset, AssetRef, Channels, InvalidAsset};
pub use folder::{AssetError, AssetFolder, AssetProblem};
pub use id::{AssetId, InvalidAssetId};
pub use import::{ImportError, decode, import};
