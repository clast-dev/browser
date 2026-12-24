//! Real Chromium tests use a separate test pool from the service contracts.
//!
//! To add a test file, put it in this directory and add a `mod` line for it
//! below. Cargo compiles only the files listed here; `scripts/check` fails on
//! one without a line.

#[path = "../../../../tests/support/file_url.rs"]
mod file_url;
mod inspect;
mod network_since;
#[path = "../../../../tests/support/processes.rs"]
mod processes;
mod request_details;
mod scripts;
mod snapshot_since;
