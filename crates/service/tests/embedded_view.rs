// AppKit must run on this executable's main thread.
#[cfg(target_os = "macos")]
#[path = "embedded_view/macos.rs"]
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
