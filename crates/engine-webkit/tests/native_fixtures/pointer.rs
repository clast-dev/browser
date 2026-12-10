//! Pointer input (#817) sends native mouse events to a view in a window
//! that is not key, in an app that is not active: the page sees trusted
//! events at the placed points, and the person's frontmost app, key window
//! and cursor stay as they were.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use clast_browser_engine::geometry::interpolate;
use clast_browser_engine::{Context, Engine, EngineError, Refusal, TabId};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use objc2::runtime::{AnyClass, Imp, Sel};
use objc2::{ClassType, MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSEvent, NSView};
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize};
use tokio::runtime::Runtime;

use super::keys::{assert_no_desktop_input_apis, desktop};
use super::picker::eval;
use super::{fixture_url, ref_of, run_on_worker, test_window, wait_for_occlusion};

/// The buttons [`stand_in_for_the_persons_mouse`] reports pressed.
pub(super) static PERSON_BUTTONS: AtomicUsize = AtomicUsize::new(0);

/// Makes the hardware's buttons [`PERSON_BUTTONS`] for this process. Runs
/// before the engine's first mouse event, which wraps the same method.
pub(super) fn stand_in_for_the_persons_mouse() {
    type Pressed = extern "C-unwind" fn(&AnyClass, Sel) -> usize;
    extern "C-unwind" fn pressed(_: &AnyClass, _: Sel) -> usize {
        PERSON_BUTTONS.load(Ordering::SeqCst)
    }
    let method = NSEvent::class()
        .class_method(sel!(pressedMouseButtons))
        .unwrap();
    // SAFETY: the stand-in has the method's signature.
    unsafe { method.set_implementation(std::mem::transmute::<Pressed, Imp>(pressed)) };
}

fn line_ref(text: &str, needle: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("snapshot has no {needle}: {text}"));
    ref_of(line).to_owned()
}

/// `expr` once it satisfies `done`, or its last value after 5 s. A reply to
/// a mouse event can come back while WebKit still holds a coalesced move.
pub(super) fn eval_until(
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
        context.park_for_input();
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

    // A box dragged at content-box fractions reads back from the canvas,
    // also while the person holds their own button down somewhere.
    let shared = context.clone();
    let tab_id = tab.clone();
    PERSON_BUTTONS.store(1, Ordering::SeqCst);
    // With an editable focused, WebKit asks the input method about each
    // event first. The press would take the focus.
    eval(
        run_loop,
        &view,
        "const i = document.createElement('input'); i.id = 'field'; document.body.append(i); \
         i.focus({ preventScroll: true }); \
         board.addEventListener('mousedown', (e) => e.preventDefault(), { once: true }); ''",
    );
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let board = line_ref(&text, "canvas \"Board\"");
        drag(&shared, &tab_id, &board, vec![[0.1, 0.2], [0.3, 0.7]]).await;
    });
    // Outside the agent's events, the hardware's buttons still count.
    assert_eq!(NSEvent::pressedMouseButtons(), 1);
    PERSON_BUTTONS.store(0, Ordering::SeqCst);
    assert_eq!(
        eval(run_loop, &view, "document.activeElement.id"),
        "field",
        "the field kept the focus"
    );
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

    // The covering element is named by a slice of its id. Cut inside an
    // emoji, the slice ends in half a surrogate pair.
    eval(
        run_loop,
        &view,
        // Inline, the cover keeps the place its `#cover` rule gave it.
        "cover.style.cssText = 'position: absolute; inset: 0'; \
         cover.id = 'a'.repeat(75) + '\\uD83D\\uDE00'; ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    let refused = run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let hidden = line_ref(&text, "button \"Hidden\"");
        shared
            .place(&tab_id, &hidden, vec![[0.5, 0.5]], false, true, true)
            .await
    });
    eval(
        run_loop,
        &view,
        "const c = document.querySelector('[id^=aaa]'); c.id = 'cover'; c.style.cssText = ''; ''",
    );
    // `div#` and 75 units leave the emoji's high surrogate at unit 80.
    let by = format!("div#{}\u{FFFD} covers the point", "a".repeat(75));
    assert!(
        matches!(&refused, Err(EngineError::PointRefused(_, Refusal::Covered, m)) if m.contains(&by)),
        "{refused:?}"
    );

    // A wheel over an inner scroller moves just that scrollport.
    let shared = context.clone();
    let tab_id = tab.clone();
    let at = run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let scroller = line_ref(&text, "listbox \"Scroller\"");
        shared
            .place(&tab_id, &scroller, vec![[30.0, 30.0]], false, false, true)
            .await
            .unwrap()
            .points[0]
    });
    let page_before = eval(run_loop, &view, "String(scrollY)");
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        shared
            .mouse(&tab_id, Mouse::Wheel(at, [0.0, 120.0]))
            .await
            .unwrap();
    });
    let inner = eval_until(run_loop, &view, "String(scroller.scrollTop)", |v| {
        v.parse::<f64>().is_ok_and(|y| (y - 120.0).abs() <= 1.0)
    });
    let page_after = eval(run_loop, &view, "String(scrollY)");
    assert!(
        (inner.parse::<f64>().unwrap() - 120.0).abs() <= 1.0,
        "inner scrollTop {inner}, page scrollY {page_before} -> {page_after}"
    );
    assert_eq!(page_after, page_before);

    // The point starts clipped by two scrollports, even though the target
    // itself can be scrolled into view without revealing the point. The
    // inner one is `overflow: hidden`, which still scrolls from script.
    eval(
        run_loop,
        &view,
        "scroller.innerHTML = '<div style=\"height:200px\"></div>\
         <div id=\"inner\" style=\"height:160px; overflow:hidden; border:4px solid\">\
         <div id=\"target\" role=\"button\" aria-label=\"Clipped\" style=\"height:360px\"></div></div>'; \
         target.addEventListener('click', (e) => { \
         const r = target.getBoundingClientRect(); \
         target.dataset.click = JSON.stringify([e.clientX - r.left, e.clientY - r.top, e.isTrusted]); }); ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let target = line_ref(&text, "button \"Clipped\"");
        let at = shared
            .place(&tab_id, &target, vec![[45.0, 280.0]], false, false, true)
            .await
            .unwrap()
            .points[0];
        shared.mouse(&tab_id, Mouse::Down(at)).await.unwrap();
        shared.mouse(&tab_id, Mouse::Up(at)).await.unwrap();
    });
    let click = eval_until(run_loop, &view, "target.dataset.click || ''", |v| {
        !v.is_empty()
    });
    let (x, y, trusted): (f64, f64, bool) = serde_json::from_str(&click).expect("clipped click");
    assert!(
        (x - 45.0).abs() <= 1.0 && (y - 280.0).abs() <= 1.0 && trusted,
        "{click}"
    );
    let offsets = eval(
        run_loop,
        &view,
        "JSON.stringify([scroller.scrollTop, inner.scrollTop])",
    );
    let [outer, inner]: [f64; 2] = serde_json::from_str(&offsets).unwrap();
    assert!(outer > 120.0 && inner > 0.0, "{offsets}");

    // A target above the viewport, with a fixed header the page's
    // scroll-padding accounts for: placement puts the point below it. The
    // margin leaves the page room to scroll the target down to the padding.
    eval(
        run_loop,
        &view,
        "document.body.insertAdjacentHTML('afterbegin', \
         '<div id=\"header\" style=\"position:fixed; top:0; left:0; right:0; height:60px; \
         background:#fff; z-index:9\"></div>\
         <div id=\"lead\" role=\"button\" aria-label=\"Top\" style=\"height:40px; margin-top:200px\"></div>'); \
         document.body.insertAdjacentHTML('beforeend', '<div id=\"spacer\" style=\"height:3000px\"></div>'); \
         document.documentElement.style.scrollPaddingTop = '60px'; \
         scrollTo(0, document.documentElement.scrollHeight); \
         lead.addEventListener('click', (e) => { \
         const r = lead.getBoundingClientRect(); \
         lead.dataset.click = JSON.stringify([e.clientX - r.left, e.clientY - r.top]); }); ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let text = shared.snapshot(&tab_id).await.unwrap().text;
        let target = line_ref(&text, "button \"Top\"");
        let at = shared
            .place(&tab_id, &target, vec![[10.0, 10.0]], false, false, true)
            .await
            .expect("a point below the fixed header")
            .points[0];
        shared.mouse(&tab_id, Mouse::Down(at)).await.unwrap();
        shared.mouse(&tab_id, Mouse::Up(at)).await.unwrap();
    });
    let click = eval_until(run_loop, &view, "lead.dataset.click || ''", |v| {
        !v.is_empty()
    });
    let [x, y]: [f64; 2] = serde_json::from_str(&click).expect("header click");
    assert!(
        (x - 10.0).abs() <= 1.0 && (y - 10.0).abs() <= 1.0,
        "{click}"
    );
    eval(
        run_loop,
        &view,
        "header.remove(); lead.remove(); spacer.remove(); \
         document.documentElement.style.scrollPaddingTop = ''; ''",
    );

    // The wheel scrolls the page under the pointer by its delta, as a
    // trusted wheel event.
    eval(
        run_loop,
        &view,
        "scrollTo(0, 0); addEventListener('wheel', (e) => { document.body.dataset.wheel = \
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
        shared.mouse(&tab_id, Mouse::Up(at)).await.unwrap();
    });
    parent.addSubview(&view);
    eval(run_loop, &view, "log.textContent = ''; ''");
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let at = [at[0] + 10.0, at[1] + 10.0];
        // Back in a window, the released drag does not go on unpressed.
        assert!(matches!(
            shared.mouse(&tab_id, Mouse::Move { at, held: true }).await,
            Err(EngineError::Interrupted(_))
        ));
        shared
            .mouse(&tab_id, Mouse::Move { at, held: false })
            .await
            .unwrap();
    });
    let hovered = eval_until(run_loop, &view, log, |v| v.contains("hover 30,30"));
    assert!(hovered.contains("hover 30,30"), "{hovered}");

    // A press whose handler opens a dialog holds the button; the release
    // the blocked page cannot take still ends that hold (#957).
    eval(
        run_loop,
        &view,
        "board.addEventListener('mousedown', () => alert('pressed'), { once: true }); log.textContent = ''; ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let at = [at[0] + 20.0, at[1] + 20.0];
        let pressed = shared.mouse(&tab_id, Mouse::Down(at)).await;
        assert!(
            matches!(pressed, Err(EngineError::DialogOpened(_))),
            "{pressed:?}"
        );
        assert!(matches!(
            shared.release_pointer(&tab_id).await,
            Err(EngineError::DialogOpen(_))
        ));
        shared.answer_dialog(&tab_id, true, None).await.unwrap();
        shared
            .mouse(&tab_id, Mouse::Move { at, held: false })
            .await
            .unwrap();
    });
    let hovered = eval_until(run_loop, &view, log, |v| v.contains("hover 40,40"));
    assert!(hovered.contains("hover 40,40"), "{hovered}");

    // A script that opens a second dialog as soon as the first is answered
    // can have it open before the service's release arrives. That release
    // is refused, and the page still gets its one `mouseup` after the
    // second answer (#231).
    eval(
        run_loop,
        &view,
        "window.ups = 0; board.addEventListener('mouseup', () => { ups += 1; }); \
         board.addEventListener('mousedown', () => { alert('first'); alert('second'); }, { once: true }); ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let at = [50.0, 50.0];
        let pressed = shared.mouse(&tab_id, Mouse::Down(at)).await;
        assert!(
            matches!(pressed, Err(EngineError::DialogOpened(_))),
            "{pressed:?}"
        );
        shared.answer_dialog(&tab_id, true, None).await.unwrap();
        for _ in 0..500 {
            if shared.dialog(&tab_id).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(shared.dialog(&tab_id).await.unwrap().is_some());
        assert!(matches!(
            shared.release_pointer(&tab_id).await,
            Err(EngineError::DialogOpen(_))
        ));
        shared.answer_dialog(&tab_id, true, None).await.unwrap();
    });
    let ups = eval_until(run_loop, &view, "String(ups)", |v| v != "0");
    assert_eq!(ups, "1");
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let at = [50.0, 50.0];
        shared.mouse(&tab_id, Mouse::Down(at)).await.unwrap();
        shared.mouse(&tab_id, Mouse::Up(at)).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, "String(ups)"), "2");

    // The `mouseup` that the answer lets through opens a dialog of its own:
    // the answer still returns at once rather than wait on the blocked page.
    eval(
        run_loop,
        &view,
        "board.addEventListener('mousedown', () => alert('down'), { once: true }); \
         board.addEventListener('mouseup', () => alert('up'), { once: true }); ''",
    );
    let shared = context.clone();
    let tab_id = tab.clone();
    run_on_worker(runtime, run_loop, async move {
        let at = [50.0, 50.0];
        let pressed = shared.mouse(&tab_id, Mouse::Down(at)).await;
        assert!(
            matches!(pressed, Err(EngineError::DialogOpened(_))),
            "{pressed:?}"
        );
        assert!(matches!(
            shared.release_pointer(&tab_id).await,
            Err(EngineError::DialogOpen(_))
        ));
        let started = std::time::Instant::now();
        shared.answer_dialog(&tab_id, true, None).await.unwrap();
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        for _ in 0..500 {
            if shared.dialog(&tab_id).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(shared.dialog(&tab_id).await.unwrap().is_some());
        shared.answer_dialog(&tab_id, true, None).await.unwrap();
    });
    assert_eq!(eval(run_loop, &view, "String(ups)"), "3");

    let after = desktop(mtm);
    assert!(!after.active && !after.key_window, "{after:?}");
    assert!(!window.isKeyWindow());
    assert_ne!(after.frontmost, Some(own));
    assert_no_desktop_input_apis();
    window.close();
    println!("pointer_sends_trusted_mouse_input_without_focus passed");
}
