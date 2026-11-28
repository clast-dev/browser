#[cfg(target_os = "macos")]
fn main() {
    use clast_browser_shell::instance::{Claim, Request, claim};

    let request = Request::from_args(std::env::args_os().skip(1));
    let endpoint = clast_browser_sdk::Endpoint::from_env();
    // One shell per state directory: a later launch hands over and exits.
    let dir = endpoint.as_ref().ok().and_then(|endpoint| {
        endpoint
            .state_dir
            .clone()
            .or_else(|| endpoint.socket.parent().map(Into::into))
    });
    let instance = match dir.map(|dir| claim(&dir, request)) {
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

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The clast browser shell UI is available on macOS.");
    std::process::exit(1);
}
