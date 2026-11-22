// AppKit must run on this executable's main thread.
#[cfg(target_os = "macos")]
#[path = "embedded_view/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::run();
}
