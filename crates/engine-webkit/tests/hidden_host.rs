// Probe: do timers and requestAnimationFrame keep running in a WebKit tab
// nobody sees? Runs on the process main thread, like native_fixtures.
#[cfg(target_os = "macos")]
#[path = "hidden_host/macos.rs"]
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
