//! The rules for plugins that play live (ADR 41): what a run of a track's
//! plugin is sent when the project changes. This crate starts no process,
//! reads no clock and opens no file; the window does what it says.

pub mod voice;
