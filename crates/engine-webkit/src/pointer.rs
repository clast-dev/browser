//! Pointer input at points in an element's own frame (#817): place the
//! points with the shared geometry scripts, then send native mouse events
//! straight to the tab's view. Like keys, nothing goes through the window
//! server: the page sees trusted events, and the person's cursor, frontmost
//! app and key window stay as they are.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use clast_browser_engine::geometry::{Answer, Frame, GEOMETRY, answer_error, script};
use clast_browser_engine::{EngineError, Result, from_page_json};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, Imp, Sel};
use objc2::{ClassType as _, msg_send, sel};
use objc2::{Encoding, RefEncode};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
use objc2_foundation::{NSPoint, NSProcessInfo};
use objc2_web_kit::WKWebView;

use crate::drag;
use crate::page::{
    engine as page_error, evaluate_async_script, evaluate_script, ref_number, was_issued,
};

/// The input path every refusal names.
const INPUT: &str = "native";

/// Marks this module's mouse events. WebKit hands the press back when the
/// page starts a drag, which tells an agent's drag from a person's: the
/// window server counts its events up from 0.
const EVENT_NUMBER: isize = -4207;

/// One native mouse event, at a viewport point in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mouse {
    /// With `held`, the left button is down: a drag step.
    Move {
        at: [f64; 2],
        held: bool,
    },
    Down([f64; 2]),
    Up([f64; 2]),
    /// The point, then the wheel's `[x, y]` deltas in CSS pixels.
    Wheel([f64; 2], [f64; 2]),
}

/// Points placed in the viewport, with the element's frame they were
/// mapped with.
#[derive(Debug, Clone)]
pub struct Placement {
    pub points: Vec<[f64; 2]>,
    pub frame: Frame,
    /// The tab's document revision the points were placed in.
    pub revision: u64,
}

/// Run in the isolated world with the element and `(points, border, frac,
/// scroll)`: with `scroll`, checks the points, scrolls them into view (the
/// element, when there are none), then places them in the same run as
/// `GEOMETRY` does. `GEOMETRY;` is the shared geometry function.
const PLACE: &str = "async (el, points, border, frac, scroll) => {
    HELPERS;
    const geometry = GEOMETRY;
    if (!el?.isConnected) return JSON.stringify({ status: 'detached' });
    if (scroll) {
        const first = JSON.parse(geometry.call(el, points, border, frac, false));
        if (first.status !== 'ok') return JSON.stringify(first);
        if (!first.points.length) {
            el.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'instant' });
        } else {
            const xs = first.points.map(([x]) => x);
            const ys = first.points.map(([, y]) => y);
            const [left, right] = [Math.min(...xs), Math.max(...xs)];
            const [top, bottom] = [Math.min(...ys), Math.max(...ys)];
            const by = (lo, hi, size) => (lo < 0 ? lo : hi >= size ? Math.min(hi - size + 1, lo) : 0);
            const root = document.documentElement;
            // `hidden` still scrolls from script; only `clip` cannot.
            const scrollable = (overflow) => ['auto', 'scroll', 'hidden'].includes(overflow);
            const ports = [];
            for (let n = up(el); n; n = up(n)) {
                if (n === root || n === document.scrollingElement) continue;
                const { overflowX, overflowY } = getComputedStyle(n);
                const [sx, sy] = [scrollable(overflowX), scrollable(overflowY)];
                if (sx || sy) ports.push([n, sx, sy]);
            }
            // How far each scrollport, innermost first, then the page, must
            // move to show the points.
            const need = ([n, sx, sy]) => {
                const r = el.getBoundingClientRect();
                const port = n.getBoundingClientRect();
                const x = r.left - port.left - n.clientLeft;
                const y = r.top - port.top - n.clientTop;
                return [sx ? by(x + left, x + right, n.clientWidth) : 0,
                    sy ? by(y + top, y + bottom, n.clientHeight) : 0];
            };
            const page = () => {
                const r = el.getBoundingClientRect();
                return [by(r.left + left, r.left + right, root.clientWidth),
                    by(r.top + top, r.top + bottom, root.clientHeight)];
            };
            const at = () => { const r = el.getBoundingClientRect(); return [r.left, r.top].join(); };
            const start = at();
            // Native scrolling keeps scroll-padding and scroll-margin (a
            // fixed header). Nudge only the ports it leaves clipping a point.
            if ([...ports.map(need), page()].some(([dx, dy]) => dx || dy)) {
                el.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'instant' });
            }
            for (const port of ports) {
                const [dx, dy] = need(port);
                if (dx || dy) port[0].scrollBy({ left: dx, top: dy, behavior: 'instant' });
            }
            const [dx, dy] = page();
            if (dx || dy) scrollBy({ left: dx, top: dy, behavior: 'instant' });
            // The wheel uses WebKit's rendered hit regions. Let them update
            // after scrolling, with a timer for views that miss a frame.
            if (at() !== start) await new Promise((resolve) => {
                let frame = requestAnimationFrame(() => {
                    frame = requestAnimationFrame(() => { clearTimeout(timer); resolve(); });
                });
                const timer = setTimeout(() => { cancelAnimationFrame(frame); resolve(); }, 150);
            });
        }
    }
    return geometry.call(el, points, border, frac, true);
}";

/// Maps `points` in the element behind `reference` (offsets as `border`
/// and `frac` say) to viewport points from one reading, after scrolling
/// them into view with `scroll`. A point the pointer cannot reach is
/// refused.
pub(crate) fn place(
    view: &WKWebView,
    reference: String,
    points: Vec<[f64; 2]>,
    border: bool,
    frac: bool,
    scroll: bool,
    reply: impl FnOnce(Result<(Vec<[f64; 2]>, Frame)>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        reply(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let geometry = GEOMETRY.replace("HELPERS;", "");
    let function = script(&PLACE.replace("GEOMETRY;", &format!("({geometry});")));
    let args = serde_json::json!([points, border, frac, scroll]);
    let source = format!(
        "const [p, b, f, s] = {args}; \
         return await ({function})(globalThis.__clastPage?.nodes.get({number}), p, b, f, s);"
    );
    evaluate_async_script(view, &source, move |result| {
        let placed = result.and_then(|json| {
            let answer: Answer =
                from_page_json(&json).map_err(|e| page_error(format!("pointer check: {e}")))?;
            match answer_error(&reference, &answer, INPUT) {
                Some(EngineError::StaleRef(r)) if !previously_issued => {
                    Err(EngineError::UnknownRef(r))
                }
                Some(e) => Err(e),
                None => Ok((
                    answer.points,
                    answer
                        .frame
                        .ok_or_else(|| page_error("placement without a frame"))?,
                )),
            }
        });
        reply(placed);
    });
}

/// Keeps the latest trusted mouse events the document saw: several, since
/// the person's own mouse may be over the view too. Installed at document
/// start, its window capture listener runs before any of the page's, so a
/// page that stops the event cannot hide it.
const LISTEN: &str = "(() => { const s = (globalThis.__clastMouse ??= {}); \
    if (!s.listening) { s.listening = true; s.seq = 0; s.events = []; \
    s.doc = `${performance.timeOrigin}-${Math.random()}`; \
    for (const t of ['mousemove', 'mousedown', 'mouseup']) addEventListener(t, (e) => { \
    if (!e.isTrusted) return; \
    s.events.push([e.type, e.clientX, e.clientY, ++s.seq]); \
    if (s.events.length > 32) s.events.shift(); \
    if (t === 'mousedown') s.drag = null; }, true); \
    addEventListener('dragstart', (e) => { if (e.isTrusted) s.drag = e; }, true); \
    } return 'listening'; })()";
/// What [`LISTEN`] saw, as [`Seen`]'s JSON (`null` for nothing yet).
const SEEN: &str = "(() => { const s = globalThis.__clastMouse; \
    if (!s?.events?.length) return 'null'; \
    const dragging = !!s.drag && !s.drag.defaultPrevented; \
    return JSON.stringify({ doc: s.doc, dragging, events: s.events }); })()";

#[derive(serde::Deserialize)]
struct Seen {
    /// Tells a new document's count from the old one's; it needs no secure
    /// context, so plain-HTTP pages work.
    doc: String,
    /// The latest press became a drag the page let start.
    dragging: bool,
    /// Each event's type, point and count, oldest first.
    events: Vec<(String, f64, f64, u64)>,
}

thread_local! {
    /// Per view (its address), the document and count of the last event
    /// [`send`] acknowledged: only a later one acknowledges the next.
    static ACKED: std::cell::RefCell<std::collections::HashMap<usize, (String, u64)>> =
        std::cell::RefCell::default();
}
/// A round trip through the page's process, for an event the page may not
/// report (a wheel).
pub(crate) const SETTLE: &str = "'settled'";
/// How long [`send`] waits for the page to report the event. WebKit
/// coalesces mouse moves, so a script round trip can return before the
/// move is delivered. Past this, an event the page owed a report for fails,
/// and any other returns as after a round trip.
const DELIVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// Whether a frame is at the point, as `(x, y)`: the listener is in the main
/// frame's document only, so it misses what a frame takes.
const OVER_FRAME: &str = "((x, y) => { let root = document, el = null; \
    for (;;) { const at = root.elementFromPoint(x, y); if (!at || at === el) break; \
    el = at; if (!el.shadowRoot) break; root = el.shadowRoot; } \
    return String(/^(iframe|frame|object|embed)$/i.test(el?.localName ?? '')); })";

/// Adds the mouse listener to every main-frame document of views made
/// with `config`, in the native client's isolated world.
pub(crate) fn install(config: &objc2_web_kit::WKWebViewConfiguration) {
    use objc2::MainThreadOnly as _;
    use objc2_foundation::NSString;
    use objc2_web_kit::{WKContentWorld, WKUserScript, WKUserScriptInjectionTime};
    let mtm = config.mtm();
    // SAFETY: the configuration is being built on the AppKit thread.
    unsafe {
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(LISTEN),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
            &WKContentWorld::defaultClientWorld(mtm),
        );
        config.userContentController().addUserScript(&script);
    }
}

/// Sends `mouse` to the view, then answers once the page has it: the
/// document reports it as a trusted mouse event.
pub(crate) fn send(
    view: Retained<WKWebView>,
    mouse: Mouse,
    done: impl FnOnce(Result<()>) + 'static,
) {
    match (mouse, held_at(&view)) {
        (Mouse::Up(_), None) => return done(Ok(())),
        (Mouse::Move { held: true, .. }, None) => {
            return done(Err(EngineError::Interrupted(
                "the view released the pointer when it detached (input: native)".into(),
            )));
        }
        _ => {}
    }
    if drag::active(&view) {
        match mouse {
            Mouse::Move { at, .. } => {
                track(&view, at);
                return drag::step(&view, at, done);
            }
            Mouse::Up(at) => {
                clear_held(&view);
                return drag::release(view, at, done);
            }
            Mouse::Down(_) | Mouse::Wheel(..) => {}
        }
    }
    let owed = match mouse {
        Mouse::Move { held: true, .. } | Mouse::Up(_) => press_seen(&view),
        _ => false,
    };
    if let Err(e) = dispatch(&view, mouse) {
        if matches!(mouse, Mouse::Up(_)) {
            clear_held(&view);
        }
        done(Err(e));
        return;
    }
    let expected = match mouse {
        Mouse::Move { at, .. } => ("mousemove", at),
        Mouse::Down(at) => ("mousedown", at),
        Mouse::Up(at) => ("mouseup", at),
        Mouse::Wheel(..) => {
            evaluate_script(&view.clone(), SETTLE, move |r| done(r.map(drop)));
            return;
        }
    };
    let deadline = std::time::Instant::now() + DELIVERY;
    delivered(view, expected, owed, deadline, done);
}

/// Answers once the page reports `expected` (the event type and its point,
/// to a pixel) as an event newer than the last one acknowledged for the
/// view, or has turned the press into a drag and taken the move as its first
/// step. Past `deadline`, an event `owed` by the document that reported the
/// press was lost, and so was a drag that only the page knows of: an error.
fn delivered(
    view: Retained<WKWebView>,
    expected: (&'static str, [f64; 2]),
    owed: bool,
    deadline: std::time::Instant,
    done: impl FnOnce(Result<()>) + 'static,
) {
    let key = address(&view);
    let acked = ACKED.with(|a| a.borrow().get(&key).cloned());
    // Read before the round trip: a page busy past the deadline gets one
    // more look once it answers.
    let late = std::time::Instant::now() >= deadline;
    evaluate_script(&view.clone(), SEEN, move |seen| {
        let seen = match seen {
            Ok(json) => json,
            Err(e) => return done(Err(e)),
        };
        let (want, at) = expected;
        if want == "mousemove" && drag::active(&view) {
            return drag::step(&view, at, done);
        }
        let seen = from_page_json::<Option<Seen>>(&seen).ok().flatten();
        // The count of the last event acknowledged in this document.
        let last = match (&seen, &acked) {
            (Some(seen), Some((doc, seq))) if *doc == seen.doc => Some(*seq),
            _ => None,
        };
        let lost_drag = owed && seen.as_ref().is_some_and(|s| s.dragging);
        let newer: Vec<_> = seen
            .iter()
            .flat_map(|s| &s.events)
            .filter(|(kind, .., seq)| kind == want && last.is_none_or(|l| *seq > l))
            .collect();
        let ours = newer
            .iter()
            .find(|(_, x, y, _)| (x - at[0]).abs() <= 1.0 && (y - at[1]).abs() <= 1.0)
            .map(|(.., seq)| *seq);
        // WebKit folds a queued move into the next one, which may be the
        // person's: then only that one arrives.
        let lost = owed && last.is_some() && newer.is_empty();
        if let (Some(seq), Some(seen), false) = (ours, &seen, lost_drag) {
            ACKED.with(|a| a.borrow_mut().insert(key, (seen.doc.clone(), seq)));
            if want == "mousedown" {
                mark_press_seen(&view);
            }
            done(Ok(()));
        } else if !late {
            delivered(view, expected, owed, deadline, done);
        } else if lost_drag {
            done(Err(EngineError::Interrupted(format!(
                "the page started an HTML drag that WebKit did not hand over, so nothing was \
                 dropped (input: {INPUT})"
            ))));
        } else if lost {
            let [x, y] = at;
            evaluate_script(&view, &format!("{OVER_FRAME}({x}, {y})"), move |framed| {
                done(match framed.as_deref() {
                    Ok("false") => Err(EngineError::Interrupted(format!(
                        "the page did not get the {want} at {x}, {y}, so the gesture did not \
                         finish. Take a new snapshot before retrying (input: {INPUT})"
                    ))),
                    Ok(_) => Ok(()),
                    Err(_) => framed.map(drop),
                });
            });
        } else {
            done(Ok(()));
        }
    });
}

/// The view's point for viewport point `[x, y]`, in its window's
/// coordinates. CSS pixels are view points at unit page zoom.
pub(crate) fn in_window(view: &WKWebView, [x, y]: [f64; 2]) -> Result<NSPoint> {
    // SAFETY: on the AppKit main thread, which owns the view.
    if unsafe { view.pageZoom() } != 1.0 {
        return Err(page_error("pointer input needs unit page zoom"));
    }
    let local_y = if view.isFlipped() {
        y
    } else {
        view.bounds().size.height - y
    };
    Ok(view.convertPoint_toView(NSPoint::new(x, local_y), None))
}

/// A left button this module holds down.
struct Hold {
    /// The view's address.
    view: usize,
    at: [f64; 2],
    /// The main frame's document reported the press.
    seen: bool,
}

/// One per view: a press adds its view, a release or the view going removes
/// it.
static HELD: Mutex<Vec<Hold>> = Mutex::new(Vec::new());
/// The view an event is being dispatched to (its address), 0 between
/// events: WebKit reads the buttons while it takes the event, so an event
/// to one tab never shows another tab's hold.
static RECEIVING: AtomicUsize = AtomicUsize::new(0);

fn held() -> std::sync::MutexGuard<'static, Vec<Hold>> {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether this module holds the button in any view.
pub(crate) fn any_held() -> bool {
    !held().is_empty()
}

fn held_at(view: &WKWebView) -> Option<[f64; 2]> {
    held()
        .iter()
        .find(|h| h.view == address(view))
        .map(|h| h.at)
}

fn press_seen(view: &WKWebView) -> bool {
    held().iter().any(|h| h.view == address(view) && h.seen)
}

fn mark_press_seen(view: &WKWebView) {
    if let Some(hold) = held().iter_mut().find(|h| h.view == address(view)) {
        hold.seen = true;
    }
}

fn clear_held(view: &WKWebView) {
    held().retain(|h| h.view != address(view));
}

/// Lets go of a button held in `view` at the last point sent to it, for a
/// gesture that stopped: a drag in progress ends without a drop.
pub(crate) fn release(view: Retained<WKWebView>, done: impl FnOnce(Result<()>) + 'static) {
    if drag::cancel(&view) {
        clear_held(&view);
        evaluate_script(&view, SETTLE, move |r| done(r.map(drop)));
    } else if let Some(at) = held_at(&view) {
        send(view, Mouse::Up(at), done);
    } else {
        done(Ok(()));
    }
}

/// AppKit is about to detach the view. Send the release while its old
/// window still supplies the coordinate transform.
pub(crate) fn release_now(view: &WKWebView) {
    if !drag::cancel(view)
        && let Some(at) = held_at(view)
    {
        let _ = dispatch(view, Mouse::Up(at));
    }
    clear_held(view);
}

/// Takes the drag WebKit starts in `view` from a press this module sent as
/// `event`; `false` for a person's press, whose drag is AppKit's.
pub(crate) fn begin_drag(view: &WKWebView, event: &NSEvent) -> bool {
    let ours = event.eventNumber() == EVENT_NUMBER;
    if ours {
        drag::begin(view, held_at(view));
    }
    ours
}

/// `+[NSEvent pressedMouseButtons]` before [`report_held`] replaced it.
static PRESSED: OnceLock<Imp> = OnceLock::new();

/// The buttons the hardware reports pressed, without this module's.
fn hardware_buttons(class: &AnyClass, sel: Sel) -> usize {
    let original = PRESSED.get().expect("installed before use");
    // SAFETY: the method's own implementation, called with its own signature.
    unsafe {
        let original: unsafe extern "C-unwind" fn(&AnyClass, Sel) -> usize =
            std::mem::transmute(*original);
        original(class, sel)
    }
}

/// Whether the person holds the left button down.
pub(crate) fn person_presses() -> bool {
    hardware_buttons(NSEvent::class(), sel!(pressedMouseButtons)) & 1 != 0
}

/// WebKit reads the `buttons` of every mouse event from
/// `+[NSEvent pressedMouseButtons]`, the hardware's state, so a synthesized
/// press would look unpressed to the page. From the first event on, that
/// method answers for this module's events with the button it holds, as
/// WebKit's own test harness does. A button the person holds meanwhile is
/// not the agent's: with it, the page would get no `pointerup`.
fn report_held() {
    unsafe extern "C-unwind" fn pressed(class: &AnyClass, sel: Sel) -> usize {
        match RECEIVING.load(Ordering::SeqCst) {
            0 => hardware_buttons(class, sel),
            receiving => usize::from(held().iter().any(|h| h.view == receiving)),
        }
    }
    PRESSED.get_or_init(|| {
        let method = NSEvent::class()
            .class_method(sel!(pressedMouseButtons))
            .expect("NSEvent has pressedMouseButtons");
        // SAFETY: the replacement has the method's signature and returns
        // what it did, except while this module sends an event.
        unsafe {
            let replacement: unsafe extern "C-unwind" fn(&AnyClass, Sel) -> usize = pressed;
            method.set_implementation(std::mem::transmute::<
                unsafe extern "C-unwind" fn(&AnyClass, Sel) -> usize,
                Imp,
            >(replacement))
        }
    });
}

pub(crate) fn address(view: &WKWebView) -> usize {
    std::ptr::from_ref(view).addr()
}

/// Forgets a button held down in `view`, which is going away or cannot take
/// its release: no other view's page may see it pressed.
pub(crate) fn forget(view: &WKWebView) {
    drag::cancel(view);
    clear_held(view);
    let view = address(view);
    // A view going away takes its acknowledged events with it; a later
    // view at the same address starts fresh.
    let _ = ACKED.try_with(|a| a.borrow_mut().remove(&view));
}

fn dispatch(view: &WKWebView, mouse: Mouse) -> Result<()> {
    report_held();
    drag::keep_pasteboard();
    struct Receiving;
    impl Drop for Receiving {
        fn drop(&mut self) {
            RECEIVING.store(0, Ordering::SeqCst);
        }
    }
    RECEIVING.store(address(view), Ordering::SeqCst);
    let _receiving = Receiving;
    let (kind, at) = match mouse {
        // WebKit passes a buttonless move in a page whose window is not key
        // only to its scrollbars, so a hover goes as a left-button move
        // while no button is reported held: the page sees `buttons` 0.
        // After an HTML drag, WebKit takes a left-button move for more of it
        // until the next press: it drops the move or selects text with it.
        Mouse::Move { at, held: false } if drag::unpressed_since(view) => {
            (NSEventType::RightMouseDragged, at)
        }
        Mouse::Move { at, .. } => (NSEventType::LeftMouseDragged, at),
        Mouse::Down(at) => (NSEventType::LeftMouseDown, at),
        Mouse::Up(at) => (NSEventType::LeftMouseUp, at),
        Mouse::Wheel(at, delta) => {
            wheel(view, at, delta)?;
            track(view, at);
            return Ok(());
        }
    };
    let point = in_window(view, at)?;
    let window = view.window().map_or(0, |w| w.windowNumber());
    let hover = matches!(mouse, Mouse::Move { held: false, .. });
    let pressure = if kind == NSEventType::LeftMouseUp || hover {
        0.0
    } else {
        1.0
    };
    let click_count = isize::from(!hover);
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        point,
        NSEventModifierFlags::empty(),
        NSProcessInfo::processInfo().systemUptime(),
        window,
        None,
        EVENT_NUMBER,
        click_count,
        pressure,
    )
    .ok_or_else(|| page_error("AppKit made no mouse event"))?;
    // A press is down in its own event; a release is up in its own.
    match kind {
        NSEventType::LeftMouseDown => {
            drag::pressed(view);
            clear_held(view);
            held().push(Hold {
                view: address(view),
                at,
                seen: false,
            });
        }
        NSEventType::LeftMouseUp => clear_held(view),
        _ => track(view, at),
    }
    match kind {
        NSEventType::LeftMouseDown => view.mouseDown(&event),
        NSEventType::LeftMouseUp => view.mouseUp(&event),
        NSEventType::RightMouseDragged => view.rightMouseDragged(&event),
        _ => view.mouseDragged(&event),
    }
    Ok(())
}

fn track(view: &WKWebView, at: [f64; 2]) {
    if let Some(hold) = held().iter_mut().find(|h| h.view == address(view)) {
        hold.at = at;
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

/// A rectangle as `origin` and `size` (`x` the width, `y` the height).
#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGPoint,
}

/// An opaque Core Graphics event.
#[repr(C)]
struct CGEvent {
    _private: [u8; 0],
}

// SAFETY: `CGEventRef`, as AppKit declares `eventWithCGEvent:`.
unsafe impl RefEncode for CGEvent {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CGEvent", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateScrollWheelEvent2(
        source: *const c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> *mut CGEvent;
    fn CGEventSetLocation(event: *mut CGEvent, location: CGPoint);
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const CGEvent);
}

/// A wheel turn, made as a Core Graphics event and handed to the view as an
/// `NSEvent`; it is never posted. AppKit has no constructor for one.
fn wheel(view: &WKWebView, at: [f64; 2], [dx, dy]: [f64; 2]) -> Result<()> {
    let point = in_window(view, at)?;
    // A wheel turned down (positive DOM `deltaY`) is a negative Core
    // Graphics delta.
    let (x, y) = (-dx.round() as i32, -dy.round() as i32);
    let event = wheel_event(point, x, y)?;
    view.scrollWheel(&event);
    Ok(())
}

fn wheel_event(point: NSPoint, x: i32, y: i32) -> Result<Retained<NSEvent>> {
    const PIXEL: u32 = 0;
    // SAFETY: a pure query of the display configuration.
    let height = unsafe { CGDisplayBounds(CGMainDisplayID()).size.y };
    // SAFETY: a null source is allowed; the event is released below.
    let event = unsafe { CGEventCreateScrollWheelEvent2(std::ptr::null(), PIXEL, 2, y, x, 0) };
    if event.is_null() {
        return Err(page_error("Core Graphics made no wheel event"));
    }
    // SAFETY: `event` is a live CGEvent; NSEvent retains what it wraps.
    let ns: Option<Retained<NSEvent>> = unsafe {
        // An event made this way has no window, so AppKit reads its
        // location as the point in a window: put the view's window point
        // there. Core Graphics counts from the top of the main display,
        // AppKit from its bottom.
        CGEventSetLocation(
            event,
            CGPoint {
                x: point.x,
                y: height - point.y,
            },
        );
        let ns: *mut NSEvent = msg_send![NSEvent::class(), eventWithCGEvent: event];
        let ns = Retained::retain(ns);
        CFRelease(event);
        ns
    };
    ns.ok_or_else(|| page_error("AppKit made no wheel event"))
}
