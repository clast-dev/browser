//! Acceptance for hosting WebKit tabs nobody sees: two parked tabs in two
//! contexts keep timers and frames at 1 Hz or more, fetch, render, and take
//! clicks and typing with no key window; showing one moves the same live
//! view into a window without activating the app.
//!
//! `CLAST_HIDDEN_SECONDS` sets how long the tabs run unseen (default 10;
//! the ticket's soak is 600, which needs
//! `CLAST_NATIVE_WINDOW_LIMIT_SECS=900`).

use std::future::Future;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use clast_browser_engine::{Area, Context, Engine, TabId};
use clast_browser_engine_webkit::{Backstage, WebKitContext, WebKitEngine};
use objc2::rc::{Retained, autoreleasepool};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSEventMask, NSScreenSaverWindowLevel, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

const PAGE: NSSize = NSSize::new(800.0, 600.0);

pub(super) fn run() {
    let seconds: u64 = std::env::var("CLAST_HIDDEN_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let (finished, completion) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let deadline = Duration::from_secs(seconds + 60);
        if completion.recv_timeout(deadline) == Err(mpsc::RecvTimeoutError::Timeout) {
            eprintln!(
                "hidden host test exceeded its {} s deadline",
                deadline.as_secs()
            );
            std::process::exit(1);
        }
    });
    let origin = serve_fixtures();

    autoreleasepool(|_| {
        // Focus tests activate the process on purpose.
        let watch = (!crate::native_focus::focus_tests_enabled())
            .then(crate::native_focus::ActivationWatch::start);
        let mtm = MainThreadMarker::new().expect("WKWebView test must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.finishLaunching();
        let run_loop = NSRunLoop::currentRunLoop();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("start test runtime");
        let engine = WebKitEngine::new(mtm);
        let url = format!("{origin}/hidden.html");
        let tabs = on_worker(&runtime, &run_loop, async move {
            let mut tabs = Vec::new();
            for _ in 0..2 {
                let context = engine.create_context().await.expect("create context");
                let tab = context.open_tab(Some(&url)).await.expect("open hidden tab");
                tabs.push((context, tab));
            }
            tabs
        });
        let backstage = Backstage::new(mtm);
        let views: Vec<_> = tabs
            .iter()
            .map(|(context, tab)| context.view(mtm, tab).expect("tab view"))
            .collect();
        for view in &views {
            backstage.park(view, PAGE);
            assert!(backstage.holds(view));
        }
        // An opaque window above the backstage occludes it, as the screen
        // saver or lock screen would.
        let cover = window(mtm, NSRect::new(NSPoint::ZERO, NSSize::new(200.0, 200.0)));
        cover.setBackgroundColor(Some(&NSColor::blackColor()));
        cover.setLevel(NSScreenSaverWindowLevel);
        cover.orderFrontRegardless();

        // Each window of the run must stay near full speed, not just the
        // average: the page asks for 10 timer ticks a second, and WebKit
        // before 627 halves frames to 30 a second once the app's windows
        // stop changing. Throttled pages fall to 1 tick a second.
        let window_seconds = seconds.min(10);
        let began = Instant::now();
        let (mut tabs, mut before) = on_worker(&runtime, &run_loop, all_counters(tabs));
        while began.elapsed() < Duration::from_secs(seconds) {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(window_seconds) {
                pump(&run_loop);
            }
            let elapsed = start.elapsed().as_secs_f64();
            let (least_timers, least_frames) = (5.0 * elapsed, 20.0 * elapsed);
            let (next_tabs, after) = on_worker(&runtime, &run_loop, all_counters(tabs));
            tabs = next_tabs;
            for (index, (now, then)) in after.iter().zip(&before).enumerate() {
                let (timers, frames) = (now.0 - then.0, now.1 - then.1);
                println!(
                    "hidden tab {index} at {:.0} s: {:.1} timer ticks/s, {:.1} frames/s",
                    began.elapsed().as_secs_f64(),
                    timers as f64 / elapsed,
                    frames as f64 / elapsed
                );
                assert!(
                    timers as f64 >= least_timers && frames as f64 >= least_frames,
                    "tab {index} was throttled: {timers} ticks, {frames} frames in {elapsed:.1} s"
                );
            }
            before = after;
        }
        let tabs = on_worker(&runtime, &run_loop, async move {
            for (context, tab) in &tabs {
                acts_unseen(context, tab).await;
            }
            take_turns_typing(&tabs).await;
            tabs
        });
        cover.close();
        println!("ok two hidden tabs in two contexts ran, fetched, rendered and took input");

        // Show the first tab: the same live view moves into a window.
        let shown = window(mtm, NSRect::new(NSPoint::new(100.0, 100.0), PAGE));
        let content = shown.contentView().expect("window content view");
        views[0].removeFromSuperview();
        views[0].setFrame(content.bounds());
        content.addSubview(&views[0]);
        shown.orderFrontRegardless();
        assert!(!backstage.holds(&views[0]) && backstage.holds(&views[1]));
        let tabs = on_worker(&runtime, &run_loop, async move {
            let (context, tab) = &tabs[0];
            let snapshot = context.snapshot(tab).await.expect("snapshot shown tab");
            assert!(
                snapshot.text.contains("fetched 200") && snapshot.text.contains("Ada"),
                "showing the tab lost its state: {}",
                snapshot.text
            );
            tabs
        });
        shown.close();
        println!("ok showing a hidden tab keeps its page state");
        drop(tabs);
        drop(backstage);
        if let Some(watch) = watch {
            watch.assert_inactive();
        }
    });
    finished.send(()).expect("hidden host watchdog");
    watchdog.join().expect("join hidden host watchdog");
    println!("hidden WebKit host passed");
}

/// Types into a field, clicks a button that fetches, and captures the page.
/// Typing goes first: after a click the page has focus already.
async fn acts_unseen(context: &WebKitContext, tab: &TabId) {
    let first = context.snapshot(tab).await.expect("snapshot").text;
    let field = line(&first, "textbox \"Field\"");
    context
        .type_text(tab, ref_of(field), "Ada")
        .await
        .expect("type unseen");
    let typed = context.snapshot(tab).await.expect("snapshot").text;
    assert!(
        typed.contains("field focused"),
        "the field's focus handler did not run: {typed}"
    );
    let add = line(&first, "button \"Add\"");
    context.click(tab, ref_of(add)).await.expect("click unseen");
    let deadline = Instant::now() + Duration::from_secs(5);
    let after = loop {
        let text = context.snapshot(tab).await.expect("snapshot").text;
        let changed = line(&first, "timers") != line(&text, "timers");
        if (text.contains("fetched 200") && changed) || Instant::now() > deadline {
            break text;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        after.contains("fetched 200"),
        "fetch did not finish: {after}"
    );
    assert!(after.contains("Ada"), "typed text missing: {after}");
    assert_ne!(
        line(&first, "timers"),
        line(&after, "timers"),
        "a later snapshot shows the page changing"
    );
    let shot = context
        .screenshot(tab, &Area::Viewport)
        .await
        .expect("screenshot unseen");
    assert_rendered(&shot.png);
}

/// Typing in one parked tab leaves the other's field its selection.
async fn take_turns_typing(tabs: &Tabs) {
    for _ in 0..5 {
        for (context, tab) in tabs {
            let text = context.snapshot(tab).await.expect("snapshot").text;
            let field = ref_of(line(&text, "textbox \"Field\""));
            context
                .type_text(tab, field, "x")
                .await
                .expect("type by turns");
        }
    }
    for (context, tab) in tabs {
        let text = context.snapshot(tab).await.expect("snapshot").text;
        assert!(text.contains("Adaxxxxx"), "typed by turns: {text}");
    }
}

type Tabs = Vec<(WebKitContext, TabId)>;

async fn all_counters(tabs: Tabs) -> (Tabs, Vec<(u64, u64)>) {
    let mut counts = Vec::new();
    for (context, tab) in &tabs {
        counts.push(counters(context, tab).await);
    }
    (tabs, counts)
}

async fn counters(context: &WebKitContext, tab: &TabId) -> (u64, u64) {
    let text = context.snapshot(tab).await.expect("snapshot").text;
    let numbers: Vec<u64> = line(&text, "timers")
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().expect("counter"))
        .collect();
    (numbers[0], numbers[1])
}

fn line<'a>(text: &'a str, needle: &str) -> &'a str {
    text.lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no {needle:?} in snapshot: {text}"))
}

fn ref_of(line: &str) -> &str {
    line.split_once("[ref=")
        .and_then(|(_, suffix)| suffix.split_once(']'))
        .map(|(reference, _)| reference)
        .unwrap_or_else(|| panic!("snapshot line has no ref: {line}"))
}

fn assert_rendered(bytes: &[u8]) {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().expect("read PNG header");
    let mut pixels = vec![0; reader.output_buffer_size().expect("PNG size")];
    let frame = reader.next_frame(&mut pixels).expect("decode PNG");
    let mut pixels = pixels[..frame.buffer_size()].chunks_exact(frame.color_type.samples());
    let first = pixels.next().expect("PNG has pixels");
    assert!(
        pixels.any(|pixel| pixel != first),
        "hidden tab rendered a flat image"
    );
}

fn window(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSWindow> {
    // SAFETY: this is the AppKit thread; `Retained` owns the window.
    unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window
    }
}

/// Serves `fixtures/` over HTTP on loopback, so pages can `fetch`.
fn serve_fixtures() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let origin = format!("http://{}", listener.local_addr().expect("fixture address"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let root = root.clone();
            std::thread::spawn(move || {
                let mut request = String::new();
                let mut reader = BufReader::new(&stream);
                if reader.read_line(&mut request).is_err() {
                    return;
                }
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let file: PathBuf = root.join(path.trim_start_matches('/'));
                let (status, body) = match std::fs::read(&file) {
                    Ok(body) if !path.contains("..") => ("200 OK", body),
                    _ => ("404 Not Found", Vec::new()),
                };
                let mut stream = &stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            });
        }
    });
    origin
}

fn pump(run_loop: &NSRunLoop) {
    autoreleasepool(|_| {
        // SAFETY: Foundation initializes this immutable mode constant.
        let mode = unsafe { NSDefaultRunLoopMode };
        run_loop.runMode_beforeDate(mode, &NSDate::dateWithTimeIntervalSinceNow(0.01));
        let mtm = MainThreadMarker::new().expect("pump AppKit on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&NSDate::distantPast()),
            mode,
            true,
        ) {
            app.sendEvent(&event);
        }
    });
}

fn on_worker<T: Send + 'static>(
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    future: impl Future<Output = T> + Send + 'static,
) -> T {
    let worker = runtime.spawn(future);
    while !worker.is_finished() {
        pump(run_loop);
    }
    runtime
        .block_on(worker)
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}
