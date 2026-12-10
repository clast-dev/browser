use std::future::Future;
use std::io::Cursor;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use clast_browser_engine::{
    Area, Capability, Context, Described, DialogKind, Engine, EngineError, Located, Result,
    TabEventKind, TabId,
};
use clast_browser_engine_webkit::{StoreId, WebKitEngine};
use objc2::rc::{Retained, autoreleasepool};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSEventMask, NSView, NSWindow,
    NSWindowOcclusionState, NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSRunLoop, NSSize, NSURL};
use tokio::runtime::Runtime;

#[path = "console.rs"]
mod console;
#[path = "drag.rs"]
mod drag;
#[path = "full_page.rs"]
mod full_page;
#[path = "held_keys.rs"]
mod held_keys;
#[path = "../../../../tests/support/inspect.rs"]
mod inspect;
#[path = "keys.rs"]
mod keys;
#[path = "network.rs"]
mod network;
#[path = "../../../../tests/support/parity.rs"]
mod parity;
#[path = "picker.rs"]
mod picker;
#[path = "pointer.rs"]
mod pointer;
#[path = "sign_in.rs"]
mod sign_in;
#[path = "upload.rs"]
mod upload;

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
        run_on_worker(&runtime, &run_loop, async move {
            back_forward_and_reload_move_through_the_tabs_history(&engine).await;
            fragment_history_preserves_the_document(&engine).await;
            stop_interrupts_a_held_load(&engine).await;
            a_persistent_store_keeps_cookies_until_removed(&engine).await;
            select_option_chooses_by_value_or_label_with_change_events(&engine).await;
            upload::exercise_upload(&engine).await;
            dialogs_block_the_page_until_answered(&engine).await;
            a_refused_call_focuses_nothing(&engine).await;
            console::the_console_is_recorded_as_on_chromium(&engine).await;
            network::requests_are_recorded_as_on_chromium(&engine).await;
            snapshots_read_and_act_like_every_other_engine(&engine).await;
            let context = engine.create_context().await.unwrap();
            inspect::assert_inspects(&context, &fixture_url("inspect.html")).await;
            println!("an_inspected_element_reads_like_in_every_other_engine passed");
        });
        run_on_worker(
            &runtime,
            &run_loop,
            picker_cancels_once(WebKitEngine::new(mtm)),
        );
        picker::exercise_picks(mtm, &runtime, &run_loop);
        pointer::exercise_pointer(mtm, &runtime, &run_loop);
        drag::exercise_drag(mtm, &runtime, &run_loop);
        keys::exercise_keys(mtm, &runtime, &run_loop);
        held_keys::exercise_held_keys(mtm, &runtime, &run_loop);
        sign_in::exercise_sign_in(mtm, &runtime, &run_loop);
        full_page::exercise_full_page(mtm, &runtime, &run_loop);
        exercise_host(mtm, &runtime, &run_loop);
        a_crashed_page_takes_its_dialog_with_it(mtm, &runtime, &run_loop);
        run_on_worker(
            &runtime,
            &run_loop,
            exercise(
                WebKitEngine::new(mtm),
                [counter, other, form, covered, tall],
            ),
        );
        if let Some(watch) = activation_watch {
            watch.assert_inactive();
        }
    });
    finished.send(()).expect("fixture watchdog");
    watchdog.join().expect("join fixture watchdog");
    println!("native WebKit fixtures passed");
}

async fn back_forward_and_reload_move_through_the_tabs_history(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let counter = fixture_url("counter.html");
    let other = fixture_url("other.html");
    let tab = context.open_tab(Some(&counter)).await.unwrap();
    let first = context.tab_info(&tab).await.unwrap();
    assert!(!first.can_go_back && !first.can_go_forward, "{first:?}");
    assert!(matches!(
        context.back(&tab).await,
        Err(EngineError::NavigationFailed(message)) if message == "no history entry"
    ));

    context.navigate(&tab, &other).await.unwrap();
    let second = context.tab_info(&tab).await.unwrap();
    assert!(second.can_go_back && !second.can_go_forward, "{second:?}");
    context.back(&tab).await.unwrap();
    let back = context.tab_info(&tab).await.unwrap();
    assert_eq!(
        (back.url.as_str(), back.title.as_str()),
        (counter.as_str(), "Counter")
    );
    assert!(back.can_go_forward && !back.can_go_back, "{back:?}");
    assert_eq!(back.revision, second.revision + 1);
    context.forward(&tab).await.unwrap();
    let forward = context.tab_info(&tab).await.unwrap();
    assert_eq!(forward.url, other);
    assert_eq!(forward.revision, back.revision + 1);
    assert!(matches!(
        context.forward(&tab).await,
        Err(EngineError::NavigationFailed(message)) if message == "no history entry"
    ));
    assert_eq!(
        context.tab_info(&tab).await.unwrap().revision,
        forward.revision
    );

    context.back(&tab).await.unwrap();
    let before = context.snapshot(&tab).await.unwrap();
    let button = before
        .text
        .lines()
        .find(|line| line.contains("Add one"))
        .unwrap();
    context.click(&tab, ref_of(button)).await.unwrap();
    assert!(
        context
            .snapshot(&tab)
            .await
            .unwrap()
            .text
            .contains("Count: 1")
    );
    context.reload(&tab).await.unwrap();
    let reloaded = context.snapshot(&tab).await.unwrap();
    assert_eq!(reloaded.revision, before.revision + 1);
    assert_eq!(reloaded.url, counter);
    assert!(reloaded.text.contains("Count: 0"));
    assert!(engine.capabilities().contains(&Capability::History));
    println!("back_forward_and_reload_move_through_the_tabs_history passed");
}

/// #920: the same parity fixtures and expectations the Chromium engine runs.
async fn snapshots_read_and_act_like_every_other_engine(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    parity::assert_parity("webkit", &context, fixture_url).await;
    // A scope never shows what the full snapshot hides: a light-DOM button
    // no slot takes is not rendered, so scoping to it yields no ref.
    let tab = context
        .open_tab(Some(&fixture_url("parity/shadow.html")))
        .await
        .unwrap();
    let unslotted = context
        .locate(&tab, "#unslotted")
        .await
        .expect("locate the unslotted button")
        .expect("the unslotted button exists")
        .r#ref;
    let scoped = context.snapshot_root(&tab, &unslotted).await.unwrap();
    assert!(!scoped.text.contains("[ref="), "{}", scoped.text);
    println!("snapshots_read_and_act_like_every_other_engine passed");
}

async fn fragment_history_preserves_the_document(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let url = fixture_url("tall.html");
    let fragment = format!("{url}#later");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let revision = context.tab_info(&tab).await.unwrap().revision;
    context.navigate(&tab, &fragment).await.unwrap();
    for (forward, expected) in [(false, url), (true, fragment)] {
        let step = async {
            if forward {
                context.forward(&tab).await
            } else {
                context.back(&tab).await
            }
        };
        tokio::time::timeout(Duration::from_secs(4), step)
            .await
            .expect("fragment history waited for a new document")
            .unwrap();
        let info = context.tab_info(&tab).await.unwrap();
        assert_eq!((info.url, info.revision), (expected, revision));
        assert_eq!((info.can_go_back, info.can_go_forward), (forward, !forward));
    }
    println!("fragment_history_preserves_the_document passed");
}

async fn stop_interrupts_a_held_load(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let initial = fixture_url("counter.html");
    let tab = context.open_tab(Some(&initial)).await.unwrap();
    let before = context.tab_info(&tab).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held = format!("http://{}/held", listener.local_addr().unwrap());
    let (navigation, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(context.navigate(&tab, &held), async {
            let (_stream, _) = listener.accept().await.unwrap();
            context.stop(&tab).await.unwrap();
        })
    })
    .await
    .expect("stop waited for the held load");
    assert!(matches!(
        navigation,
        Err(EngineError::NavigationFailed(message)) if message == "load stopped"
    ));
    let after = context.tab_info(&tab).await.unwrap();
    assert_eq!((after.url, after.revision), (initial, before.revision));
    context.reload(&tab).await.unwrap();
    println!("stop_interrupts_a_held_load passed");
}

/// A persistent store keeps a cookie for the next context in it, and only
/// for that store; removing the store deletes the cookie.
async fn a_persistent_store_keeps_cookies_until_removed(engine: &WebKitEngine) {
    if !objc2::available!(macos = 14.0) {
        println!("skipped a_persistent_store_keeps_cookies_until_removed (macOS 14 or later)");
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..n]).into_owned();
            let cookie = request
                .lines()
                .find_map(|l| l.strip_prefix("Cookie: "))
                .unwrap_or("none")
                .to_owned();
            let set = if request.starts_with("GET /set ") {
                "Set-Cookie: login=kept; Max-Age=3600; Path=/\r\n"
            } else {
                ""
            };
            let body = format!("<title>Cookie</title><p>cookie {cookie}</p>");
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{set}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    let store = StoreId::parse(&format!("{:032x}", std::process::id() as u128 + 1)).unwrap();
    let other =
        StoreId::parse(&format!("{:032x}", u128::MAX - std::process::id() as u128)).unwrap();
    let cookie_in = |store: Option<StoreId>, path: &'static str| {
        let url = format!("{base}{path}");
        async move {
            let context = match store {
                Some(store) => engine.create_context_in(store).await.unwrap(),
                None => engine.create_context().await.unwrap(),
            };
            let tab = context.open_tab(Some(&url)).await.unwrap();
            let text = context.snapshot(&tab).await.unwrap().text;
            context.close_tab(&tab).await.unwrap();
            text
        }
    };
    cookie_in(Some(store), "/set").await;
    let kept = cookie_in(Some(store), "/read").await;
    assert!(kept.contains("cookie login=kept"), "{kept}");
    let elsewhere = cookie_in(Some(other), "/read").await;
    assert!(elsewhere.contains("cookie none"), "{elsewhere}");
    let ephemeral = cookie_in(None, "/read").await;
    assert!(ephemeral.contains("cookie none"), "{ephemeral}");
    engine.remove_store(store).await.unwrap();
    let removed = cookie_in(Some(store), "/read").await;
    assert!(removed.contains("cookie none"), "{removed}");
    engine.remove_store(store).await.unwrap();
    engine.remove_store(other).await.unwrap();
    server.abort();
    println!("a_persistent_store_keeps_cookies_until_removed passed");
}

/// The Chromium engine's semantics (service acceptance test of the same
/// name): a value first, then a label; `input` and `change` only when the
/// shown option changes.
async fn select_option_chooses_by_value_or_label_with_change_events(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let tab = context
        .open_tab(Some(&fixture_url("controls.html")))
        .await
        .unwrap();
    let snap = context.snapshot(&tab).await.unwrap().text;
    let line_ref = |needle: &str| {
        let line = snap
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("snapshot has no {needle}: {snap}"));
        ref_of(line).to_owned()
    };
    let size = line_ref("\"Size\"");

    let chosen = context.select_option(&tab, &size, "Medium").await.unwrap();
    assert_eq!(
        (chosen.value.as_str(), chosen.label.as_str()),
        ("m", "Medium")
    );
    // A value wins over another option's label.
    let chosen = context.select_option(&tab, &size, "Small").await.unwrap();
    assert_eq!(
        (chosen.value.as_str(), chosen.label.as_str()),
        ("Small", "Tiny")
    );
    // The option already shown: no events.
    context.select_option(&tab, &size, "Small").await.unwrap();
    let after = context.snapshot(&tab).await.unwrap().text;
    assert!(
        after.contains("input m change m input Small change Small\""),
        "{after}"
    );

    for (r, option) in [
        (size.clone(), "Large"),
        (size.clone(), "xl"),
        (size.clone(), "Nope"),
        // The select in a disabled fieldset is not here: this engine's
        // snapshot gives a disabled control no ref.
        (line_ref("\"Many\""), "b"),
        (line_ref("textbox \"Note\""), "Small"),
    ] {
        let result = context.select_option(&tab, &r, option).await;
        assert!(
            matches!(result, Err(EngineError::NotInteractable(..))),
            "{option}: {result:?}"
        );
    }
    let unchanged = context.snapshot(&tab).await.unwrap().text;
    assert!(
        unchanged.contains("change Small\"") && !unchanged.contains("change l"),
        "{unchanged}"
    );
    assert!(matches!(
        context.select_option(&tab, "e999999", "s").await,
        Err(EngineError::UnknownRef(_))
    ));
    // The select that replaces itself on focus is not tried here: this
    // view is in no key window, so WebKit fires no focus handler. The
    // service acceptance test covers it on Chromium.

    context
        .navigate(&tab, &fixture_url("other.html"))
        .await
        .unwrap();
    let stale = context.select_option(&tab, &size, "s").await;
    assert!(matches!(stale, Err(EngineError::StaleRef(_))), "{stale:?}");

    // A label holding half a surrogate pair reads back with U+FFFD.
    context
        .navigate(&tab, &fixture_url("lone-surrogate.html"))
        .await
        .unwrap();
    let text = context.snapshot(&tab).await.unwrap().text;
    let pick = text
        .lines()
        .find(|line| line.contains("combobox"))
        .map(|line| ref_of(line).to_owned())
        .unwrap_or_else(|| panic!("no select: {text}"));
    let chosen = context.select_option(&tab, &pick, "v").await.unwrap();
    assert_eq!(
        (chosen.value.as_str(), chosen.label.as_str()),
        ("v", "x\u{FFFD}y")
    );
    context.close_tab(&tab).await.unwrap();
    println!("select_option_chooses_by_value_or_label_with_change_events passed");
}

async fn picker_cancels_once(engine: WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let tab = context
        .open_tab(Some(&fixture_url("counter.html")))
        .await
        .unwrap();
    context.pick_start(&tab).await.unwrap();
    let mut events = context.events().unwrap();
    assert!(engine.capabilities().contains(&Capability::Pick));
    assert!(matches!(
        context.pick_start(&tab).await,
        Err(EngineError::Busy(_))
    ));
    context.pick_cancel(&tab).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.tab, tab);
    assert_eq!(event.kind, TabEventKind::PickCancelled);
    context.pick_cancel(&tab).await.unwrap();
    assert!(events.try_recv().is_err());
    context.pick_start(&tab).await.unwrap();
    context
        .navigate(&tab, &fixture_url("other.html"))
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.tab, tab);
    assert_eq!(event.kind, TabEventKind::PickCancelled);
    assert!(events.try_recv().is_err());
    println!("picker_cancels_once passed (explicit cancel and navigation)");
}

async fn dialogs_block_the_page_until_answered(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let url = fixture_url("dialogs.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let mut events = context.events().unwrap();
    let page = context.snapshot(&tab).await.unwrap().text;
    let button = |name: &str| {
        let line = page
            .lines()
            .find(|l| l.contains(&format!("\"{name}\"")))
            .unwrap();
        ref_of(line).to_owned()
    };
    assert!(matches!(
        context.answer_dialog(&tab, true, None).await,
        Err(EngineError::NoDialog(_))
    ));

    // Each click opens its dialog and ends at once; the page waits on the answer.
    let cases: [(&str, bool, Option<&str>, DialogKind, &str); 6] = [
        ("Warn", true, None, DialogKind::Alert, "alert done"),
        ("Ask", true, None, DialogKind::Confirm, "confirm true"),
        ("Ask", false, None, DialogKind::Confirm, "confirm false"),
        ("Name", true, Some("Ada"), DialogKind::Prompt, "prompt Ada"),
        ("Name", true, None, DialogKind::Prompt, "prompt anon"),
        ("Name", false, None, DialogKind::Prompt, "prompt null"),
    ];
    for (name, accept, text, kind, logged) in cases {
        let opened = context.click(&tab, &button(name)).await;
        let Err(EngineError::DialogOpened(dialog)) = opened else {
            panic!("{name}: expected DialogOpened, got {opened:?}");
        };
        assert_eq!((dialog.kind, dialog.url.as_str()), (kind, url.as_str()));
        if kind == DialogKind::Prompt {
            assert_eq!(dialog.default_prompt.as_deref(), Some("anon"));
        }
        assert_eq!(
            next_dialog_event(&mut events).await,
            TabEventKind::DialogOpened(dialog.clone())
        );
        assert_eq!(context.dialog(&tab).await.unwrap(), Some(dialog));
        // The blocked page refuses calls that need it.
        assert!(matches!(
            context.snapshot(&tab).await,
            Err(EngineError::DialogOpen(_))
        ));
        assert!(matches!(
            context.click(&tab, &button("Count")).await,
            Err(EngineError::DialogOpen(_))
        ));
        assert!(matches!(
            context.navigate(&tab, &url).await,
            Err(EngineError::DialogOpen(_))
        ));
        // Refused too, not left waiting on the blocked page ahead of the answer.
        let described = tokio::time::timeout(
            Duration::from_secs(2),
            context.describe(&tab, &button("Count")),
        )
        .await;
        assert!(
            matches!(described, Ok(Err(EngineError::DialogOpen(_)))),
            "{described:?}"
        );
        context.answer_dialog(&tab, accept, text).await.unwrap();
        assert_eq!(
            next_dialog_event(&mut events).await,
            TabEventKind::DialogClosed
        );
        assert_eq!(context.dialog(&tab).await.unwrap(), None);
        let after = context.snapshot(&tab).await.unwrap().text;
        assert!(after.contains(logged), "{name}: {after}");
    }
    assert!(!context.snapshot(&tab).await.unwrap().text.contains("count"));

    // The busy page alerts after the click's first script reached it and
    // before it ran: the click is refused, and does not run after the
    // answer (#228).
    context.click(&tab, &button("Busy")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let refused = context.click(&tab, &button("Count")).await;
    assert!(
        matches!(&refused, Err(EngineError::DialogOpen(d)) if d.message == "Busy"),
        "{refused:?}"
    );
    assert!(matches!(
        next_dialog_event(&mut events).await,
        TabEventKind::DialogOpened(_)
    ));
    context.answer_dialog(&tab, true, None).await.unwrap();
    assert_eq!(
        next_dialog_event(&mut events).await,
        TabEventKind::DialogClosed
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = context.snapshot(&tab).await.unwrap().text;
    assert!(!after.contains("count"), "the refused click ran: {after}");

    // A paste handler's dialog ends the paste before its text: after the
    // answer, the stage WebKit still runs inserts nothing.
    let paste = context
        .open_tab(Some(&fixture_url("dialog-on-paste.html")))
        .await
        .unwrap();
    let page = context.snapshot(&paste).await.unwrap().text;
    let field = ref_of(page.lines().find(|l| l.contains("\"Field\"")).unwrap()).to_owned();
    let ended = context.paste(&paste, Some(&field), "pasted").await;
    assert!(
        matches!(ended, Err(EngineError::DialogOpened(_))),
        "{ended:?}"
    );
    context.answer_dialog(&paste, true, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = context.snapshot(&paste).await.unwrap().text;
    assert!(!after.contains("input"), "the paste sent its text: {after}");

    // A ⌘A keydown handler's dialog ends the press: no select-all follows
    // the answer.
    let keys = ref_of(page.lines().find(|l| l.contains("\"Keys\"")).unwrap()).to_owned();
    let ended = context
        .press(&paste, Some(&keys), &"Mod+A".parse().unwrap())
        .await;
    assert!(
        matches!(ended, Err(EngineError::DialogOpened(_))),
        "{ended:?}"
    );
    context.answer_dialog(&paste, true, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = context.snapshot(&paste).await.unwrap().text;
    assert!(
        !after.contains("selected"),
        "the press selected all: {after}"
    );
    context.close_tab(&paste).await.unwrap();

    // Closing a tab answers its dialog: WebKit requires every handler called.
    let opened = context.click(&tab, &button("Warn")).await;
    assert!(
        matches!(opened, Err(EngineError::DialogOpened(_))),
        "{opened:?}"
    );
    context.close_tab(&tab).await.unwrap();

    // A dialog while the page loads leaves the open working, with the dialog on it.
    let loading = context
        .open_tab(Some(&fixture_url("dialog-on-load.html")))
        .await
        .unwrap();
    let dialog = context.dialog(&loading).await.unwrap().unwrap();
    assert_eq!(
        (dialog.kind, dialog.message.as_str()),
        (DialogKind::Alert, "loading")
    );
    context.answer_dialog(&loading, true, None).await.unwrap();
    assert!(
        context
            .snapshot(&loading)
            .await
            .unwrap()
            .text
            .contains("loaded")
    );
    assert!(engine.capabilities().contains(&Capability::Dialogs));
    println!("dialogs_block_the_page_until_answered passed");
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

/// The content process ending with a dialog open: the dialog closes, and
/// the tab reloads instead of refusing with `DialogOpen` (#957).
fn a_crashed_page_takes_its_dialog_with_it(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context
            .open_tab(Some(&fixture_url("dialogs.html")))
            .await
            .unwrap();
        let page = context.snapshot(&tab).await.unwrap().text;
        let warn = ref_of(page.lines().find(|l| l.contains("\"Warn\"")).unwrap()).to_owned();
        let opened = context.click(&tab, &warn).await;
        assert!(
            matches!(opened, Err(EngineError::DialogOpened(_))),
            "{opened:?}"
        );
        (context, tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    // A crash, not WebKit's `_killWebContentProcess`: WebKit tells the
    // delegate only about terminations its client did not ask for.
    let pid = objc2::sel!(_webProcessIdentifier);
    assert!(
        objc2::runtime::NSObjectProtocol::respondsToSelector(&*view, pid),
        "WebKit names the content process"
    );
    // SAFETY: WebKit's test SPI, on the main thread; returns a pid_t.
    let pid: i32 = unsafe { objc2::msg_send![&*view, _webProcessIdentifier] };
    assert!(pid > 0, "content process {pid}");
    let killed = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success(), "kill {pid}: {killed}");
    run_on_worker(runtime, run_loop, async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while context.dialog(&tab).await.unwrap().is_some() {
            assert!(std::time::Instant::now() < deadline, "the dialog stayed");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        context.reload(&tab).await.unwrap();
        let page = context.snapshot(&tab).await.unwrap().text;
        assert!(page.contains("\"Warn\""), "{page}");
    });
    println!("a_crashed_page_takes_its_dialog_with_it passed");
}

async fn next_dialog_event(
    events: &mut tokio::sync::broadcast::Receiver<clast_browser_engine::TabEvent>,
) -> TabEventKind {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .expect("dialog event")
            .unwrap();
        if matches!(
            event.kind,
            TabEventKind::DialogOpened(_) | TabEventKind::DialogClosed
        ) {
            return event.kind;
        }
    }
}

fn pump(run_loop: &NSRunLoop) {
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

fn run_on_worker<T: Send + 'static>(
    runtime: &Runtime,
    run_loop: &NSRunLoop,
    future: impl Future<Output = T> + Send + 'static,
) -> T {
    run_on_worker_checked(runtime, run_loop, || {}, future)
}

fn run_on_worker_checked<T: Send + 'static>(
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

fn exercise_host(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.expect("create host context");
        let tab = context.open_tab(None).await.expect("open host tab");
        (context, tab)
    });
    let view = context.view(mtm, &tab).expect("get host tab view");
    assert!(view.window().is_none(), "tab starts unparented");
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        exercise_hosted_page(&context, &tab, "unparented")
            .await
            .expect("drive the unparented view");
        (context, tab)
    });
    println!("WebKit hosting tripwire passed for unparented view");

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

    let cover = test_window(mtm, window.frame());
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

async fn exercise_hosted_page(context: &impl Context, tab: &TabId, state: &str) -> Result<()> {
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
    use Capability::{History, Input, Navigate, Open, Screenshot, Snapshot};

    let expected = [
        Open,
        Navigate,
        History,
        Snapshot,
        Capability::SnapshotRoot,
        Input,
        Capability::Press,
        Capability::KeyHold,
        Capability::Fill,
        Capability::SelectOption,
        Capability::Paste,
        Capability::Upload,
        Screenshot,
        Capability::Pick,
        Capability::Markers,
        Capability::Anchor,
        Capability::Locate,
        Capability::Describe,
        Capability::Inspect,
        Capability::Dialogs,
        Capability::Console,
        Capability::Network,
        Capability::RequestDetails,
        Capability::Traffic,
    ];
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
    let subtree = context
        .snapshot_root(&counter, reference)
        .await
        .expect("snapshot the button's subtree");
    assert_eq!(subtree.revision, info.revision);
    assert!(
        subtree.text.starts_with("- button \"Add one\"") && !subtree.text.contains("Count"),
        "{}",
        subtree.text
    );
    assert!(matches!(
        context.snapshot_root(&counter, "e999999").await,
        Err(EngineError::UnknownRef(_))
    ));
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
    assert_unsupported_operations(&context, &counter).await;
    assert_locates(&context, &counter, reference).await;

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
    let stale = context.is_visible(&counter, reference).await;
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
    // A covered element still counts as visible; one hidden by CSS does not.
    let mask = context
        .locate(&counter, "#under")
        .await
        .expect("locate Under");
    assert_eq!(
        mask.as_ref().map(|m| m.r#ref.as_str()),
        Some(ref_of(&under)),
        "the snapshot's ref"
    );
    assert!(
        context
            .is_visible(&counter, ref_of(&under))
            .await
            .expect("check Under")
    );
    let hidden = context
        .locate(&counter, "span[style]")
        .await
        .expect("locate the hidden span")
        .expect("the hidden span exists")
        .r#ref;
    assert!(
        !context
            .is_visible(&counter, &hidden)
            .await
            .expect("check the span")
    );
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

/// #819: CSS selectors resolve as on Chromium, in the snapshot's ref series.
async fn assert_locates(context: &impl Context, tab: &TabId, reference: &str) {
    let found = context.locate(tab, "button").await.expect("locate button");
    assert_eq!(
        found,
        Some(Located {
            r#ref: reference.to_owned(),
            more: false
        }),
        "a snapshot's ref is kept, and the button is the one match"
    );
    let several = context.locate(tab, "body *").await.expect("locate several");
    assert!(several.is_some_and(|s| s.more), "several elements match");
    let heading = context
        .locate(tab, "#h")
        .await
        .expect("locate heading")
        .expect("the heading exists")
        .r#ref;
    assert_ne!(heading, reference);
    let again = context
        .locate(tab, "h1")
        .await
        .expect("locate heading again");
    assert_eq!(
        again.as_ref().map(|a| a.r#ref.as_str()),
        Some(heading.as_str()),
        "one element, one ref"
    );
    assert!(
        context
            .is_visible(tab, &heading)
            .await
            .expect("check heading")
    );
    let shown = context
        .snapshot_root(tab, &heading)
        .await
        .expect("snapshot the located heading");
    assert!(shown.text.contains("Count: 0"), "{}", shown.text);
    assert_eq!(
        context
            .locate(tab, "#missing")
            .await
            .expect("locate nothing"),
        None
    );
    assert!(
        matches!(
            context.locate(tab, "p[").await,
            Err(EngineError::InvalidSelector(ref s)) if s == "p["
        ),
        "a selector that does not parse"
    );
    assert!(matches!(
        context.is_visible(tab, "e999999").await,
        Err(EngineError::UnknownRef(_))
    ));
}

async fn assert_unsupported_operations(context: &impl Context, tab: &TabId) {
    use Capability::{Budget, ChromiumRecord, ChromiumTrace, Network};

    let artifacts = tempfile::tempdir().expect("create disposable artifact directory");
    let trace = artifacts.path().join("trace.json");
    let recording = artifacts.path().join("capture.webm");
    assert_unsupported(ChromiumTrace, context.trace_start(tab).await);
    assert_unsupported(ChromiumTrace, context.trace_stop(tab, &trace).await);
    assert_unsupported(ChromiumRecord, context.record_start(tab, &recording).await);
    assert_unsupported(ChromiumRecord, context.record_stop(tab).await);
    assert!(!trace.exists() && !recording.exists());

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
