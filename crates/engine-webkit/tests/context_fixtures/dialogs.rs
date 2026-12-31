use std::time::Duration;

use clast_browser_engine::{Capability, Context, DialogKind, Engine, EngineError, TabEventKind};
use clast_browser_engine_webkit::{Mouse, WebKitEngine};
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;
use tokio::runtime::Runtime;

use super::{fixture_url, next_dialog_event, ref_of, run_on_worker};

pub(super) async fn dialogs_block_the_page_until_answered(engine: &WebKitEngine) {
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
    let mut answered = None;
    for (name, accept, text, kind, logged) in cases {
        let opened = context.click(&tab, &button(name)).await;
        let Err(EngineError::DialogOpened(dialog)) = opened else {
            panic!("{name}: expected DialogOpened, got {opened:?}");
        };
        assert_eq!((dialog.kind, dialog.url.as_str()), (kind, url.as_str()));
        if kind == DialogKind::Prompt {
            assert_eq!(dialog.default_prompt.as_deref(), Some("anon"));
        }
        let (id, shown) = context.identified_dialog(&tab).await.unwrap().unwrap();
        assert_eq!(shown, dialog);
        assert_eq!(
            next_dialog_event(&mut events).await,
            TabEventKind::DialogOpened(dialog, Some(id))
        );
        // An answer for the dialog before leaves this one open.
        if let Some(before) = answered.replace(id) {
            assert_ne!(before, id);
            let late = context.answer_identified_dialog(&tab, before, accept, text);
            let late = late.await;
            assert!(matches!(late, Err(EngineError::NoDialog(_))), "{late:?}");
            assert!(context.dialog(&tab).await.unwrap().is_some());
        }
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
        context
            .answer_identified_dialog(&tab, id, accept, text)
            .await
            .unwrap();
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
        TabEventKind::DialogOpened(..)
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

/// The blocked page cannot run the picker's cancel, so the pick ends without it.
pub(super) async fn a_pick_ends_under_a_dialog(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let url = fixture_url("dialogs.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let mut events = context.events().unwrap();
    let page = context.snapshot(&tab).await.unwrap().text;
    let button = |name: &str| ref_of(page.lines().find(|l| l.contains(name)).unwrap()).to_owned();
    context.click(&tab, &button("Slow")).await.unwrap();
    context.pick_start(&tab).await.unwrap();
    assert!(matches!(
        next_dialog_event(&mut events).await,
        TabEventKind::DialogOpened(..)
    ));
    let cancelled = async {
        context.pick_cancel(&tab).await.unwrap();
        while events.recv().await.unwrap().kind != TabEventKind::PickCancelled {}
    };
    let cancelled = tokio::time::timeout(Duration::from_secs(5), cancelled).await;
    assert!(cancelled.is_ok(), "the pick goes on behind the dialog");
    assert!(context.dialog(&tab).await.unwrap().is_some());
    context.answer_dialog(&tab, true, None).await.unwrap();
    // The picker would keep a trusted click from the page.
    let placed = context
        .place(&tab, &button("Count"), vec![[0.5, 0.5]], false, true, true)
        .await
        .unwrap();
    for event in [Mouse::Down(placed.points[0]), Mouse::Up(placed.points[0])] {
        context.mouse(&tab, event).await.unwrap();
    }
    let after = context.snapshot(&tab).await.unwrap().text;
    assert!(after.contains("count 1"), "{after}");
    println!("a_pick_ends_under_a_dialog passed");
}

/// The content process ending with a dialog open: the dialog closes, and
/// the tab reloads instead of refusing with `DialogOpen` (#957).
pub(super) fn a_crashed_page_takes_its_dialog_with_it(
    mtm: MainThreadMarker,
    runtime: &Runtime,
    run_loop: &NSRunLoop,
) {
    let engine = WebKitEngine::new(mtm);
    let (context, tab, left) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let left = super::files::count_left(&context);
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
        (context, tab, left)
    });
    let left_before = left.load(std::sync::atomic::Ordering::Relaxed);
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
        let left = left.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(left, left_before + 1, "its questions about files end");
        context.reload(&tab).await.unwrap();
        let page = context.snapshot(&tab).await.unwrap().text;
        assert!(page.contains("\"Warn\""), "{page}");
    });
    println!("a_crashed_page_takes_its_dialog_with_it passed");
}
