//! What the service and its clients need from the operating system, with one
//! interface on every system, so callers do not branch:
//!
//! - [`local`]: the connection between a client and the service. A Unix
//!   socket, on Windows a named pipe.
//! - [`files`]: files and directories only this user can open.
//! - [`process`]: starting a process that outlives this one, and whether one
//!   runs.

pub mod files;
pub mod local;
pub mod process;
#[cfg(windows)]
mod security;
