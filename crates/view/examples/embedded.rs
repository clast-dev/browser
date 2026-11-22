#[cfg(target_os = "macos")]
#[path = "embedded/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    if let Err(error) = macos::run() {
        eprintln!("{error}");
        std::process::exit(1);
    }

    #[cfg(not(target_os = "macos"))]
    eprintln!("The embedded view sample requires macOS.");
}
