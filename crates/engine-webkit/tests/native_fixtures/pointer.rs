//! Pointer input (#817) sends native mouse events to a view in a window
//! that is not key, in an app that is not active: the page sees trusted
//! events at the placed points, and the person's frontmost app, key window
//! and cursor stay as they were.

use std::sync::Arc;

use clast_browser_engine::geometry::interpolate;
use clast_browser_engine::{Context, Engine, EngineError, Refusal, TabId};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2_app_kit::NSView;
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

use super::keys::{assert_no_desktop_input_apis, desktop};
use super::picker::eval;
use super::{fixture_url, ref_of, run_on_worker, test_window, wait_for_occlusion};

fn line_ref(text: &str, needle: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("snapshot has no {needle}: {text}"));
    ref_of(line).to_owned()
}

/// `expr` once it satisfies `done`, or its last value after 5 s. A reply to
/// a mouse event can come back while WebKit still holds a coalesced move.
fn eval_until(
    run_loop: &NSRunLoop,
    view: &objc2_web_kit::WKWebView,
    expr: &str,
    done: impl Fn(&str) -> bool,
) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let value = eval(run_loop, view, expr);
        if done(&value) || std::time::Instant::now() >= deadline {
            return value;
        }
        super::pump(run_loop);
    }
}

/// Drags along `path` in the element behind `r` as the hosted engine does:
/// one placement, then a move, a press, short moves and a release.
async fn drag(context: &WebKitContext, tab: &TabId, r: &str, path: Vec<[f64; 2]>) {
    let placed = context
        .place(tab, r, path, false, true, true)
        .await
        .unwrap();
    let first = placed.points[0];
    context
        .mouse(
            tab,
            Mouse::Move {
                at: first,
                held: false,
            },
        )
        .await
        .unwrap();
    context.mouse(tab, Mouse::Down(first)).await.unwrap();
    let mut last = first;
    for p in interpolate(&placed.points) {
        context
            .mouse(tab, Mouse::Move { at: p, held: true })
            .await
            .unwrap();
        last = p;
    }
    context.mouse(tab, Mouse::Up(last)).await.unwrap();
}

pub(super) fn exercise_pointer(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let own = std::process::id().cast_signed();
    let before = desktop(mtm);
    assert!(!before.active, "the fixture starts inactive: {before:?}");

    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        context.require_window_for_input();
        let tab = context
            .open_tab(Some(&fixture_url("pointer.html")))
            .await
            .unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(640.0, 480.0));
    let window = test_window(mtm, frame);
    let parent = NSView::initWithFrame(NSView::alloc(mtm), frame);
    window.setContentView(Some(&parent));
    view.setFrame(frame);
    parent.addSubview(&view);
    window.center();
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);
    assert!(!window.isKeyWindow());
    let log = "log.textContent";

    // A box dragged at content-box fractions reads back from the canvas.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let board = line_ref(&text, "canvas \"Board\"");
        drag(&shared, &tab_id, &board, vec![[0.1, 0.2], [0.3, 0.7]]).await;
    });
    // A press and release on the same element ends in a click, as a
    // person's drag does.
    let want = "rect 30,40,90,140 trusted | click 90,140";
    assert_eq!(eval_until(run_loop, &view, log, |v| v == want), want);

    // A hover and a click land on their points, as trusted events.
    eval(
        run_loop,
        &view,
        "board.addEventListener('click', (e) => { board.dataset.click = e.isTrusted; }); ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let board = line_ref(&text, "canvas \"Board\"");
        let placed = shared
            .place(&tab_id, &board, vec![[150.0, 100.0]], false, false, true)
            .await
            .unwrap();
        let at = placed.points[0];
        shared
            .mouse(&tab_id, Mouse::Move { at, held: false })
            .await
            .unwrap();
    });
    let want = "rect 30,40,90,140 trusted | click 90,140 | hover 150,100";
    assert_eq!(eval_until(run_loop, &view, log, |v| v == want), want);
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let board = line_ref(&text, "canvas \"Board\"");
        let placed = shared
            .place(&tab_id, &board, vec![[10.0, 10.0]], false, false, true)
            .await
            .unwrap();
        let at = placed.points[0];
        shared
            .mouse(&tab_id, Mouse::Move { at, held: false })
            .await
            .unwrap();
        shared.mouse(&tab_id, Mouse::Down(at)).await.unwrap();
        shared.mouse(&tab_id, Mouse::Up(at)).await.unwrap();
    });
    let clicked = eval_until(run_loop, &view, log, |v| v.ends_with("click 10,10"));
    assert!(clicked.ends_with("click 10,10"), "{clicked}");
    assert_eq!(eval(run_loop, &view, "board.dataset.click"), "true");

    // A press meant for another document is refused at dispatch, with no
    // event, however recently its revision was checked.
    let before = eval(run_loop, &view, log);
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        assert!(matches!(
            shared
                .mouse_in(&tab_id, Mouse::Down([40.0, 40.0]), Some(u64::MAX))
                .await,
            Err(EngineError::StaleRevision(_))
        ));
    });
    assert_eq!(eval(run_loop, &view, log), before);

    // Refusals name the cause and the input path, before any event.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let refused = |r: &str, frac: bool, point: [f64; 2]| {
            let (shared, tab_id, r) = (shared.clone(), tab_id.clone(), r.to_owned());
            async move {
                match shared
                    .place(&tab_id, &r, vec![point], false, frac, true)
                    .await
                {
                    Err(EngineError::PointRefused(_, kind, message)) => {
                        assert!(message.ends_with("(input: native)"), "{message}");
                        (kind, message)
                    }
                    other => panic!("{r} was not refused: {other:?}"),
                }
            }
        };
        let hidden = line_ref(&text, "button \"Hidden\"");
        let (kind, message) = refused(&hidden, true, [0.5, 0.5]).await;
        assert_eq!(kind, Refusal::Covered);
        assert!(message.contains("div#cover"), "{message}");
        let tilted = line_ref(&text, "button \"Tilted\"");
        assert_eq!(
            refused(&tilted, true, [0.5, 0.5]).await.0,
            Refusal::Transformed
        );
        let board = line_ref(&text, "canvas \"Board\"");
        assert_eq!(
            refused(&board, true, [1.5, 0.5]).await.0,
            Refusal::OutsideBox
        );
        assert!(matches!(
            shared
                .place(&tab_id, "e999999", vec![], false, false, false)
                .await,
            Err(EngineError::UnknownRef(_))
        ));
    });

    // The wheel scrolls the page under the pointer by its delta, as a
    // trusted wheel event.
    eval(
        run_loop,
        &view,
        "addEventListener('wheel', (e) => { document.body.dataset.wheel = \
         `${e.deltaY} ${e.isTrusted}`; }, { passive: false }); \
         requestAnimationFrame(() => requestAnimationFrame(() => { \
         document.body.dataset.listening = 'yes'; })); ''",
    );
    // WebKit dispatches a wheel to the page only where a rendering update
    // has recorded a listener; before that it scrolls without the event.
    let listening = "String(document.body.dataset.listening)";
    assert_eq!(
        eval_until(run_loop, &view, listening, |v| v == "yes"),
        "yes"
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    let start = run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let board = line_ref(&text, "canvas \"Board\"");
        let placed = shared
            .place(&tab_id, &board, vec![[0.5, 0.5]], false, true, true)
            .await
            .unwrap();
        placed.points[0]
    });
    let before_wheel: f64 = eval(run_loop, &view, "String(scrollY)").parse().unwrap();
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared
            .mouse(
                &tab_id,
                Mouse::Move {
                    at: start,
                    held: false,
                },
            )
            .await
            .unwrap();
        shared
            .mouse(&tab_id, Mouse::Wheel(start, [0.0, 120.0]))
            .await
            .unwrap();
    });
    let scrolled = || -> f64 { eval(run_loop, &view, "String(scrollY)").parse().unwrap() };
    // A listener that may cancel the wheel runs before WebKit scrolls.
    let wheeled = || eval(run_loop, &view, "String(document.body.dataset.wheel)");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (scrolled() < before_wheel + 120.0 || wheeled() != "120 true")
        && std::time::Instant::now() < deadline
    {
        super::pump(run_loop);
    }
    assert_eq!(
        scrolled(),
        before_wheel + 120.0,
        "the wheel scrolled the page"
    );
    assert_eq!(wheeled(), "120 true");

    // A point below the fold is scrolled into view before it is placed.
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let far = line_ref(&text, "button \"Far\"");
        let placed = shared
            .place(&tab_id, &far, vec![[0.5, 0.5]], false, true, true)
            .await
            .unwrap();
        assert!(placed.points[0][1] < 480.0, "{:?}", placed.points);
    });

    // Detaching the view releases the button on the page before another
    // engine call arrives. A later hover is unpressed.
    let shared = context.clone();
    let tab_id = tab.clone();
    let at = run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let board = line_ref(&text, "canvas \"Board\"");
        let at = shared
            .place(&tab_id, &board, vec![[20.0, 20.0]], false, false, true)
            .await
            .unwrap()
            .points[0];
        shared.mouse(&tab_id, Mouse::Down(at)).await.unwrap();
        at
    });
    view.removeFromSuperview();
    let released = eval_until(run_loop, &view, log, |v| {
        v.contains("rect 20,20,20,20 trusted")
    });
    assert!(released.contains("rect 20,20,20,20 trusted"), "{released}");
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        assert!(matches!(
            shared.mouse(&tab_id, Mouse::Up(at)).await,
            Err(EngineError::ViewNotMounted(_))
        ));
    });
    parent.addSubview(&view);
    eval(run_loop, &view, "log.textContent = ''; ''");
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let at = [at[0] + 10.0, at[1] + 10.0];
        shared
            .mouse(&tab_id, Mouse::Move { at, held: false })
            .await
            .unwrap();
    });
    let hovered = eval_until(run_loop, &view, log, |v| v.contains("hover 30,30"));
    assert!(hovered.contains("hover 30,30"), "{hovered}");

    let after = desktop(mtm);
    assert!(!after.active && !after.key_window, "{after:?}");
    assert!(!window.isKeyWindow());
    assert_ne!(after.frontmost, Some(own));
    assert_no_desktop_input_apis();
    window.close();
    println!("pointer_sends_trusted_mouse_input_without_focus passed");
}
