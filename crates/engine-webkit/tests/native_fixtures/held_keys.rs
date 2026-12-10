//! `key_down` holds a key across calls: a held modifier goes into the tab's
//! later key, click and pointer events, and into nothing else: not another
//! tab, not the person's own key presses, not the desktop.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clast_browser_engine::{Chord, Context, Engine, HeldKey, TabId};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use objc2::runtime::{AnyClass, AnyObject, Imp, Method, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType, NSView};
use objc2_foundation::{NSPoint, NSRect, NSRunLoop, NSSize, NSString};
use objc2_web_kit::WKWebView;
use tokio::runtime::Runtime;

use super::keys::desktop;
use super::picker::eval;
use super::pointer::eval_until;
use super::{fixture_url, ref_of, run_on_worker, test_window, wait_for_occlusion};

/// Logs each input event as `type [key code] [modifiers]`.
const RECORD: &str = "globalThis.log = []; \
    for (const type of ['keydown', 'keyup', 'mousedown', 'mouseup', 'click', 'wheel']) { \
    addEventListener(type, (e) => { \
    const held = [['shift', e.shiftKey], ['ctrl', e.ctrlKey], ['alt', e.altKey], ['meta', e.metaKey]] \
        .filter(([, down]) => down).map(([name]) => name); \
    const key = e.key === undefined ? [] : [e.key, e.code]; \
    log.push([type, ...key, ...held, ...(e.isTrusted ? [] : ['untrusted'])].join(' ')); \
    }, true); } ''";

/// The events logged since the last call.
fn logged(run_loop: &NSRunLoop, view: &WKWebView) -> String {
    eval(run_loop, view, "log.splice(0).join('; ')")
}

fn held(name: &str) -> HeldKey {
    HeldKey::parse(name, 0).unwrap()
}

fn chord(key: &str) -> Chord {
    key.parse().unwrap()
}

/// The refs of the checkbox and the notes field.
async fn refs(context: &WebKitContext, tab: &TabId) -> (String, String) {
    let text = context.snapshot(tab).await.unwrap().text;
    let find = |needle: &str| {
        let line = text.lines().find(|line| line.contains(needle));
        ref_of(line.unwrap_or_else(|| panic!("snapshot has no {needle}: {text}"))).to_owned()
    };
    (find("checkbox \"Agree\""), find("textbox \"Notes\""))
}

async fn pointer_click(context: &WebKitContext, tab: &TabId, r: &str) {
    let placed = context
        .place(tab, r, vec![[0.5, 0.5]], false, true, true)
        .await
        .unwrap();
    let at = placed.points[0];
    for mouse in [
        Mouse::Move { at, held: false },
        Mouse::Down(at),
        Mouse::Up(at),
    ] {
        context.mouse(tab, mouse).await.unwrap();
    }
}

/// A wheel turn over the element, for the tab on screen only.
async fn wheel(context: &WebKitContext, tab: &TabId, r: &str) {
    let placed = context
        .place(tab, r, vec![[0.5, 0.5]], false, true, true)
        .await
        .unwrap();
    let turn = Mouse::Wheel(placed.points[0], [0.0, 10.0]);
    context.mouse(tab, turn).await.unwrap();
}

/// The context menus AppKit was asked to open since [`Menus::watch`].
static OPENED: AtomicUsize = AtomicUsize::new(0);

/// Stands in for `+[NSMenu popUpContextMenu:withEvent:forView:]`, so no menu
/// ever comes up on the desktop; dropping it puts AppKit's back.
struct Menus(Imp);

impl Menus {
    fn method() -> &'static Method {
        let class = AnyClass::get(c"NSMenu").expect("AppKit has NSMenu");
        class
            .class_method(sel!(popUpContextMenu:withEvent:forView:))
            .expect("NSMenu opens context menus")
    }

    fn watch() -> Self {
        type PopUp = extern "C-unwind" fn(&AnyClass, Sel, &AnyObject, &NSEvent, &NSView);
        extern "C-unwind" fn counted(_: &AnyClass, _: Sel, _: &AnyObject, _: &NSEvent, _: &NSView) {
            OPENED.fetch_add(1, Ordering::SeqCst);
        }
        OPENED.store(0, Ordering::SeqCst);
        // SAFETY: the stand-in has the method's signature.
        let original = unsafe {
            Self::method().set_implementation(std::mem::transmute::<PopUp, Imp>(counted))
        };
        Menus(original)
    }

    fn opened(&self) -> usize {
        OPENED.load(Ordering::SeqCst)
    }
}

impl Drop for Menus {
    fn drop(&mut self) {
        // SAFETY: the method's own implementation.
        unsafe { Self::method().set_implementation(self.0) };
    }
}

/// A key the person types, as AppKit hands it to their view: with the
/// modifiers of their own keyboard, none here.
fn person_types_x(view: &WKWebView) {
    let x = NSString::from_str("x");
    for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
        let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::ZERO,
            NSEventModifierFlags::empty(),
            0.0,
            view.window().map_or(0, |w| w.windowNumber()),
            None,
            &x,
            &x,
            false,
            7,
        )
        .unwrap();
        if kind == NSEventType::KeyDown {
            view.keyDown(&event);
        } else {
            view.keyUp(&event);
        }
    }
}

/// A right click of the person, as AppKit hands it to their view.
fn person_right_clicks(view: &WKWebView) {
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::RightMouseDown,
        NSPoint::new(200.0, 40.0),
        NSEventModifierFlags::empty(),
        0.0,
        view.window().map_or(0, |w| w.windowNumber()),
        None,
        1,
        1,
        1.0,
    )
    .unwrap();
    view.rightMouseDown(&event);
}

pub(super) fn exercise_held_keys(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let before = desktop(mtm);
    let engine = WebKitEngine::new(mtm);
    let (context, tab, other) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        context.park_for_input();
        let url = fixture_url("editing.html");
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let other = context.open_tab(Some(&url)).await.unwrap();
        (Arc::new(context), tab, other)
    });
    let view = context.view(mtm, &tab).unwrap();
    let away = context.view(mtm, &other).unwrap();
    let frame = NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 320.0));
    let window = test_window(mtm, frame);
    let parent = NSView::initWithFrame(NSView::alloc(mtm), frame);
    window.setContentView(Some(&parent));
    view.setFrame(frame);
    parent.addSubview(&view);
    window.center();
    window.orderFrontRegardless();
    wait_for_occlusion(run_loop, &window, false);
    eval(run_loop, &view, RECORD);
    eval(run_loop, &away, RECORD);
    eval(run_loop, &view, "who.form[1].value = ''; ''");

    // A held Shift reaches a later key, a click and the pointer.
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        let (agree, notes) = refs(&shared, &tab_id).await;
        shared.key_down(&tab_id, &held("Shift")).await.unwrap();
        shared
            .press(&tab_id, Some(&notes), &chord("a"))
            .await
            .unwrap();
        shared.key_down(&tab_id, &held("b")).await.unwrap();
        shared.key_up(&tab_id, &held("b")).await.unwrap();
        shared.click(&tab_id, &agree).await.unwrap();
        pointer_click(&shared, &tab_id, &agree).await;
    });
    // WebKit now and then loses a wheel turn, so turn until the page has one.
    let mut log = String::new();
    for _ in 0..3 {
        let (shared, tab_id) = (context.clone(), tab.clone());
        run_on_worker(runtime, run_loop, async move {
            let (agree, _) = refs(&shared, &tab_id).await;
            wheel(&shared, &tab_id, &agree).await;
        });
        log = eval_until(run_loop, &view, "log.join('; ')", |log| {
            log.contains("wheel")
        });
        if log.contains("wheel") {
            break;
        }
    }
    assert_eq!(
        log,
        "keydown Shift ShiftLeft shift; keydown A KeyA shift; keyup A KeyA shift; \
         keydown B KeyB shift; keyup B KeyB shift; click shift untrusted; \
         mousedown shift; mouseup shift; click shift; wheel shift"
    );
    logged(run_loop, &view);
    assert_eq!(eval(run_loop, &view, "who.form[1].value"), "AB");

    // Another tab never sees it, nor does a key the person types here.
    let (shared, tab_id) = (context.clone(), other.clone());
    run_on_worker(runtime, run_loop, async move {
        let (agree, notes) = refs(&shared, &tab_id).await;
        shared
            .press(&tab_id, Some(&notes), &chord("a"))
            .await
            .unwrap();
        shared.click(&tab_id, &agree).await.unwrap();
        pointer_click(&shared, &tab_id, &agree).await;
    });
    // Two clicks: the element's own, then the pointer's.
    let log = eval_until(run_loop, &away, "log.join('; ')", |log| {
        log.matches("click").count() == 2
    });
    assert_eq!(
        log,
        "keydown a KeyA; keyup a KeyA; click untrusted; mousedown; mouseup; click"
    );
    person_types_x(&view);
    let log = eval_until(run_loop, &view, "log.join('; ')", |log| {
        log.contains("keyup")
    });
    assert_eq!(log, "keydown x KeyX; keyup x KeyX");
    logged(run_loop, &view);

    // key_up ends it.
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.key_up(&tab_id, &held("Shift")).await.unwrap();
        shared.press(&tab_id, None, &chord("c")).await.unwrap();
    });
    assert_eq!(
        logged(run_loop, &view),
        "keyup Shift ShiftLeft; keydown c KeyC; keyup c KeyC"
    );

    // An unhandled ⌘A selects all with ⌘ held as it does pressed, and a
    // release takes every key up, the last pressed first.
    eval(
        run_loop,
        &view,
        "who.form[1].focus(); who.form[1].setSelectionRange(1, 1); ''",
    );
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.key_down(&tab_id, &held("Meta")).await.unwrap();
        shared.key_down(&tab_id, &held("a")).await.unwrap();
    });
    assert_eq!(
        eval(
            run_loop,
            &view,
            "String(who.form[1].selectionEnd - who.form[1].selectionStart \
             === who.form[1].value.length)"
        ),
        "true"
    );
    logged(run_loop, &view);
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.release_keys(&tab_id).await.unwrap();
        shared.press(&tab_id, None, &chord("End")).await.unwrap();
    });
    assert_eq!(
        logged(run_loop, &view),
        "keyup a KeyA meta; keyup Meta MetaLeft; keydown End End; keyup End End"
    );

    // Detaching the view releases them; key_up of a released key is done.
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.key_down(&tab_id, &held("Control")).await.unwrap();
    });
    logged(run_loop, &view);
    view.removeFromSuperview();
    let log = eval_until(run_loop, &view, "log.join('; ')", |log| {
        log.contains("keyup")
    });
    assert_eq!(log, "keyup Control ControlLeft");
    logged(run_loop, &view);
    parent.addSubview(&view);
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        shared.key_up(&tab_id, &held("Control")).await.unwrap();
        shared.press(&tab_id, None, &chord("d")).await.unwrap();
    });
    assert_eq!(logged(run_loop, &view), "keydown d KeyD; keyup d KeyD");

    // A Control-click reaches the page as one and opens no menu on screen.
    eval(
        run_loop,
        &view,
        "addEventListener('contextmenu', (e) => log.push(`contextmenu ${e.ctrlKey}`)); ''",
    );
    let menus = Menus::watch();
    let (shared, tab_id) = (context.clone(), tab.clone());
    run_on_worker(runtime, run_loop, async move {
        let (agree, _) = refs(&shared, &tab_id).await;
        shared.key_down(&tab_id, &held("Control")).await.unwrap();
        pointer_click(&shared, &tab_id, &agree).await;
        shared.release_keys(&tab_id).await.unwrap();
    });
    let log = eval_until(run_loop, &view, "log.join('; ')", |log| {
        log.contains("contextmenu")
    });
    assert!(log.contains("contextmenu true"), "{log}");
    // The menu is asked for after the page's event, which may still be due.
    for _ in 0..50 {
        super::pump(run_loop);
    }
    assert_eq!(menus.opened(), 0, "a context menu opened on the screen");

    person_right_clicks(&view);
    let deadline = Instant::now() + Duration::from_secs(5);
    while menus.opened() == 0 && Instant::now() < deadline {
        super::pump(run_loop);
    }
    assert_eq!(menus.opened(), 1, "the person's own context menu opens");

    let (shared, tabs) = (context.clone(), [tab, other]);
    run_on_worker(runtime, run_loop, async move {
        for tab in &tabs {
            shared.close_tab(tab).await.unwrap();
        }
    });
    window.close();
    let after = desktop(mtm);
    assert_eq!(
        (after.active, after.key_window),
        (before.active, before.key_window)
    );
}
