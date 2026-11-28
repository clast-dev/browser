// AppKit must run on the test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;

#[cfg(target_os = "macos")]
#[path = "native/settings_view.rs"]
mod macos;

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/native_focus.rs"]
mod native_focus;

fn main() {
    #[cfg(target_os = "macos")]
    macos::run();
}
