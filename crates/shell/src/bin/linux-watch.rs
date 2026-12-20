#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    clast_browser_shell::linux_watch::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linux-watch requires Linux and a Wayland compositor.");
    std::process::exit(1);
}
