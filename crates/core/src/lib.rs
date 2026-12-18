//! OS-neutral core types, command grammar, privacy/safety guards,
//! 6-clock telemetry, and platform backend seams.

pub mod backend;
pub mod background;
pub mod clock;
pub mod commands;
pub mod privacy;
pub mod refs;
pub mod safety;
pub mod safety_gate;
pub mod slot;
pub mod watcher;
