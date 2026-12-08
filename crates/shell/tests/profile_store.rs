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

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/window_lock.rs"]
mod window_lock;

fn main() {
    #[cfg(target_os = "macos")]
    {
        let _desktop = window_lock::acquire();
        macos::run();
    }
}
