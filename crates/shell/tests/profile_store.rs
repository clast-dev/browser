// AppKit must run on the test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;
#[cfg(target_os = "macos")]
#[path = "support/hidden_app.rs"]
mod hidden_app;

#[cfg(target_os = "macos")]
#[path = "native/profile_store.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::run();
}
