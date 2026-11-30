//! The audio that a project refers to (ADR 40).
//!
//! An [`Asset`] is a piece of audio that never changes. Its [`AssetId`] is the
//! hash of its samples, so it names the audio and not the file that the audio
//! came from.

mod asset;
mod flac;
mod id;
mod import;
mod wav;

pub use asset::{Asset, AssetRef, Channels, InvalidAsset};
pub use id::{AssetId, InvalidAssetId};
pub use import::{ImportError, decode, import};
