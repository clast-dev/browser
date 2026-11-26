#[cfg(target_os = "macos")]
fn main() {
    let activate = std::env::args_os().any(|arg| arg == "--activate");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("start SDK runtime");
    let handle = runtime.handle().clone();
    gpui_platform::application()
        .with_quit_mode(gpui::QuitMode::LastWindowClosed)
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            clast_browser_shell::open_shell(
                cx,
                &handle,
                clast_browser_sdk::Endpoint::from_env(),
                activate,
            );
            if activate {
                cx.activate(true);
            }
        });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The clast browser shell UI is available on macOS.");
    std::process::exit(1);
}
