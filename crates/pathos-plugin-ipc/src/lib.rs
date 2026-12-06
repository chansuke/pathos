//! The exchange between pathos and the process that hosts a plugin (ADR 41).
//! This crate loads no plugin; `pathos-plugin-host` does.

#[cfg(not(loom))]
pub mod app;
pub mod block;
#[cfg(not(loom))]
pub mod channel;
#[cfg(not(loom))]
pub mod memory;
#[cfg(not(loom))]
pub mod message;
pub mod output;
#[cfg(not(loom))]
pub mod process;
pub mod queue;
pub mod ring;
#[cfg(not(loom))]
pub mod state;
pub mod values;
#[cfg(not(loom))]
pub mod wait;
