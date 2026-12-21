//! Service contracts that do not need a running browser.
//!
//! To add a test file, put it in this directory and add a `mod` line for it
//! below. Cargo compiles only the files listed here; `scripts/check` fails on
//! one without a line.

mod deprecated;
mod drive;
mod fake_engine;
mod history;
mod hosted;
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
mod spaces;
mod stats;
mod takeover;
#[cfg(unix)]
mod webkit;
