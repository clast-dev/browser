// The AppKit run loop stays on this test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;
#[cfg(target_os = "macos")]
#[path = "native/window_frame.rs"]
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
