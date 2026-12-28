//! What the service and its clients need from the operating system, with one
//! interface on every system, so callers do not branch:
//!
//! - [`local`]: the connection between a client and the service. A Unix
//!   socket, on Windows a named pipe.
//! - [`files`]: files and directories only this user can open.
//! - `downloads`, with the feature of that name: a place for a browser's
//!   unfinished downloads, and the way to where the person wants them.
//! - [`net`]: a connection to a port of this computer.
//! - [`process`]: starting a process that outlives this one, and whether one
//!   runs.

#[cfg(feature = "downloads")]
pub mod downloads;
pub mod files;
pub mod local;
pub mod net;
pub mod process;
#[cfg(windows)]
mod security;
