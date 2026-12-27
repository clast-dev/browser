//! Service contracts that do not need a running browser.
//!
//! To add a test file, put it in this directory and add a `mod` line for it
//! below. Cargo compiles only the files listed here; `scripts/check` fails on
//! one without a line.

mod admission;
mod browser_app;
mod deprecated;
mod drive;
mod fake_engine;
mod history;
mod hosted;
mod hosted_files;
mod human_requests;
mod identity;
mod input_holds;
mod journal;
mod lazy_start;
mod lifetime;
mod login_fill;
mod pairing;
#[path = "../../../../tests/support/processes.rs"]
mod processes;
mod profile_host;
mod replay;
mod sessions;
mod settings;
mod site_signin;
// Spaces live in the Mac app, whose stand-in these tests start again on one
// path. A Windows pipe stays taken until its last connection is gone.
#[cfg(unix)]
mod spaces;
mod stats;
mod takeover;
mod test_sign_in;
mod unwritten_reply;
// The Mac app starts these stand-ins, which are shell scripts.
#[cfg(unix)]
mod webkit;
