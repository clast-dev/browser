//! Pointer input at points in an element's own frame (#817): place the
//! points with the shared geometry scripts, then send native mouse events
//! straight to the tab's view. Like keys, nothing goes through the window
//! server: the page sees trusted events, and the person's cursor, frontmost
//! app and key window stay as they are.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

use crate::navigation::with_picker;
use crate::page::{
    engine as page_error, evaluate_async_script, evaluate_script, ref_number, was_issued,
};
use crate::{drag, keys};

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
            // WebKit takes a wheel by the last frame it has. Before the frame
            // with this scroll, the wheel is lost: it goes by what was under
            // the point, or the scroll undoes it. A page under load can wait
            // long for a frame; a hidden one gets none.
            if (at() !== start) await new Promise((resolve) => {
                let frame = requestAnimationFrame(() => {
                    frame = requestAnimationFrame(() => { clearTimeout(timer); resolve(); });
                });
                const timer = setTimeout(() => { cancelAnimationFrame(frame); resolve(); },
                    document.hidden ? 150 : 1000);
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

/// Keeps the latest trusted mouse event the document saw, and the drag its
/// latest press became. Installed at document start, its window capture
/// listener runs before any of the page's, so a page that stops the event
/// cannot hide it.
const LISTEN: &str = "(() => { const s = (globalThis.__clastMouse ??= {}); \
    if (!s.listening) { s.listening = true; \
    s.doc = `${performance.timeOrigin}-${Math.random()}`; \
    const on = (t, f) => addEventListener(t, (e) => { if (e.isTrusted) f(e); }, true); \
    for (const t of ['mousemove', 'mousedown', 'mouseup']) on(t, (e) => { \
    s.seq = (s.seq ?? 0) + 1; s.last = [e.type, e.clientX, e.clientY]; }); \
    on('dragstart', (e) => { s.drag = e; }); \
    for (const t of ['mousedown', 'dragend']) on(t, () => { s.drag = null; }); \
    } return 'listening'; })()";
/// The latest event [`LISTEN`] saw, as JSON `[type, x, y, seq, document,
/// dragging]` (`null` for none). The document id tells a new document's
/// count from the old one's; it needs no secure context, so plain-HTTP pages
/// work. `dragging`: the page let a drag start, and it has not ended.
const SEEN: &str = "(() => { const s = globalThis.__clastMouse; if (!s?.last) return 'null'; \
    const dragging = !!s.drag && !s.drag.defaultPrevented; \
    return JSON.stringify([...s.last, s.seq, s.doc, dragging]); })()";

thread_local! {
    /// Per view (its address), the document and count of the last event
    /// [`send`] acknowledged: only a later one acknowledges the next.
    static ACKED: std::cell::RefCell<std::collections::HashMap<usize, (String, u64)>> =
        std::cell::RefCell::default();
    /// The views (their addresses) whose last press was a Control-press of
    /// this module: a context menu they ask for next is the agent's.
    static CONTROL_PRESSED: std::cell::RefCell<std::collections::HashSet<usize>> =
        std::cell::RefCell::default();
}

/// A press arrived in `view`; the person's takes the next context menu back.
pub(crate) fn note_press(view: &WKWebView, event: &NSEvent) {
    let person = event.eventNumber() != EVENT_NUMBER;
    if person {
        CONTROL_PRESSED.with_borrow_mut(|c| c.remove(&address(view)));
    }
    crate::navigation::note_use(view, person);
}

/// Whether a person's press goes to the pick that runs in `view` and not to
/// the page. A press of this module is an agent's, which waits for the page to
/// report it.
pub(crate) fn picks(view: &WKWebView, event: &NSEvent) -> bool {
    let (button, again) = (event.buttonNumber(), event.clickCount() > 1);
    event.eventNumber() != EVENT_NUMBER
        && with_picker(view, |picker| picker.takes_press(button, again)) == Some(true)
}

/// Whether the button that moves went down for a pick.
pub(crate) fn drags_pick(view: &WKWebView, event: &NSEvent) -> bool {
    let button = event.buttonNumber();
    event.eventNumber() != EVENT_NUMBER
        && with_picker(view, |picker| picker.has_press(button)) == Some(true)
}

/// Whether a person's release ends a press that [`picks`] took. The left
/// button's picks what is under it, without Control, which makes it a right
/// click.
pub(crate) fn releases_pick(view: &WKWebView, event: &NSEvent) -> bool {
    if event.eventNumber() == EVENT_NUMBER {
        return false;
    }
    let modifiers = event.modifierFlags();
    let picks = event.r#type() == NSEventType::LeftMouseUp
        && !modifiers.contains(NSEventModifierFlags::Control);
    let taken = with_picker(view, |picker| {
        let Some(pick) = picker.takes_release(event.buttonNumber()) else {
            return false;
        };
        if picks && let (Some(id), Some(at)) = (pick, page_point(view, event)) {
            picker.pick(
                view,
                id,
                at,
                modifiers.contains(NSEventModifierFlags::Shift),
            );
        }
        true
    });
    taken == Some(true)
}

/// Where in the viewport `event` is, in CSS pixels.
fn page_point(view: &WKWebView, event: &NSEvent) -> Option<[f64; 2]> {
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let size = view.bounds().size;
    let y = if view.isFlipped() {
        at.y
    } else {
        size.height - at.y
    };
    // SAFETY: on the AppKit main thread, which owns the view.
    let zoom = unsafe { view.pageZoom() };
    let inside = (0.0..size.width).contains(&at.x) && (0.0..size.height).contains(&y);
    inside.then(|| [at.x / zoom, y / zoom])
}

/// Whether the context menu `view` is about to open came from the agent.
pub(crate) fn asks_for_menu(view: &WKWebView) -> bool {
    CONTROL_PRESSED.with_borrow(|c| c.contains(&address(view)))
}
/// A round trip through the page's process, for an event the page may not
/// report (a wheel).
pub(crate) const SETTLE: &str = "'settled'";
/// How long [`send`] waits for the page to report the event. WebKit
/// coalesces mouse moves, so a script round trip can return before the
/// move is delivered. Past this, the call returns as after a round trip:
/// the document never reports what a frame or a scrollbar takes.
const DELIVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a held move waits for the person's button ([`after_person`]). A
/// takeover waits for the move.
const PERSON: std::time::Duration = std::time::Duration::from_secs(3);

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
    let held_move = matches!(mouse, Mouse::Move { held: true, .. });
    if (held_move || matches!(mouse, Mouse::Up(_))) && held_at(&view).is_none() {
        let stopped = held().iter().any(|h| h.view == address(&view));
        clear_held(&view);
        // A release with nothing held has nothing to do, unless the drag it
        // was to drop is gone.
        return done(if held_move || stopped {
            Err(let_go())
        } else {
            Ok(())
        });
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
    if held_move && person_presses() {
        let deadline = std::time::Instant::now() + PERSON;
        return after_person(view, mouse, deadline, done);
    }
    let press_seen = press_seen(&view);
    // The page may start a drag with a held move.
    let starting = held_move.then(drag::Starting::new);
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
    delivered(view, expected, held_move, press_seen, deadline, move |r| {
        drop(starting);
        done(r);
    });
}

/// Sends the held move `mouse` once the person let go of the button they
/// hold in a page: both could start a drag, and there is one drag
/// pasteboard, which is theirs. Past `deadline` the gesture stops.
fn after_person(
    view: Retained<WKWebView>,
    mouse: Mouse,
    deadline: std::time::Instant,
    done: impl FnOnce(Result<()>) + 'static,
) {
    const PAUSE: &str = "return await new Promise((r) => setTimeout(() => r('waited'), 20));";
    if !person_presses() {
        return send(view, mouse, done);
    }
    if std::time::Instant::now() >= deadline {
        release_now(&view);
        return done(Err(EngineError::Interrupted(format!(
            "the person kept the mouse button down in a page; the agent's was released \
             (input: {INPUT})"
        ))));
    }
    evaluate_async_script(&view.clone(), PAUSE, move |waited| match waited {
        Ok(_) => after_person(view, mouse, deadline, done),
        Err(e) => done(Err(e)),
    });
}

fn let_go() -> EngineError {
    EngineError::Interrupted(format!(
        "the view released the pointer when it detached or its drag ended (input: {INPUT})"
    ))
}

/// Answers once the page reports `expected` (the event type and its point,
/// to a pixel) as an event newer than the last one acknowledged for the
/// view, or at `deadline`. A `held` move may instead become the first step
/// of the drag it started. After a `press_seen` by the document, a drag only
/// the page knows of is lost: the button goes up, and the call fails.
fn delivered(
    view: Retained<WKWebView>,
    expected: (&'static str, [f64; 2]),
    held: bool,
    press_seen: bool,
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
        let (want, at) = expected;
        if held && drag::active(&view) {
            return drag::step(&view, at, done);
        }
        if held && held_at(&view).is_none() {
            clear_held(&view);
            return done(Err(let_go()));
        }
        let last = from_page_json::<Option<(String, f64, f64, u64, String, bool)>>(&seen)
            .ok()
            .flatten();
        let lost_drag = press_seen && last.as_ref().is_some_and(|(.., dragging)| *dragging);
        let fresh = last.filter(|(kind, x, y, seq, doc, _)| {
            let newer = acked.as_ref().is_none_or(|(d, s)| d != doc || seq > s);
            let here = (x - at[0]).abs() <= 1.0 && (y - at[1]).abs() <= 1.0;
            newer && kind == want && here && !lost_drag
        });
        if let Some((.., seq, doc, _)) = fresh {
            ACKED.with(|a| a.borrow_mut().insert(key, (doc, seq)));
            if want == "mousedown" {
                mark_press_seen(&view);
            }
            done(Ok(()));
        } else if std::time::Instant::now() < deadline {
            delivered(view, expected, held, press_seen, deadline, done);
        } else if lost_drag {
            release_now(&view);
            done(Err(EngineError::Interrupted(format!(
                "the page started an HTML drag that WebKit did not hand over; nothing was \
                 dropped and the button was released (input: {INPUT})"
            ))));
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
    /// The button is up: its drag ended without the caller, whose next held
    /// move or release must fail.
    stopped: bool,
    /// A dialog refused the release: it goes once the dialog is answered.
    blocked: bool,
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

fn held_at(view: &WKWebView) -> Option<[f64; 2]> {
    held()
        .iter()
        .find(|h| h.view == address(view) && !h.stopped)
        .map(|h| h.at)
}

/// The drag held in `view` ended without the caller.
fn stop_held(view: &WKWebView) {
    if let Some(hold) = held().iter_mut().find(|h| h.view == address(view)) {
        hold.stopped = true;
    }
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
        clear_held(&view);
        done(Ok(()));
    }
}

/// AppKit is about to detach the view. Send the release while its old
/// window still supplies the coordinate transform.
pub(crate) fn release_now(view: &WKWebView) {
    if drag::cancel(view) {
        stop_held(view);
    } else if let Some(at) = held_at(view) {
        let _ = dispatch(view, Mouse::Up(at));
        clear_held(view);
    }
}

/// The view's document is gone, and a drag that began in it with it, as
/// does a release a dialog blocked.
pub(crate) fn document_gone(view: &WKWebView) {
    if drag::cancel(view) {
        stop_held(view);
    }
    if held().iter().any(|h| h.view == address(view) && h.blocked) {
        clear_held(view);
    }
}

/// A dialog refused the release of the button held in `view`: keep the hold
/// for [`release_blocked`], which runs once a dialog is answered.
pub(crate) fn block_release(view: &WKWebView) {
    if let Some(hold) = held().iter_mut().find(|h| h.view == address(view)) {
        hold.blocked = true;
    }
}

/// Sends the release a dialog blocked, if one is waiting.
pub(crate) fn release_blocked(view: Retained<WKWebView>) {
    let waiting = held()
        .iter_mut()
        .find(|h| h.view == address(&view) && h.blocked)
        .map(|h| h.blocked = false)
        .is_some();
    if !waiting {
        return;
    }
    let gone = view.clone();
    release(view, move |r| {
        // Not delivered: the button must not stay down.
        if r.is_err() {
            forget(&gone);
        }
    });
}

/// The person pressed the left button in a page and has not released it.
static PERSON_PRESSED: AtomicBool = AtomicBool::new(false);

/// A page's view got the press (`down`) or release `event`, from this module
/// or the person.
pub(crate) fn note_button(event: &NSEvent, down: bool) {
    if event.eventNumber() != EVENT_NUMBER {
        PERSON_PRESSED.store(down, Ordering::SeqCst);
    }
}

pub(crate) fn person_released() {
    PERSON_PRESSED.store(false, Ordering::SeqCst);
}

/// Whether the person holds the left button they pressed in a page. The
/// hardware has the last word: a view that goes away gets no release.
pub(crate) fn person_presses() -> bool {
    report_held();
    if hardware_buttons(NSEvent::class(), sel!(pressedMouseButtons)) & 1 == 0 {
        person_released();
    }
    PERSON_PRESSED.load(Ordering::SeqCst)
}

/// Takes the drag WebKit starts in `view` from a press this module sent as
/// `event`; `false` for a person's press, whose drag is AppKit's. WebKit
/// forgets the press on its release, so a drag that comes later has none.
pub(crate) fn begin_drag(view: &WKWebView, event: Option<&NSEvent>) -> bool {
    let ours = event.is_none_or(|e| e.eventNumber() == EVENT_NUMBER);
    if ours && !drag::begin(view, held_at(view)) {
        stop_held(view);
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
            receiving => usize::from(held().iter().any(|h| h.view == receiving && !h.stopped)),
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
    let _ = CONTROL_PRESSED.try_with(|c| c.borrow_mut().remove(&view));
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
    let flags = keys::held_flags(view);
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        point,
        flags,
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
            // A Control-press asks the page's context menu to open.
            CONTROL_PRESSED.with_borrow_mut(|c| {
                if flags.contains(NSEventModifierFlags::Control) {
                    c.insert(address(view));
                } else {
                    c.remove(&address(view));
                }
            });
            clear_held(view);
            held().push(Hold {
                view: address(view),
                at,
                seen: false,
                stopped: false,
                blocked: false,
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
    fn CGEventSetFlags(event: *mut CGEvent, flags: u64);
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
    let event = wheel_event(point, x, y, keys::held_flags(view))?;
    view.scrollWheel(&event);
    Ok(())
}

fn wheel_event(
    point: NSPoint,
    x: i32,
    y: i32,
    flags: NSEventModifierFlags,
) -> Result<Retained<NSEvent>> {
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
        // Without this the event takes the person's own modifiers. Core
        // Graphics and AppKit number the flags alike. 0x100 is the
        // non-coalesced bit a new event carries.
        CGEventSetFlags(event, 0x100 | flags.0 as u64);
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
