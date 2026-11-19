use std::io::Cursor;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use clast_browser_engine::{Area, Capability, Context, Engine, EngineError, Result, TabId};
use clast_browser_engine_webkit::WebKitEngine;
use objc2::MainThreadMarker;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop, NSURL};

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
        let mtm =
            MainThreadMarker::new().expect("WKWebView test must run on the process main thread");
        let _app = NSApplication::sharedApplication(mtm);
        let run_loop = NSRunLoop::currentRunLoop();
        let engine = WebKitEngine::new(mtm);
        let counter = fixture_url("counter.html");
        let other = fixture_url("other.html");
        let form = fixture_url("form.html");
        let covered = fixture_url("covered.html");
        let tall = fixture_url("tall.html");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("start fixture test runtime");
        let worker = runtime.spawn(exercise(engine, [counter, other, form, covered, tall]));

        while !worker.is_finished() {
            autoreleasepool(|_| {
                // SAFETY: Foundation initializes this immutable mode constant.
                let mode = unsafe { NSDefaultRunLoopMode };
                run_loop.runMode_beforeDate(mode, &NSDate::dateWithTimeIntervalSinceNow(0.01));
            });
        }
        if let Err(error) = runtime.block_on(worker) {
            std::panic::resume_unwind(error.into_panic());
        }
    });
    finished.send(()).expect("fixture watchdog");
    watchdog.join().expect("join fixture watchdog");
    println!("native WebKit fixtures passed");
}

fn fixture_url(name: &str) -> String {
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

async fn exercise(engine: WebKitEngine, urls: [String; 5]) {
    let [counter_url, other_url, form_url, covered_url, tall_url] = urls;
    use Capability::{Input, Navigate, Open, Screenshot, Snapshot};

    let expected = [Open, Navigate, Snapshot, Input, Screenshot];
    let advertised = engine.capabilities();
    assert!(
        advertised.len() == expected.len() && expected.iter().all(|cap| advertised.contains(cap)),
        "expected {expected:?}, got {advertised:?}"
    );

    let context = engine
        .create_context()
        .await
        .expect("create WebKit context");
    assert!(
        context
            .list_tabs()
            .await
            .expect("list empty context")
            .is_empty()
    );
    let counter = context
        .open_tab(Some(&counter_url))
        .await
        .expect("open counter fixture");
    let other = context
        .open_tab(Some(&other_url))
        .await
        .expect("open other fixture");
    assert_ne!(counter, other);

    let info = context
        .tab_info(&counter)
        .await
        .expect("read opened tab info");
    assert_eq!(info.url, counter_url);
    assert_eq!(info.title, "Counter");
    assert!(info.revision > 0, "the first document commits a revision");
    assert!(!info.can_go_back && !info.can_go_forward);
    let tabs = context.list_tabs().await.expect("list opened tabs");
    let listed: Vec<_> = tabs
        .iter()
        .map(|(id, info)| (id, info.url.as_str(), info.title.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            (&counter, counter_url.as_str(), "Counter"),
            (&other, other_url.as_str(), "Other"),
        ]
    );

    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot counter fixture");
    assert_eq!(snapshot.url, counter_url);
    assert_eq!(snapshot.revision, info.revision);
    assert!(snapshot.text.contains("Count: 0"), "{}", snapshot.text);
    let button = snapshot
        .text
        .lines()
        .find(|line| line.contains("Add one"))
        .unwrap_or_else(|| panic!("counter snapshot has no Add one button: {}", snapshot.text));
    let reference = ref_of(button);
    let screenshot = context
        .screenshot(&counter, &Area::Viewport)
        .await
        .expect("capture viewport");
    assert_eq!(screenshot.revision, info.revision);
    assert_rendered_png("viewport", &screenshot.png);
    let full = context
        .screenshot(&counter, &Area::FullPage)
        .await
        .expect("capture fitting full page");
    assert_rendered_png("full page", &full.png);
    assert_unsupported_operations(&context, &counter, reference).await;

    context
        .click(&counter, reference)
        .await
        .expect("click Add one");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot after click");
    assert!(snapshot.text.contains("Count: 1"), "{}", snapshot.text);
    assert!(matches!(
        context.click(&counter, "e999999").await,
        Err(EngineError::UnknownRef(_))
    ));

    context
        .navigate(&counter, &other_url)
        .await
        .expect("navigate existing tab");
    let info = context
        .tab_info(&counter)
        .await
        .expect("read navigated tab info");
    assert_eq!(info.url, other_url);
    assert_eq!(info.title, "Other");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot navigated tab");
    assert_eq!(snapshot.url, other_url);
    assert!(snapshot.text.contains("Elsewhere"), "{}", snapshot.text);
    assert!(!snapshot.text.contains("Add one"), "{}", snapshot.text);
    let stale = context.click(&counter, reference).await;
    assert!(matches!(stale, Err(EngineError::StaleRef(_))), "{stale:?}");

    context
        .navigate(&counter, &form_url)
        .await
        .expect("navigate to form");
    let snapshot = context.snapshot(&counter).await.expect("snapshot form");
    let field = snapshot
        .text
        .lines()
        .find(|line| line.contains("textbox \"Name\""))
        .unwrap_or_else(|| panic!("form snapshot has no Name textbox: {}", snapshot.text));
    context
        .type_text(&counter, ref_of(field), "Ada")
        .await
        .expect("type into Name");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot typed form");
    assert!(snapshot.text.contains("Hello Ada"), "{}", snapshot.text);
    assert!(
        snapshot.text.contains(r#"textbox "Name" ["#) && snapshot.text.contains(r#"]: "Ada""#),
        "snapshot shows the typed value: {}",
        snapshot.text
    );
    let field_shot = context
        .screenshot(&counter, &Area::Element(ref_of(field).to_owned()))
        .await
        .expect("capture Name field");
    assert_rendered_png("Name field", &field_shot.png);

    context
        .navigate(&counter, &covered_url)
        .await
        .expect("navigate to covered fixture");
    let snapshot = context.snapshot(&counter).await.expect("snapshot covered");
    let line = |label: &str| {
        snapshot
            .text
            .lines()
            .find(|line| line.contains(label))
            .unwrap_or_else(|| panic!("no {label} in {}", snapshot.text))
            .to_owned()
    };
    let (under, agree) = (line("\"Under\""), line("\"Agree\""));
    let covered = context.click(&counter, ref_of(&under)).await;
    assert!(
        matches!(covered, Err(EngineError::NotInteractable(..))),
        "{covered:?}"
    );
    context
        .click(&counter, ref_of(&agree))
        .await
        .expect("check Agree");
    assert!(
        snapshot
            .text
            .lines()
            .any(|line| line.contains("button \"Close\" [ref=")),
        "hidden descendants stay out of names: {}",
        snapshot.text
    );
    let far = line("\"Far\"");
    context
        .click(&counter, ref_of(&far))
        .await
        .expect("click below the fold on a smooth-scrolling page");
    let snapshot = context.snapshot(&counter).await.expect("snapshot checked");
    assert!(snapshot.text.contains("far pressed"), "{}", snapshot.text);
    assert!(
        snapshot.text.contains("nothing pressed"),
        "{}",
        snapshot.text
    );
    assert!(
        snapshot
            .text
            .lines()
            .any(|line| line.contains("\"Agree\" [checked]")),
        "{}",
        snapshot.text
    );

    // A control larger than the viewport is pressed where it is visible.
    context
        .navigate(&counter, &tall_url)
        .await
        .expect("navigate to tall fixture");
    let snapshot = context.snapshot(&counter).await.expect("snapshot tall");
    let long = snapshot
        .text
        .lines()
        .find(|line| line.contains("\"Long button\""))
        .unwrap_or_else(|| panic!("no Long button in {}", snapshot.text));
    context
        .click(&counter, ref_of(long))
        .await
        .expect("click oversized button");
    let snapshot = context
        .snapshot(&counter)
        .await
        .expect("snapshot pressed tall");
    assert!(
        snapshot.text.contains("\"Long button pressed\""),
        "{}",
        snapshot.text
    );

    // A same-document load must still complete rather than time out.
    let before = context.tab_info(&counter).await.expect("read tall info");
    let fragment = format!("{tall_url}#later");
    context
        .navigate(&counter, &fragment)
        .await
        .expect("navigate to fragment");
    let after = context
        .tab_info(&counter)
        .await
        .expect("read fragment info");
    assert_eq!(after.url, fragment);
    assert_eq!(
        after.revision, before.revision,
        "a fragment keeps the revision"
    );
    assert!(
        before.revision > info.revision,
        "each document has a new revision"
    );
    assert!(after.can_go_back, "earlier documents are in history");

    context
        .close_tab(&counter)
        .await
        .expect("close counter tab");
    let tabs = context.list_tabs().await.expect("list remaining tabs");
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].0, other);
    assert_unknown_tab(&counter, context.tab_info(&counter).await);
    assert_unknown_tab(&counter, context.navigate(&counter, &counter_url).await);
    assert_unknown_tab(&counter, context.snapshot(&counter).await);
    assert_unknown_tab(
        &counter,
        context.screenshot(&counter, &Area::Viewport).await,
    );
    assert_unknown_tab(&counter, context.close_tab(&counter).await);
    context.close_tab(&other).await.expect("close other tab");
    assert!(
        context
            .list_tabs()
            .await
            .expect("list closed context")
            .is_empty()
    );
}

fn ref_of(line: &str) -> &str {
    line.split_once("[ref=")
        .and_then(|(_, suffix)| suffix.split_once(']'))
        .map(|(reference, _)| reference)
        .unwrap_or_else(|| panic!("snapshot line has no ref: {line}"))
}

fn assert_rendered_png(label: &str, bytes: &[u8]) {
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

async fn assert_unsupported_operations(context: &impl Context, tab: &TabId, reference: &str) {
    use Capability::{Budget, ChromiumRecord, ChromiumTrace, Console, Locate, Network};

    let artifacts = tempfile::tempdir().expect("create disposable artifact directory");
    let trace = artifacts.path().join("trace.json");
    let recording = artifacts.path().join("capture.webm");
    assert_unsupported(ChromiumTrace, context.trace_start(tab).await);
    assert_unsupported(ChromiumTrace, context.trace_stop(tab, &trace).await);
    assert_unsupported(ChromiumRecord, context.record_start(tab, &recording).await);
    assert_unsupported(ChromiumRecord, context.record_stop(tab).await);
    assert!(!trace.exists() && !recording.exists());

    assert_unsupported(Locate, context.locate(tab, "button").await);
    assert_unsupported(Locate, context.is_visible(tab, reference).await);
    assert_unsupported(Console, context.console(tab).await);
    assert_unsupported(Network, context.network(tab).await);
    assert_unsupported(Network, context.response_body(tab, "request", 10).await);
    assert_unsupported(Budget, context.usage().await);
    assert_unsupported(Budget, context.set_max_loaded_tabs(Some(1)));
}

#[track_caller]
fn assert_unsupported<T: std::fmt::Debug>(expected: Capability, result: Result<T>) {
    assert!(
        matches!(result, Err(EngineError::Unsupported(actual)) if actual == expected),
        "expected Unsupported({expected:?}), got {result:?}"
    );
}

#[track_caller]
fn assert_unknown_tab<T: std::fmt::Debug>(tab: &TabId, result: Result<T>) {
    assert!(
        matches!(result, Err(EngineError::UnknownTab(ref id)) if id == &tab.0),
        "expected UnknownTab({tab:?}), got {result:?}"
    );
}
