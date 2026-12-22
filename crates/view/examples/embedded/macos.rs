use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clast_browser_sdk::{Client, WorkspaceEngine, WorkspaceOptions};
use clast_browser_view::{AppKitHost, Bounds, ViewHost};
use objc2::{MainThreadMarker, MainThreadOnly, rc::autoreleasepool};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize, NSString};

pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "usage: embedded SOCKET OWNER_TOKEN_FILE [URL]";
    let socket = PathBuf::from(args.next().ok_or(usage)?);
    let owner = std::fs::read_to_string(args.next().ok_or(usage)?)?;
    let url = args
        .next()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            let counter = STANDARD.encode(include_bytes!("../../../../fixtures/counter.html"));
            format!("data:text/html;base64,{counter}")
        });
    if args.next().is_some() {
        return Err(usage.into());
    }

    let runtime = tokio::runtime::Runtime::new()?;
    let token = runtime.block_on(async {
        let mut owner = Client::connect(&socket, owner.trim()).await?;
        owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .map(|grant| grant.host_token)
    })?;
    let mtm = MainThreadMarker::new().expect("sample runs on the AppKit thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();

    let connect = AppKitHost::connect(mtm, &socket, &token);
    let open = runtime.spawn(async move {
        let host = connect.await?;
        let mut client = Client::connect(&socket, &token).await?;
        let tab = client.open_tab(Some(&url)).await?;
        Ok::<_, clast_browser_view::Error>((host, client, tab))
    });
    pump_until(&app, || open.is_finished());
    let (host, mut client, tab) = runtime.block_on(open)??;

    // SAFETY: this is the AppKit thread and Retained owns the window.
    let window = unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(640.0, 420.0)),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window
    };
    window.center();
    let parent = window.contentView().expect("window content view");
    let bounds = Bounds {
        x: 24.0,
        y: 24.0,
        width: 390.0,
        height: 235.0,
    };
    host.mount(&tab, &parent, bounds)?;
    window.setTitle(&NSString::from_str("Embedded tab"));
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    println!(
        "Mounted {} in AppKit window {}.",
        tab.0,
        window.windowNumber()
    );

    let (send, steps) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if line.is_err() || send.send(()).is_err() {
                break;
            }
        }
    });
    step(&app, &steps, "Press Return to resize the embedded view.")?;
    host.set_bounds(
        &tab,
        Bounds {
            width: 592.0,
            height: 372.0,
            ..bounds
        },
    )?;
    window.setTitle(&NSString::from_str("Embedded tab · resized"));
    step(&app, &steps, "Press Return to focus the web view.")?;
    host.focus(&tab)?;
    window.setTitle(&NSString::from_str("Embedded tab · focused"));
    step(&app, &steps, "Press Return to enable Safari Web Inspector.")?;
    host.devtools(&tab, true)?;
    window.setTitle(&NSString::from_str("Embedded tab · inspectable"));
    step(
        &app,
        &steps,
        "Select the embedded app's page in Safari → Develop → Inspect Apps and Devices. Press Return to close the tab.",
    )?;
    host.unmount(&tab)?;
    window.setTitle(&NSString::from_str("Embedded tab · detached"));
    let close = runtime.spawn(async move { client.close_tab(&tab).await });
    pump_until(&app, || close.is_finished());
    runtime.block_on(close)??;
    step(
        &app,
        &steps,
        "Tab closed. Press Return to close the sample window.",
    )?;
    window.close();
    Ok(())
}

fn step(
    app: &NSApplication,
    steps: &mpsc::Receiver<()>,
    prompt: &str,
) -> Result<(), mpsc::RecvError> {
    println!("{prompt}");
    let mut result = Ok(());
    pump_until(app, || match steps.try_recv() {
        Ok(()) => true,
        Err(mpsc::TryRecvError::Empty) => false,
        Err(mpsc::TryRecvError::Disconnected) => {
            result = Err(mpsc::RecvError);
            true
        }
    });
    result
}

fn pump_until(app: &NSApplication, mut done: impl FnMut() -> bool) {
    while !done() {
        autoreleasepool(|_| {
            let deadline =
                NSDate::dateWithTimeIntervalSinceNow(Duration::from_millis(16).as_secs_f64());
            // SAFETY: the Foundation run loop mode is a constant.
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&deadline),
                mode,
                true,
            ) {
                app.sendEvent(&event);
            }
            app.updateWindows();
        });
    }
}
