// AppKit must run on the test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;

#[cfg(target_os = "macos")]
#[path = "native/page_view.rs"]
mod macos;

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/native_focus.rs"]
mod native_focus;

#[cfg(target_os = "macos")]
#[path = "../../../tests/support/window_lock.rs"]
mod window_lock;

fn main() {
    #[cfg(target_os = "macos")]
    {
        let _desktop = window_lock::acquire();
        macos::shell_mounts_the_default_workspace();
    }
}
