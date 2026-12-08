//! HTML drag and drop with native pointer input: the page gets the whole
//! drag, and the person's cursor, frontmost app, key window and drag
//! pasteboard stay as they were.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use clast_browser_engine::geometry::interpolate;
use clast_browser_engine::{Context, Engine, EngineError, Result, TabId};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{
    NSEvent, NSEventModifierFlags, NSEventType, NSPasteboard, NSPasteboardNameDrag, NSView,
    NSWindow,
};
use objc2_foundation::{NSPoint, NSProcessInfo, NSRect, NSRunLoop, NSSize};
use objc2_web_kit::WKWebView;
use tokio::runtime::Runtime;

use super::keys::{ANY_INPUT, assert_no_desktop_input_apis, desktop, since_input};
use super::picker::eval;
use super::pointer::{PERSON_BUTTONS, eval_until};
use super::{fixture_url, run_on_worker, test_window, wait_for_occlusion};

const LOG: &str = "log.textContent.trim()";
const A: [f64; 2] = [95.0, 115.0];
const B: [f64; 2] = [315.0, 115.0];
const C: [f64; 2] = [515.0, 115.0];

struct Page<'a> {
    runtime: &'a Runtime,
    run_loop: &'a NSRunLoop,
    context: Arc<WebKitContext>,
    tab: TabId,
    view: Retained<WKWebView>,
}

impl Page<'_> {
    fn send(&self, events: Vec<Mouse>) -> Result<()> {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            for event in events {
                context.mouse(&tab, event).await?;
            }
            Ok(())
        })
    }

    /// Presses on A and moves to `to` in two calls.
    fn press_and_move(&self, to: [f64; 2]) {
        self.clear();
        self.send(vec![Mouse::Down(A)]).unwrap();
        let near = [A[0] + 30.0, A[1]];
        let moved = |at| Mouse::Move { at, held: true };
        self.send(vec![moved(near), moved(to)]).unwrap();
    }

    fn clear(&self) {
        self.eval("log.textContent = ''; ''");
    }

    fn eval(&self, script: &str) -> String {
        eval(self.run_loop, &self.view, script)
    }

    #[track_caller]
    fn logged(&self, want: &str) {
        assert_eq!(
            eval_until(self.run_loop, &self.view, LOG, |v| v == want),
            want
        );
    }
}

fn drag_pasteboard() -> isize {
    // SAFETY: AppKit initializes this immutable constant.
    NSPasteboard::pasteboardWithName(unsafe { NSPasteboardNameDrag }).changeCount()
}

/// Runs `work` while the page view's `method` does nothing and returns nil.
fn without<T>(method: Sel, work: impl FnOnce() -> T) -> T {
    extern "C-unwind" fn nothing() -> *mut AnyObject {
        std::ptr::null_mut()
    }
    let class = AnyClass::get(c"ClastPageView").unwrap();
    let method = class.instance_method(method).unwrap();
    // SAFETY: the stand-in reads no argument, and its nil answers both a
    // method without a result and one that returns an object.
    let original = unsafe {
        method.set_implementation(std::mem::transmute::<
            extern "C-unwind" fn() -> *mut AnyObject,
            Imp,
        >(nothing))
    };
    let result = work();
    // SAFETY: the method's own implementation.
    unsafe { method.set_implementation(original) };
    result
}

fn window_with(mtm: MainThreadMarker, view: &WKWebView) -> (Retained<NSWindow>, Retained<NSView>) {
    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(640.0, 480.0));
    let window = test_window(mtm, frame);
    let parent = NSView::initWithFrame(NSView::alloc(mtm), frame);
    window.setContentView(Some(&parent));
    view.setFrame(frame);
    parent.addSubview(view);
    window.center();
    window.orderFrontRegardless();
    (window, parent)
}

/// While the person holds their button in another page, where they may
/// start a drag, the agent's held move waits and the drag pasteboard is
/// theirs. Then the agent's drag runs.
fn the_persons_press_goes_first(page: &Page, mtm: MainThreadMarker) {
    let context = page.context.clone();
    let other = run_on_worker(page.runtime, page.run_loop, async move {
        let url = fixture_url("drag.html");
        context.open_tab(Some(&url)).await.unwrap()
    });
    page.clear();
    page.send(vec![Mouse::Down(A)]).unwrap();
    PERSON_BUTTONS.store(1, Ordering::SeqCst);
    let press = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDown,
        NSPoint::new(500.0, 20.0),
        NSEventModifierFlags::empty(),
        NSProcessInfo::processInfo().systemUptime(),
        0,
        None,
        7,
        1,
        1.0,
    )
    .unwrap();
    page.context.view(mtm, &other).unwrap().mouseDown(&press);

    let (context, tab) = (page.context.clone(), page.tab.clone());
    let drag = page.runtime.spawn(async move {
        for at in [[A[0] + 30.0, A[1]], B] {
            context.mouse(&tab, Mouse::Move { at, held: true }).await?;
        }
        context.mouse(&tab, Mouse::Up(B)).await
    });
    let waiting = Instant::now();
    while waiting.elapsed() < Duration::from_millis(300) {
        super::pump(page.run_loop);
    }
    assert!(!drag.is_finished(), "the agent's move waits");
    assert_eq!(page.eval(LOG), "mousedown:a");
    // SAFETY: AppKit initializes this immutable constant.
    let name = unsafe { NSPasteboardNameDrag };
    assert_eq!(&*NSPasteboard::pasteboardWithName(name).name(), name);

    PERSON_BUTTONS.store(0, Ordering::SeqCst);
    while !drag.is_finished() {
        super::pump(page.run_loop);
    }
    page.runtime.block_on(drag).unwrap().unwrap();
    page.logged(
        "mousedown:a dragstart:a dragenter:a dragenter:b dragleave:a drop:b=card dragend:a=move",
    );
    let context = page.context.clone();
    run_on_worker(page.runtime, page.run_loop, async move {
        context.close_tab(&other).await.unwrap();
    });
}

pub(super) fn exercise_drag(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let started = std::time::Instant::now();
    let before = desktop(mtm);
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        context.require_window_for_input();
        let tab = context
            .open_tab(Some(&fixture_url("drag.html")))
            .await
            .unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    let (window, parent) = window_with(mtm, &view);
    wait_for_occlusion(run_loop, &window, false);
    let page = Page {
        runtime,
        run_loop,
        context: context.clone(),
        tab: tab.clone(),
        view: view.clone(),
    };
    let dropped = "mousedown:a dragstart:a dragenter:a dragenter:x dragleave:a dragenter:b \
                   dragleave:x drop:b=card dragend:a=move";

    // One drag along a path, in the hosted engine's events.
    let moved = |at| Mouse::Move { at, held: true };
    let mut path = vec![Mouse::Move { at: A, held: false }, Mouse::Down(A)];
    path.extend(interpolate(&[A, B]).into_iter().map(moved));
    path.push(Mouse::Up(B));
    let pasteboard = drag_pasteboard();
    page.send(path).unwrap();
    assert_eq!(drag_pasteboard(), pasteboard, "the drag pasteboard changed");
    page.logged(dropped);

    // The same across calls, resting on the target.
    page.press_and_move([210.0, 115.0]);
    page.send(vec![moved(B), moved(B)]).unwrap();
    let up = std::time::Instant::now();
    page.send(vec![Mouse::Up(B)]).unwrap();
    // Without WebKit's word that the drop ran, the engine waits a second.
    assert!(up.elapsed().as_millis() < 900, "{:?}", up.elapsed());
    page.logged(dropped);

    // Let go over an element that takes no drop.
    page.press_and_move(C);
    page.send(vec![Mouse::Up(C)]).unwrap();
    page.logged(
        "mousedown:a dragstart:a dragenter:a dragenter:c dragleave:a dragleave:c dragend:a=none",
    );

    // A takeover in mid-drag, over an element that would take the drop.
    page.press_and_move(B);
    let (shared, id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.release_pointer(&id).await.unwrap();
    });
    let cancelled =
        "mousedown:a dragstart:a dragenter:a dragenter:b dragleave:a dragleave:b dragend:a=none";
    page.logged(cancelled);
    assert!(matches!(
        page.send(vec![moved(B)]),
        Err(EngineError::Interrupted(_))
    ));

    // Hovers after a drag reach the page, unpressed, and select no text.
    page.eval(
        "globalThis.hovers = []; \
         addEventListener('mousemove', (e) => hovers.push([e.clientX, e.buttons])); ''",
    );
    let hover = |at| Mouse::Move { at, held: false };
    page.send(vec![hover(B), hover(C), hover([30.0, 230.0])])
        .unwrap();
    assert_eq!(
        page.eval("JSON.stringify(hovers)"),
        "[[315,0],[515,0],[30,0]]"
    );
    assert_eq!(page.eval("getSelection().toString()"), "");

    // The view leaving its window ends a drag as a takeover does.
    page.press_and_move(B);
    view.removeFromSuperview();
    page.logged(cancelled);
    parent.addSubview(&view);

    // The next click is an ordinary one.
    page.clear();
    page.send(vec![hover(B), Mouse::Down(B), Mouse::Up(B)])
        .unwrap();
    page.logged("mousedown:b mouseup:b click:b");

    // A page that refuses the drag keeps the mouse events.
    page.eval("addEventListener('dragstart', (e) => e.preventDefault(), { once: true }); ''");
    page.press_and_move(B);
    page.send(vec![Mouse::Up(B)]).unwrap();
    page.logged("mousedown:a dragstart:a mouseup:b");

    // A drop whose handler opens a dialog still ends as a drop.
    page.eval("b.addEventListener('drop', () => alert('dropped'), { once: true }); ''");
    page.press_and_move(B);
    let up = page.send(vec![Mouse::Up(B)]);
    assert!(matches!(up, Err(EngineError::DialogOpened(_))), "{up:?}");
    let (shared, id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.answer_dialog(&id, true, None).await.unwrap();
    });
    page.logged(
        "mousedown:a dragstart:a dragenter:a dragenter:b dragleave:a drop:b=card dragend:a=move",
    );

    // A drag out of a frame, whose events the main document never sees.
    page.eval(
        "const f = document.createElement('iframe'); f.id = 'f'; \
         f.style.cssText = 'position:absolute;border:0;left:20px;top:40px;width:150px;height:150px'; \
         f.srcdoc = `<body style='margin:0'><div draggable=true style='height:150px' \
           ondragstart='event.dataTransfer.setData(\"text/plain\", \"framed\")' \
           ondragend='parent.log.textContent += \" dragend:\" + event.dataTransfer.dropEffect'>F</div>`; \
         f.onload = () => { f.dataset.ready = 'yes'; }; document.body.append(f); ''",
    );
    let ready = "String(f.dataset.ready)";
    assert_eq!(eval_until(run_loop, &view, ready, |v| v == "yes"), "yes");
    page.press_and_move(B);
    page.send(vec![Mouse::Up(B)]).unwrap();
    let want = "drop:b=framed dragend:";
    let log = eval_until(run_loop, &view, LOG, |v| v.contains(want));
    assert!(log.contains(want) && !log.contains("dragend:none"), "{log}");
    page.eval("f.remove(); ''");

    the_persons_press_goes_first(&page, mtm);

    // A drag ends with its document: the next one gets no drop, and the
    // release or move that was to go on with the drag fails once.
    for next in [Mouse::Up(B), moved(B)] {
        page.press_and_move(B);
        let (shared, id) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            let url = fixture_url("drag.html");
            shared.navigate(&id, &url).await.unwrap();
        });
        let stopped = page.send(vec![next]);
        assert!(
            matches!(stopped, Err(EngineError::Interrupted(_))),
            "{next:?}: {stopped:?}"
        );
        page.send(vec![Mouse::Up(B)]).unwrap();
        page.logged("");
    }

    // A drag WebKit started without handing it over fails, and the button
    // goes up on the page too.
    page.send(vec![Mouse::Down(A)]).unwrap();
    let lost = without(sel!(beginDraggingSessionWithItems:event:source:), || {
        page.send(vec![moved([A[0] + 30.0, A[1]]), moved(B)])
    });
    assert!(
        matches!(&lost, Err(EngineError::Interrupted(m)) if m.contains("HTML drag")),
        "{lost:?}"
    );
    let held = page.send(vec![moved(B)]);
    assert!(matches!(held, Err(EngineError::Interrupted(_))), "{held:?}");
    page.logged("mousedown:a dragstart:a mouseup:a");

    let after = desktop(mtm);
    assert!(!after.active && !after.key_window, "{after:?}");
    assert_ne!(after.frontmost, Some(std::process::id().cast_signed()));
    // Someone else may use this desktop meanwhile. The engine holds no API
    // that moves the cursor.
    if since_input(ANY_INPUT) > started.elapsed().as_secs_f64() {
        assert_eq!(after.frontmost, before.frontmost);
    }
    assert_no_desktop_input_apis();
    window.close();
    println!("html_drags_reach_the_page_without_the_window_server passed");
}
