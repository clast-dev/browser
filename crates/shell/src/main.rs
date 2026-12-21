// Started from the desktop, a console program would open a console window.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
fn main() {
    use clast_browser_shell::instance::{Claim, Request, claim};

    // The app bundle's executable is this binary itself, not a launcher
    // script: macOS grants notifications only to the bundle's own
    // executable (#11).
    let bundled = std::env::current_exe()
        .is_ok_and(|exe| clast_browser_shell::login::agents_dir(&exe).is_some());
    let request = Request::from_args(std::env::args_os().skip(1)).in_app(bundled);
    // Started by the service, which hands it workspaces only through the
    // instance socket: without one it would run for nothing.
    let engine_host = std::env::args_os().any(|arg| arg == "--engine-host");
    let endpoint = clast_browser_sdk::Endpoint::from_env();
    // One shell per service: a later launch hands over and exits. A launch
    // that reopens a given workspace by its host token runs on its own,
    // since a handed-over request cannot carry the token.
    let service = endpoint
        .as_ref()
        .ok()
        .filter(|endpoint| endpoint.host_token.is_none())
        .map(|endpoint| endpoint.socket.clone());
    let instance = match service.map(|socket| claim(&socket, request.clone())) {
        Some(Ok(Claim::Handed)) => return,
        Some(Ok(Claim::First(instance))) => Some(instance),
        Some(Err(error)) => {
            eprintln!("{error}; starting without handing later launches to this shell");
            None
        }
        None => None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("start SDK runtime");
    let launches = instance.and_then(|instance| {
        let _entered = runtime.enter();
        instance
            .serve()
            .inspect_err(|error| eprintln!("could not take later launches: {error}"))
            .ok()
    });
    if engine_host && launches.is_none() {
        eprintln!("an engine host without its instance socket exits");
        return;
    }
    let handle = runtime.handle().clone();
    let app = gpui_platform::application().with_assets(clast_browser_shell::ShellAssets);
    // Without a window the app starts as an accessory: no Dock icon, and it
    // never becomes active.
    let app = if request == Request::Background {
        app.with_windowing(gpui::WindowingRequest::Headless)
    } else {
        app
    };
    // Opening the running app again, from Finder or the Dock.
    app.on_reopen(clast_browser_shell::open_browser);
    app.run(move |cx| {
        let endpoint = std::rc::Rc::new(clast_browser_sdk::Endpoint::from_env);
        clast_browser_shell::run_app(cx, &handle, endpoint, request, launches);
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
}

#[cfg(any(target_os = "linux", windows))]
fn main() {
    if let Err(error) = clast_browser_shell::watch_window::run() {
        // Shows the error in the terminal the app was started from. Not
        // earlier: closing that terminal would end the app.
        // SAFETY: no pointers. Without a parent's console the call only fails.
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn main() {
    eprintln!("The clast browser shell UI is available on macOS, Linux and Windows.");
    std::process::exit(1);
}
