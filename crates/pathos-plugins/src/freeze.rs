//! Freezing a track: what decides how it sounds, and what its plugin gets.

use std::num::NonZeroU32;

pub mod plan;
mod played;
#[cfg(test)]
mod traces;

pub use played::Played;

/// The rate at which plugins render. It does not depend on an audio device,
/// so a project is frozen the same way on every machine.
pub const FREEZE_RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("it is not 0");

// A state that the folder accepts fits in a message to the host.
const _: () = assert!(pathos_assets::MAX_STATE_BYTES == pathos_plugin_ipc::message::MAX_BODY);

#[cfg(test)]
mod tests;
