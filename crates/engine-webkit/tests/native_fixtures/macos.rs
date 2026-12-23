use std::sync::mpsc;
use std::time::{Duration, Instant};

use clast_browser_engine::{Context, Engine, EngineError, TabEventKind};
use clast_browser_engine_webkit::WebKitEngine;
use objc2::rc::{Retained, autoreleasepool};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSView, NSWindow, NSWindowOcclusionState,
    NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

#[path = "drag.rs"]
mod drag;
#[path = "full_page.rs"]
mod full_page;
#[path = "held_keys.rs"]
mod held_keys;
#[path = "keys.rs"]
mod keys;
#[path = "picker.rs"]
mod picker;
#[path = "pointer.rs"]
mod pointer;
#[path = "recording.rs"]
mod recording;
#[path = "sign_in.rs"]
mod sign_in;
#[path = "support.rs"]
mod support;

use support::{
    assert_unknown_tab, eval, eval_in_world, exercise_hosted_page, fill, fixture_url, next,
    next_dialog_event, next_form, pump, ref_of, run_on_worker, run_on_worker_checked, wait,
};

pub(super) fn run() {
    // A timeout on the async task alone cannot catch an AppKit call that
    // blocks the main thread.
    let (finished, completion) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if completion.recv_timeout(Duration::from_secs(60)) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("native WebKit fixture test exceeded its 60-second deadline");
            std::process::exit(1);
        }
    });

    autoreleasepool(|_| {
        let activation_watch = (!crate::native_focus::focus_tests_enabled())
            .then(crate::native_focus::ActivationWatch::start);
        let mtm =
            MainThreadMarker::new().expect("WKWebView test must run on the process main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.finishLaunching();
        pointer::stand_in_for_the_persons_mouse();
        let run_loop = NSRunLoop::currentRunLoop();
        let engine = WebKitEngine::new(mtm);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("start fixture test runtime");
        match std::env::args().nth(1).as_deref() {
            Some("recording") => {
                recording::exercise_recording(mtm, &runtime, &run_loop);
                return;
            }
            Some("overlay") => {
                picker::a_feature_disconnect_removes_its_webkit_overlay(mtm, &runtime, &run_loop);
                return;
            }
            _ => {}
        }
        run_on_worker(&runtime, &run_loop, async move {
            a_refused_call_focuses_nothing(&engine).await;
        });
        picker::exercise_picks(mtm, &runtime, &run_loop);
        pointer::exercise_pointer(mtm, &runtime, &run_loop);
        drag::exercise_drag(mtm, &runtime, &run_loop);
        keys::exercise_keys(mtm, &runtime, &run_loop);
        held_keys::exercise_held_keys(mtm, &runtime, &run_loop);
        sign_in::exercise_sign_in(mtm, &runtime, &run_loop);
        full_page::exercise_full_page(mtm, &runtime, &run_loop);
        recording::exercise_recording(mtm, &runtime, &run_loop);
        exercise_host(mtm, &runtime, &run_loop);
        if let Some(watch) = activation_watch {
            watch.assert_inactive();
        }
    });
    finished.send(()).expect("fixture watchdog");
    watchdog.join().expect("join fixture watchdog");
    println!("native WebKit fixtures passed");
}

/// A refused call's first script does nothing after the answer, though
/// WebKit still runs it (#323). The views are parked in a window: in none,
/// a page gets no focus events.
async fn a_refused_call_focuses_nothing(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    context.park_for_input();
    let tab = context
        .open_tab(Some(&fixture_url("dialogs.html")))
        .await
        .unwrap();
    let mut events = context.events().unwrap();
    let page = context.snapshot(&tab).await.unwrap().text;
    let named = |name: &str| {
        let line = page.lines().find(|l| l.contains(&format!("\"{name}\"")));
        ref_of(line.unwrap()).to_owned()
    };

    // A click, since a call that types waits on the busy page to mark the
    // agent's input before it sends its first script.
    context.click(&tab, &named("Busy")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let refused = context.click(&tab, &named("Field")).await;
    assert!(
        matches!(&refused, Err(EngineError::DialogOpen(d)) if d.message == "Busy"),
        "{refused:?}"
    );
    assert!(matches!(
        next_dialog_event(&mut events).await,
        TabEventKind::DialogOpened(_)
    ));
    context.answer_dialog(&tab, true, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = context.snapshot(&tab).await.unwrap().text;
    assert!(
        !after.contains("focused"),
        "the refused click focused: {after}"
    );
    context.click(&tab, &named("Field")).await.unwrap();
    let after = context.snapshot(&tab).await.unwrap().text;
    assert!(after.contains("focused"), "no focus event at all: {after}");

    // A dialog the first script itself opens ends a call that ran.
    let greeting = context
        .open_tab(Some(&fixture_url("dialog-on-paste.html")))
        .await
        .unwrap();
    let page = context.snapshot(&greeting).await.unwrap().text;
    let line = page.lines().find(|l| l.contains("\"Greet\""));
    let ended = context
        .type_text(&greeting, ref_of(line.unwrap()), "x")
        .await;
    assert!(
        matches!(&ended, Err(EngineError::DialogOpened(d)) if d.message == "greeting"),
        "{ended:?}"
    );
    context.answer_dialog(&greeting, true, None).await.unwrap();
    context.close_tab(&greeting).await.unwrap();
    context.close_tab(&tab).await.unwrap();
    println!("a_refused_call_focuses_nothing passed");
}

fn exercise_host(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.expect("create host context");
        let tab = context.open_tab(None).await.expect("open host tab");
        (context, tab)
    });
    let view = context.view(mtm, &tab).expect("get host tab view");
    // `context_fixtures` drives the same page through the unparented view.
    assert!(view.window().is_none(), "tab starts unparented");

    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0));
    let window = test_window(mtm, frame);
    let parent = NSView::initWithFrame(NSView::alloc(mtm), frame);
    window.setContentView(Some(&parent));
    view.setFrame(parent.bounds());
    parent.addSubview(&view);
    assert_eq!(view.window().as_deref(), Some(&*window));
    window.center();
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        exercise_hosted_page(&context, &tab, "visible host")
            .await
            .expect("drive the visible host");
        (context, tab)
    });

    // Larger than the host: under a cover of its own size, macOS 27.3 reports
    // the host visible again for about 70 ms after the cover comes forward.
    let host = window.frame();
    let cover = NSRect::new(
        NSPoint::new(host.origin.x - 40.0, host.origin.y - 40.0),
        NSSize::new(host.size.width + 80.0, host.size.height + 80.0),
    );
    let cover = test_window(mtm, cover);
    cover.setBackgroundColor(Some(&NSColor::blackColor()));
    // AppKit can intermittently report Visible under a same-level opaque
    // cover even while the cover stays above the host in WindowServer order.
    cover.setLevel(window.level() + 1);
    cover.orderWindow_relativeTo(NSWindowOrderingMode::Above, window.windowNumber());
    wait_for_occlusion(run_loop, &window, true);
    assert_eq!(view.window().as_deref(), Some(&*window));
    let started = Instant::now();
    let (context, tab) = run_on_worker_checked(
        runtime,
        run_loop,
        || {
            let host_ordered = window.isVisible();
            let cover_ordered = cover.isVisible();
            let occlusion = window.occlusionState();
            assert!(
                host_ordered
                    && cover_ordered
                    && !occlusion.contains(NSWindowOcclusionState::Visible),
                "host lost onscreen occlusion after {:?}: host ordered={host_ordered}, \
                 occlusion={occlusion:?}, level={}; cover ordered={cover_ordered}, level={}",
                started.elapsed(),
                window.level(),
                cover.level()
            );
        },
        async move {
            exercise_hosted_page(&context, &tab, "occluded host")
                .await
                .expect("drive the occluded host");
            context.close_tab(&tab).await.expect("close host tab");
            assert_unknown_tab(&tab, context.tab_info(&tab).await);
            (context, tab)
        },
    );
    assert!(matches!(context.view(mtm, &tab), Err(EngineError::UnknownTab(id)) if id == tab.0));
    assert!(parent.subviews().is_empty(), "close detaches the view");
    cover.close();
    window.close();
    println!("WebKit hosting tripwire passed for occluded window");
}

fn test_window(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSWindow> {
    // SAFETY: this is the AppKit thread, and Retained owns the window.
    let window = unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window
    };
    window.setHasShadow(false);
    window.setOpaque(true);
    window
}

fn wait_for_occlusion(run_loop: &NSRunLoop, window: &NSWindow, occluded: bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while window
        .occlusionState()
        .contains(NSWindowOcclusionState::Visible)
        == occluded
    {
        assert!(
            Instant::now() < deadline,
            "host window did not reach occluded={occluded}: {:?}",
            window.occlusionState()
        );
        pump(run_loop);
    }
}
