// Cargo's default harness runs tests on worker threads. WKWebView needs
// this executable's main() to own the AppKit thread.
#[cfg(target_os = "macos")]
#[path = "native_fixtures/macos.rs"]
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
        macos::run();
    }
}
