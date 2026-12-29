//! CLI contracts using isolated test state and child processes.
//!
//! `app_link.rs` stays separate as the macOS-only install-script suite.
//! `socket_activation.rs` stays separate for inherited sockets and real service-manager units.

mod accessibility;
mod bridge;
mod browser_app;
mod captures;
mod certificate_hosts;
mod closed_output;
mod config;
mod control_characters;
mod emulate_network;
mod fill_login;
mod join;
mod local_files;
mod notes_watch;
mod one_binary;
mod receipts;
mod remote;
mod replay;
mod request_rules;
mod session_limits;
mod sessions;
mod site_signin;
mod snapshot_since;
mod test_setup;
mod test_sign_in;
mod upload;
mod usage;
mod workflow;
