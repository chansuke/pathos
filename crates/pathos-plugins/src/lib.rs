//! What the window does with installed plugins (ADR 41). It loads none: each
//! one runs in a host process, which `pathos-plugin-ipc` starts. The tests
//! with the real process are in `pathos-plugin-host`.
//!
//! Nothing here starts by itself, but only after the user has asked for it.
//! [`find`] and [`freeze`] wait, so [`jobs`] runs them on a thread of their
//! own for the window. Each [`live`] run has a thread of its own.

pub mod find;
pub mod freeze;
pub mod jobs;
pub mod live;

pub use pathos_plugin_ipc::app::HostProgram;
pub use pathos_plugin_ipc::wait::Cancel;

// A list of a live plugin's events holds one more than a block can have, so
// that a block with too many is known.
#[cfg(not(loom))]
const _: () = assert!(pathos_render::LISTED_EVENTS == pathos_plugin_ipc::ring::MAX_EVENTS + 1);
