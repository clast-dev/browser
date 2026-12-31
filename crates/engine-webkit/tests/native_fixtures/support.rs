//! What `context_fixtures` and `native_fixtures` both drive pages with.

use std::future::Future;
use std::io::Cursor;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_engine::{Area, Context, Described, EngineError, Result, TabEventKind, TabId};
use clast_browser_engine_webkit::{Filled, LoginEvent, LoginForm, SignIn, fill_login};
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSEventMask};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSError, NSRunLoop, NSString, NSURL};
use objc2_web_kit::{WKContentWorld, WKWebView};
use tokio::runtime::Runtime;
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

/// The next event `pick` takes, pumping AppKit for up to a second while
/// none arrives. Events it does not take are skipped.
fn next_event<T>(
    run_loop: &NSRunLoop,
    logins: &mut Receiver<(TabId, LoginEvent)>,
    pick: impl Fn(LoginEvent) -> Option<T>,
) -> Option<(TabId, T)> {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        match logins.try_recv() {
            Ok((tab, event)) => {
                if let Some(picked) = pick(event) {
                    return Some((tab, picked));
                }
            }
            Err(TryRecvError::Empty) => pump(run_loop),
            Err(error) => panic!("login stream: {error}"),
        }
    }
    None
}

/// The next sign-in.
pub(super) fn next(
    run_loop: &NSRunLoop,
    logins: &mut Receiver<(TabId, LoginEvent)>,
) -> Option<(TabId, SignIn)> {
    next_event(run_loop, logins, |event| match event {
        LoginEvent::SignedIn(sign_in) => Some(sign_in),
        LoginEvent::Form(_) => None,
    })
}

/// The next shown login form.
pub(super) fn next_form(
    run_loop: &NSRunLoop,
    logins: &mut Receiver<(TabId, LoginEvent)>,
) -> Option<(TabId, LoginForm)> {
    next_event(run_loop, logins, |event| match event {
        LoginEvent::Form(form) => Some(form),
        LoginEvent::SignedIn(_) => None,
    })
}

/// Fills the login `ada@example.com` / `saved1` for `origin` into `view`.
pub(super) fn fill(run_loop: &NSRunLoop, view: &WKWebView, origin: &str) -> Filled {
    let (send, receive) = mpsc::channel();
    fill_login(view, origin, "ada@example.com", "saved1", move |result| {
        send.send(result).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(result) = receive.try_recv() {
            return result.unwrap();
        }
        pump(run_loop);
    }
    panic!("the fill did not finish");
}

pub(super) async fn next_dialog_event(
    events: &mut tokio::sync::broadcast::Receiver<clast_browser_engine::TabEvent>,
) -> TabEventKind {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .expect("dialog event")
            .unwrap();
        if matches!(
            event.kind,
            TabEventKind::DialogOpened(..) | TabEventKind::DialogClosed
        ) {
            return event.kind;
        }
    }
}

pub(super) fn pump(run_loop: &NSRunLoop) {
    autoreleasepool(|_| {
        // SAFETY: Foundation initializes this immutable mode constant.
        let mode = unsafe { NSDefaultRunLoopMode };
        run_loop.runMode_beforeDate(mode, &NSDate::dateWithTimeIntervalSinceNow(0.01));
        let mtm = MainThreadMarker::new().expect("pump AppKit on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        // WindowServer occlusion changes arrive as AppKit events.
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

pub(super) fn run_on_worker<T: Send + 'static>(
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    future: impl Future<Output = T> + Send + 'static,
) -> T {
    run_on_worker_checked(runtime, run_loop, || {}, future)
}

pub(super) fn run_on_worker_checked<T: Send + 'static>(
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    check: impl Fn(),
    future: impl Future<Output = T> + Send + 'static,
) -> T {
    check();
    let worker = runtime.spawn(future);
    while !worker.is_finished() {
        pump(run_loop);
        check();
    }
    runtime
        .block_on(worker)
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

pub(super) async fn exercise_hosted_page(
    context: &impl Context,
    tab: &TabId,
    state: &str,
) -> Result<()> {
    context.navigate(tab, &fixture_url("counter.html")).await?;
    let snapshot = context.snapshot(tab).await?;
    assert!(
        snapshot.text.contains("Count: 0"),
        "{state}: {}",
        snapshot.text
    );
    let screenshot = context.screenshot(tab, &Area::Viewport).await?;
    assert_eq!(screenshot.revision, snapshot.revision, "{state}");
    assert_rendered_png(state, &screenshot.png);
    let button = snapshot
        .text
        .lines()
        .find(|line| line.contains("Add one"))
        .unwrap_or_else(|| panic!("{state}: snapshot missing Add one: {}", snapshot.text));
    context.click(tab, ref_of(button)).await?;
    let after = context.snapshot(tab).await?;
    assert!(after.text.contains("Count: 1"), "{state}: {}", after.text);

    context.navigate(tab, &fixture_url("form.html")).await?;
    let form = context.snapshot(tab).await?;
    let field = form
        .text
        .lines()
        .find(|line| line.contains("textbox \"Name\""))
        .unwrap_or_else(|| panic!("{state}: snapshot missing Name: {}", form.text));
    context.type_text(tab, ref_of(field), "Ada").await?;
    let typed = context.snapshot(tab).await?;
    assert!(typed.text.contains("Hello Ada"), "{state}: {}", typed.text);

    // #967: the label, text and test id an audit event names a target by.
    context
        .navigate(tab, &fixture_url("journal-targets.html"))
        .await?;
    let targets = context.snapshot(tab).await?;
    let line = |name: &str| {
        targets
            .text
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("{state}: snapshot missing {name}: {}", targets.text))
    };
    let button = context
        .describe(tab, ref_of(line("button \"Send the form\"")))
        .await?;
    assert_eq!(
        button,
        Described {
            label: Some("Send the form".into()),
            text: Some("Send".into()),
            test_id: Some("send-button".into()),
        },
        "{state}"
    );
    let field = context
        .describe(tab, ref_of(line("textbox \"Email\"")))
        .await?;
    assert_eq!(field.label.as_deref(), Some("Email"), "{state}");
    assert!(
        matches!(
            context.describe(tab, "e999999").await,
            Err(EngineError::UnknownRef(_))
        ),
        "{state}"
    );
    // A removed element's ref is stale, not described from memory.
    let removed = ref_of(line("button \"Remove me\""));
    context.click(tab, removed).await?;
    assert!(
        matches!(
            context.describe(tab, removed).await,
            Err(EngineError::StaleRef(_))
        ),
        "{state}"
    );
    Ok(())
}

pub(super) fn fixture_url(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name);
    let path = path.canonicalize().expect("find repository fixture");
    NSURL::from_file_path(path)
        .expect("construct fixture file URL")
        .absoluteString()
        .expect("read fixture file URL")
        .to_string()
}

pub(super) fn eval(run_loop: &NSRunLoop, view: &WKWebView, script: &str) -> String {
    eval_in_world(run_loop, view, script, false)
}

pub(super) fn eval_in_world(
    run_loop: &NSRunLoop,
    view: &WKWebView,
    script: &str,
    isolated: bool,
) -> String {
    let (send, receive) = mpsc::channel();
    let callback = RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
        // SAFETY: WebKit owns both arguments for the length of the callback.
        let (value, error) = unsafe { (value.as_ref(), error.as_ref()) };
        let result = if let Some(error) = error {
            Err(error.localizedDescription().to_string())
        } else {
            Ok(value
                .unwrap()
                .downcast_ref::<NSString>()
                .unwrap()
                .to_string())
        };
        send.send(result).unwrap();
    });
    // SAFETY: the fixture pumps the view's main thread until WebKit completes.
    unsafe {
        let world = if isolated {
            WKContentWorld::defaultClientWorld(view.mtm())
        } else {
            WKContentWorld::pageWorld(view.mtm())
        };
        view.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
            &NSString::from_str(script),
            None,
            &world,
            Some(&callback),
        );
    };
    wait(run_loop, || receive.try_recv().ok()).unwrap()
}

#[track_caller]
pub(super) fn wait<T>(run_loop: &NSRunLoop, mut get: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = get() {
            return value;
        }
        assert!(Instant::now() < deadline, "WebKit picker fixture timed out");
        pump(run_loop);
    }
}

pub(super) fn ref_of(line: &str) -> &str {
    line.split_once("[ref=")
        .and_then(|(_, suffix)| suffix.split_once(']'))
        .map(|(reference, _)| reference)
        .unwrap_or_else(|| panic!("snapshot line has no ref: {line}"))
}

pub(super) fn assert_rendered_png(label: &str, bytes: &[u8]) {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .unwrap_or_else(|e| panic!("read {label} PNG header: {e}"));
    let mut pixels = vec![
        0;
        reader
            .output_buffer_size()
            .unwrap_or_else(|| panic!("{label} PNG size"))
    ];
    let frame = reader
        .next_frame(&mut pixels)
        .unwrap_or_else(|e| panic!("decode {label} PNG: {e}"));
    assert!(frame.width > 0 && frame.height > 0);
    let mut pixels = pixels[..frame.buffer_size()].chunks_exact(frame.color_type.samples());
    let first = pixels
        .next()
        .unwrap_or_else(|| panic!("{label} PNG has no pixels"));
    assert!(
        pixels.any(|pixel| pixel != first),
        "{label} screenshot rendered a flat image"
    );
}

#[track_caller]
pub(super) fn assert_unknown_tab<T: std::fmt::Debug>(tab: &TabId, result: Result<T>) {
    assert!(
        matches!(result, Err(EngineError::UnknownTab(ref id)) if id == &tab.0),
        "expected UnknownTab({tab:?}), got {result:?}"
    );
}
