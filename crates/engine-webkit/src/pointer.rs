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

use crate::page::{
    engine as page_error, evaluate_async_script, evaluate_script, ref_number, was_issued,
};

/// The input path every refusal names.
const INPUT: &str = "native";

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

/// Keeps the latest trusted mouse event the document saw. Installed at
/// document start, its window capture listener runs before any of the
/// page's, so a page that stops the event cannot hide it.
const LISTEN: &str = "(() => { const s = (globalThis.__clastMouse ??= {}); \
    if (!s.listening) { s.listening = true; \
    s.doc = `${performance.timeOrigin}-${Math.random()}`; \
    for (const t of ['mousemove', 'mousedown', 'mouseup']) addEventListener(t, (e) => { \
    if (e.isTrusted) { s.seq = (s.seq ?? 0) + 1; s.last = [e.type, e.clientX, e.clientY]; } \
    }, true); } return 'listening'; })()";
/// The latest event [`LISTEN`] saw, as JSON `[type, x, y, seq, document]`
/// (`null` for none). The document id tells a new document's count from
/// the old one's; it needs no secure context, so plain-HTTP pages work.
const SEEN: &str = "(() => { const s = globalThis.__clastMouse; if (!s?.last) return 'null'; \
    return JSON.stringify([...s.last, s.seq, s.doc]); })()";

thread_local! {
    /// Per view (its address), the document and count of the last event
    /// [`send`] acknowledged: only a later one acknowledges the next.
    static ACKED: std::cell::RefCell<std::collections::HashMap<usize, (String, u64)>> =
        std::cell::RefCell::default();
}
/// A round trip through the page's process, for an event the page may not
/// report (a wheel).
const SETTLE: &str = "'settled'";
/// How long [`send`] waits for the page to report the event. WebKit
/// coalesces mouse moves, so a script round trip can return before the
/// move is delivered; past this, the call returns as after a round trip.
const DELIVERY: std::time::Duration = std::time::Duration::from_secs(1);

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
/// document reports it as its latest trusted mouse event.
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
    delivered(view, expected, std::time::Instant::now() + DELIVERY, done);
}

/// Answers once the page reports `expected` (the event type and its point,
/// to a pixel) as an event newer than the last one acknowledged for the
/// view, or at `deadline`.
fn delivered(
    view: Retained<WKWebView>,
    expected: (&'static str, [f64; 2]),
    deadline: std::time::Instant,
    done: impl FnOnce(Result<()>) + 'static,
) {
    let key = address(&view);
    let acked = ACKED.with(|a| a.borrow().get(&key).cloned());
    evaluate_script(&view.clone(), SEEN, move |seen| {
        let seen = match seen {
            Ok(json) => json,
            Err(e) => return done(Err(e)),
        };
        let fresh = from_page_json::<Option<(String, f64, f64, u64, String)>>(&seen)
            .ok()
            .flatten()
            .filter(|(kind, x, y, seq, doc)| {
                let (want, [wx, wy]) = expected;
                let newer = acked.as_ref().is_none_or(|(d, s)| d != doc || seq > s);
                newer && kind == want && (x - wx).abs() <= 1.0 && (y - wy).abs() <= 1.0
            });
        if let Some((.., seq, doc)) = fresh {
            ACKED.with(|a| a.borrow_mut().insert(key, (doc, seq)));
            done(Ok(()));
        } else if std::time::Instant::now() >= deadline {
            done(Ok(()));
        } else {
            delivered(view, expected, deadline, done);
        }
    });
}

/// The view's point for viewport point `[x, y]`, in its window's
/// coordinates. CSS pixels are view points at unit page zoom.
fn in_window(view: &WKWebView, [x, y]: [f64; 2]) -> Result<NSPoint> {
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

/// The views this module holds the left button down in (their addresses):
/// a press adds its view, a release or the view going removes it.
static HELD: Mutex<Vec<(usize, [f64; 2])>> = Mutex::new(Vec::new());
/// The view an event is being dispatched to (its address), 0 between
/// events: WebKit reads the buttons while it takes the event, so an event
/// to one tab never shows another tab's hold.
static RECEIVING: AtomicUsize = AtomicUsize::new(0);

fn held() -> std::sync::MutexGuard<'static, Vec<(usize, [f64; 2])>> {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn held_at(view: &WKWebView) -> Option<[f64; 2]> {
    held()
        .iter()
        .find(|(id, _)| *id == address(view))
        .map(|(_, at)| *at)
}

fn clear_held(view: &WKWebView) {
    held().retain(|(id, _)| *id != address(view));
}

/// AppKit is about to detach the view. Send the release while its old
/// window still supplies the coordinate transform.
pub(crate) fn release_now(view: &WKWebView) {
    if let Some(at) = held_at(view) {
        let _ = dispatch(view, Mouse::Up(at));
        clear_held(view);
    }
}
/// `+[NSEvent pressedMouseButtons]` before [`report_held`] replaced it.
static PRESSED: OnceLock<Imp> = OnceLock::new();

/// WebKit reads the `buttons` of every mouse event from
/// `+[NSEvent pressedMouseButtons]`, the hardware's state, so a synthesized
/// press would look unpressed to the page. From the first event on, that
/// method also reports the left button while this module holds it, as
/// WebKit's own test harness does.
fn report_held() {
    unsafe extern "C-unwind" fn pressed(class: &AnyClass, sel: Sel) -> usize {
        let original = PRESSED.get().expect("installed before use");
        // SAFETY: the method's own implementation, with its own signature.
        let original: unsafe extern "C-unwind" fn(&AnyClass, Sel) -> usize =
            unsafe { std::mem::transmute(*original) };
        // Only native events sent by this engine get the synthetic button.
        let receiving = RECEIVING.load(Ordering::SeqCst);
        let held = usize::from(held().iter().any(|(id, _)| *id == receiving));
        // SAFETY: called as the method it replaced.
        unsafe { original(class, sel) | held }
    }
    PRESSED.get_or_init(|| {
        let method = NSEvent::class()
            .class_method(sel!(pressedMouseButtons))
            .expect("NSEvent has pressedMouseButtons");
        // SAFETY: the replacement has the method's signature and returns
        // what it did, with one more bit only while this module holds the
        // button.
        unsafe {
            let replacement: unsafe extern "C-unwind" fn(&AnyClass, Sel) -> usize = pressed;
            method.set_implementation(std::mem::transmute::<
                unsafe extern "C-unwind" fn(&AnyClass, Sel) -> usize,
                Imp,
            >(replacement))
        }
    });
}

fn address(view: &WKWebView) -> usize {
    std::ptr::from_ref(view).addr()
}

/// Forgets a button held down in `view`, which is going away or cannot take
/// its release: no other view's page may see it pressed.
pub(crate) fn forget(view: &WKWebView) {
    clear_held(view);
    let view = address(view);
    // A view going away takes its acknowledged events with it; a later
    // view at the same address starts fresh.
    let _ = ACKED.try_with(|a| a.borrow_mut().remove(&view));
}

fn dispatch(view: &WKWebView, mouse: Mouse) -> Result<()> {
    report_held();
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
        0,
        click_count,
        pressure,
    )
    .ok_or_else(|| page_error("AppKit made no mouse event"))?;
    // A press is down in its own event; a release is up in its own.
    match kind {
        NSEventType::LeftMouseDown => {
            clear_held(view);
            held().push((address(view), at));
        }
        NSEventType::LeftMouseUp => clear_held(view),
        _ => track(view, at),
    }
    match kind {
        NSEventType::LeftMouseDown => view.mouseDown(&event),
        NSEventType::LeftMouseUp => view.mouseUp(&event),
        _ => view.mouseDragged(&event),
    }
    Ok(())
}

fn track(view: &WKWebView, at: [f64; 2]) {
    if let Some((_, last)) = held().iter_mut().find(|(id, _)| *id == address(view)) {
        *last = at;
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
