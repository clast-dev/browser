// AppKit must run on the test executable's main thread.
#[cfg(target_os = "macos")]
#[path = "support/daemon.rs"]
mod daemon;

#[cfg(target_os = "macos")]
#[path = "native/page_view.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::shell_mounts_the_default_workspace();
}
