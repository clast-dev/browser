// The AppKit run loop stays on this test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;
#[cfg(target_os = "macos")]
#[path = "native/tab_sleep.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::run();
}
