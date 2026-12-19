//! The window opens where it last was (#409). Set
//! `CLAST_NATIVE_FOCUS_TESTS=1` to include full screen, which takes over
//! the desktop,
//! and `CLAST_SHELL_CAPTURE_DIR` to save a capture of a first start.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use clast_browser_sdk::Endpoint;
use clast_browser_shell::open_shell;
use gpui::{AsyncApp, WindowHandle};
use gpui_component::Root;
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSScreen, NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

async fn wait_for(cx: &mut AsyncApp, label: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    panic!("timed out waiting for {label}");
}

struct App<'a> {
    runtime: &'a tokio::runtime::Handle,
    endpoint: Endpoint,
}

impl App<'_> {
    fn open(&self, cx: &mut AsyncApp, focus: bool) -> (WindowHandle<Root>, Retained<NSWindow>) {
        let endpoint = Ok(self.endpoint.clone());
        let handle = cx.update(|cx| open_shell(cx, self.runtime, endpoint, focus));
        let native = handle
            .update(cx, |_, window, _| {
                let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw()
                else {
                    panic!("the native test needs an AppKit window");
                };
                // SAFETY: GPUI owns this main-thread AppKit view.
                unsafe { handle.ns_view.cast::<NSView>().as_ref() }
                    .window()
                    .unwrap()
            })
            .unwrap();
        (handle, native)
    }

    /// Closes the window, opens it again and returns the new one.
    async fn reopen(
        &self,
        cx: &mut AsyncApp,
        handle: WindowHandle<Root>,
    ) -> (WindowHandle<Root>, Retained<NSWindow>) {
        handle
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        // The closed window's entities go after this turn of the run loop.
        cx.background_executor()
            .timer(Duration::from_millis(200))
            .await;
        self.open(cx, false)
    }

    fn file(&self) -> std::path::PathBuf {
        let dir = self.endpoint.state_dir.as_ref().unwrap();
        dir.join("shell-window")
    }
}

/// The main screen without the menu bar and the Dock, as it is now: the
/// Dock can change its size while the test runs.
fn usable() -> NSRect {
    let screens = NSScreen::screens(MainThreadMarker::new().unwrap());
    screens.firstObject().unwrap().visibleFrame()
}

fn inside(frame: NSRect, screen: NSRect) -> bool {
    frame.origin.x >= screen.origin.x - 1.
        && frame.origin.y >= screen.origin.y - 1.
        && frame.origin.x + frame.size.width <= screen.origin.x + screen.size.width + 1.
        && frame.origin.y + frame.size.height <= screen.origin.y + screen.size.height + 1.
}

async fn check(cx: &mut AsyncApp, app: App<'_>) {
    let screens = NSScreen::screens(MainThreadMarker::new().unwrap());

    // A first start, with nothing saved.
    std::fs::remove_file(app.file()).unwrap();
    let (mut window, mut native) = app.open(cx, false);
    let (first, main) = (native.frame(), usable());
    assert!(inside(first, main), "{first:?} on {main:?}");
    let wanted = (main.size.width * 0.7)
        .round()
        .max(960.)
        .min(main.size.width);
    assert!(
        (first.size.width - wanted).abs() <= 1.,
        "{first:?} on {main:?}"
    );
    if let Some(dir) = std::env::var_os("CLAST_SHELL_CAPTURE_DIR") {
        // The window connects and draws its first page.
        cx.background_executor().timer(Duration::from_secs(3)).await;
        let path = std::path::PathBuf::from(dir).join("window-first-start.png");
        let status = std::process::Command::new("screencapture")
            .args(["-x", "-o", "-l", &native.windowNumber().to_string()])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "screencapture: {status}");
    }
    println!(
        "ok a_first_start_is_sized_to_the_screen {:?} on {:?}",
        first.size, main.size
    );

    // Each screen: moved and resized there, closed at once, opened again.
    for screen in &screens {
        let visible = screen.visibleFrame();
        let frame = NSRect::new(
            NSPoint::new(visible.origin.x + 60., visible.origin.y + 40.),
            // Inside any screen, and no size a window opens with by itself.
            NSSize::new(
                (visible.size.width * 0.6).round() + 1.,
                (visible.size.height * 0.6).round() + 1.,
            ),
        );
        native.setFrame_display(frame, true);
        wait_for(cx, "the window to move", || native.frame() == frame).await;
        // GPUI reports the move on a later turn.
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
        (window, native) = app.reopen(cx, window).await;
        assert_eq!(
            native.frame(),
            frame,
            "{:?}",
            std::fs::read_to_string(app.file())
        );
    }
    println!(
        "ok a_reopened_window_has_its_frame on {} screens",
        screens.len()
    );

    // The screen it was on is gone, and was larger than any here.
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    let gone = r#"{"screen":"gone","origin":[7000,5000],"size":[6000,4000],"fullscreen":false}"#;
    std::fs::write(app.file(), gone).unwrap();
    (window, native) = app.open(cx, false);
    let (frame, main) = (native.frame(), usable());
    assert!(inside(frame, main), "{frame:?} on {main:?}");
    println!("ok a_window_of_a_missing_screen_is_fully_visible");

    if std::env::var_os("CLAST_NATIVE_FOCUS_TESTS").is_none_or(|v| v != "1") {
        println!("skip a_full_screen_window_returns_to_it (set CLAST_NATIVE_FOCUS_TESTS=1)");
        return;
    }
    let full = |native: &NSWindow| native.styleMask().contains(NSWindowStyleMask::FullScreen);
    native.toggleFullScreen(None);
    wait_for(cx, "full screen", || full(&native)).await;
    wait_for(cx, "full screen to be saved", || {
        std::fs::read_to_string(app.file()).is_ok_and(|text| text.contains("\"fullscreen\":true"))
    })
    .await;
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(1500))
        .await;
    let (window, native) = app.open(cx, true);
    wait_for(cx, "full screen again", || full(&native)).await;
    native.toggleFullScreen(None);
    wait_for(cx, "the window's own size", || !full(&native)).await;
    assert_eq!(native.frame().size, frame.size);
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    println!("ok a_full_screen_window_returns_to_it");
}

pub fn run() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            cx.spawn(async move |cx| {
                let handle = runtime.handle().clone();
                let result = {
                    let app = App {
                        runtime: &handle,
                        endpoint,
                    };
                    let mut test = Box::pin(check(cx, app));
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
