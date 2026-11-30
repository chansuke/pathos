//! What the window does with installed plugins (ADR 41). It loads none: each
//! one runs in a host process, which `pathos-plugin-ipc` starts. The tests
//! with the real process are in `pathos-plugin-host`.
//!
//! Nothing here starts by itself. Every function waits, so call it on a
//! thread that may wait, after the user has asked for it.

pub mod find;
pub mod freeze;

pub use pathos_plugin_ipc::app::HostProgram;
pub use pathos_plugin_ipc::wait::Cancel;
