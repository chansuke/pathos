//! The rules for plugins that play live (ADR 41): who starts a run of a
//! track's plugin, what it is sent when the project changes, and when it
//! starts again. This crate starts no process, reads no clock and opens no
//! file; the window does what it says.

pub mod gesture;
pub mod session;
pub mod settled;
pub mod voice;
