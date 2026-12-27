//! Page operations on the AppKit main thread. The semantic snapshot covers
//! common HTML/ARIA roles and names in the top-frame light DOM. WebKit's
//! native screenshot API captures a rectangle inside the live view's bounds.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use block2::RcBlock;
use clast_browser_engine::geometry::Frame;
use clast_browser_engine::reveal::{self, PUT_BACK};
use clast_browser_engine::{
    ALT, AnchorMatch, Area, CONTROL, CaptureGeometry, Described, EngineError, InspectOptions,
    InspectTarget, Inspected, Located, LoginField, META, Result, SHIFT, SearchLink, SelectedOption,
    describe_expression, inspect_expression, parse_inspected,
};
use objc2::rc::{Retained, Weak};
use objc2::{AnyThread, MainThreadOnly, Message as _};

use crate::navigation::NavigationDelegate;
use crate::passwords::Projected;
use crate::sign_in;
use crate::{backstage, dialog, full_page};
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSCompositingOperation, NSDeviceRGBColorSpace,
    NSGraphicsContext, NSImage, NSRectFillUsingOperation,
};
use objc2_foundation::{NSDictionary, NSError, NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::{WKContentWorld, WKSnapshotConfiguration, WKWebView};
use serde::Deserialize;
use tokio::sync::oneshot::Sender;

pub(super) const DOM: &str = include_str!("page_dom.js");
// Keep in sync with maxNewRefs in the DOM projection. Disjoint ranges make
// concurrent snapshots and same-URL replacements safe without host hooks.
const REF_BATCH: u64 = 512;
const MAX_JS_INTEGER: u64 = (1 << 53) - 1;
const HISTORY: usize = 128;

struct IssuedRefs {
    view: Weak<WKWebView>,
    ranges: VecDeque<Range<u64>>,
}

thread_local! {
    static NEXT_REF: Cell<u64> = const { Cell::new(1) };
    static ISSUED_REFS: RefCell<HashMap<*const WKWebView, IssuedRefs>> = RefCell::new(HashMap::new());
}

pub(super) fn remember(view: &WKWebView, range: Range<u64>) {
    if range.is_empty() {
        return;
    }
    ISSUED_REFS.with_borrow_mut(|views| {
        views.retain(|_, refs| refs.view.load().is_some());
        let refs = views
            .entry(ptr::from_ref(view))
            .or_insert_with(|| IssuedRefs {
                view: Weak::new(view),
                ranges: VecDeque::new(),
            });
        if refs.ranges.len() == HISTORY {
            refs.ranges.pop_front();
        }
        refs.ranges.push_back(range);
    });
}

pub(crate) fn was_issued(view: &WKWebView, number: u64) -> bool {
    ISSUED_REFS.with_borrow(|views| {
        views.get(&ptr::from_ref(view)).is_some_and(|refs| {
            refs.view.load().is_some() && refs.ranges.iter().any(|range| range.contains(&number))
        })
    })
}

#[derive(Deserialize)]
struct Projection {
    url: String,
    text: String,
    issued: u64,
    #[serde(default)]
    cut: Vec<(usize, usize)>,
    #[serde(default)]
    held: Vec<String>,
    /// The root element is gone.
    #[serde(default)]
    stale: bool,
}

/// The page, or with `root` only that element's subtree.
pub(crate) fn snapshot(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    url: String,
    root: Option<String>,
    show_revealed_passwords: bool,
    reply: Sender<Result<Projected>>,
) {
    let revision = delegate.revision();
    let root = match root.map(|r| (ref_number(&r), r)) {
        None => None,
        Some((Some(number), r)) => Some((number, was_issued(view, number), r)),
        Some((None, r)) => {
            let _ = reply.send(Err(EngineError::UnknownRef(r)));
            return;
        }
    };
    let first = match reserve_refs(REF_BATCH) {
        Ok(first) => first,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };
    let number = root.as_ref().map(|(number, ..)| number);
    let argument = serde_json::json!([first, number, show_revealed_passwords]).to_string();

    let weak_view = Weak::new(view);
    evaluate(view, "snapshot", argument, move |result| {
        let result = result.and_then(|json| {
            let projection: Projection = parse(&json)?;
            if projection.url != url || delegate.revision() != revision {
                return Err(engine("page changed during snapshot; retry"));
            }
            if projection.stale {
                return Err(match root {
                    Some((_, true, r)) => EngineError::StaleRef(r),
                    Some((_, false, r)) => EngineError::UnknownRef(r),
                    None => engine("invalid snapshot result"),
                });
            }
            if projection.issued > REF_BATCH {
                return Err(engine("invalid snapshot reference count"));
            }
            let view = weak_view.load().ok_or_else(|| engine("web view closed"))?;
            remember(&view, first..first + projection.issued);
            Ok(Projected {
                url,
                text: projection.text,
                revision,
                cut: projection.cut,
                fields: projection.held,
            })
        });
        let _ = reply.send(result);
    });
}

pub(super) fn reserve_refs(count: u64) -> Result<u64> {
    NEXT_REF.with(|next| {
        let first = next.get();
        if first > MAX_JS_INTEGER - count {
            return Err(engine("page reference space exhausted"));
        }
        next.set(first + count);
        Ok(first)
    })
}

pub struct CapturedShot {
    pub png: Vec<u8>,
    pub revision: u64,
    pub element: Option<CapturedElement>,
    pub geometry: Option<CaptureGeometry>,
}

/// A capture as it leaves the AppKit thread.
pub(crate) enum Image {
    Png(Vec<u8>),
    /// A drawing still to be turned into pixels ([`full_page::png`]).
    Pdf(Vec<u8>, Option<full_page::Part>),
}

pub(crate) struct Shot {
    pub image: Image,
    pub revision: u64,
    pub element: Option<CapturedElement>,
    pub geometry: Option<CaptureGeometry>,
}

pub(crate) struct CapturedPng {
    pub(crate) png: Vec<u8>,
    geometry: Option<CaptureGeometry>,
}

/// An image, what it shows of an element, and where on the page it is.
type Capture = (Image, Option<CapturedElement>, Option<CaptureGeometry>);

pub struct CapturedElement {
    pub frame: Frame,
    pub content: [f64; 4],
    pub pointer: Option<[f64; 3]>,
}

/// Fails with a retryable error when a new document commits during the
/// capture, so the image never claims the wrong revision.
pub(crate) fn screenshot(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    area: Area,
    css_element: bool,
    reply: Sender<Result<Shot>>,
) {
    let revision = delegate.revision();
    let recording = match &area {
        Area::Recording(reference) => Some(reference.clone()),
        _ => None,
    };
    let recording_area = recording.is_some();
    let finish = move |result: Result<Capture>| {
        let result = if delegate.revision() != revision {
            match recording {
                Some(reference) => Err(EngineError::StaleRef(reference)),
                None => result.and(Err(engine("page changed during screenshot; retry"))),
            }
        } else {
            result.map(|(image, element, geometry)| Shot {
                image,
                revision,
                element,
                geometry,
            })
        };
        let _ = reply.send(result);
    };
    match area {
        Area::Viewport => capture(view, None, false, move |result| {
            finish(result.map(|png| (Image::Png(png.png), None, png.geometry)))
        }),
        Area::FullPage => full_page::screenshot(view, move |result| {
            finish(result.map(|image| (image, None, None)))
        }),
        Area::Element(reference) | Area::Recording(reference) => {
            element_screenshot(view, reference, css_element, recording_area, finish)
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum ElementBox {
    Ok {
        frame: Frame,
        content: Option<[f64; 4]>,
        pointer: Option<[f64; 3]>,
        /// The page's scroll offset, which places a viewport crop in the
        /// document as Chromium records it.
        #[serde(default)]
        scroll: Option<[f64; 2]>,
    },
    Stale,
    Hidden,
    Unsupported {
        reason: Option<String>,
    },
    Offscreen,
}

// Use the same frame and content box as pointer placement.
const ELEMENT_BOX: &str = "(node, reveals) => {
    HELPERS;
    if (!node?.isConnected) return { status: 'stale' };
    if (visualViewport?.scale !== 1) return { status: 'unsupported' };
    // A script cannot see the slot of a closed shadow root, only WebKit's own
    // scrolling reaches a part in one. That part stays where it is then
    // (#1002); all others go back before anything is drawn.
    const reachClosed = () => {
        const [leftOf, topOf] = [getter(Element, 'scrollLeft'), getter(Element, 'scrollTop')];
        const seen = [];
        for (let n = node; n; n = up(n)) seen.push([n, leftOf(n), topOf(n)]);
        const shadowOf = getter(Element, 'shadowRoot');
        if (!seen.slice(1).some(([n]) => n.localName.includes('-') && !shadowOf(n))) return;
        Element.prototype.scrollIntoView.call(node,
            { block: 'nearest', inline: 'nearest', behavior: 'instant' });
        for (const [n, left, top] of seen) {
            if (leftOf(n) === left && topOf(n) === top) continue;
            Element.prototype.scrollTo.call(n, { left, top, behavior: 'instant' });
        }
    };
    if (reveals) {
        reachClosed();
        reveal(node, new Map(), true);
    }
    const frame = frameOf(node);
    if (!frame.rect[2] || !frame.rect[3] || getComputedStyle(node).visibility !== 'visible') {
        return { status: 'hidden' };
    }
    const c = boxOf(node, false);
    const content = transformedBy(node) || node.ownerDocument !== document
        ? null : [c.left, c.top, c.width, c.height];
    return { status: 'ok', frame, content, scroll: [scrollX, scrollY] };
}";

/// Tells the captures of a page apart.
static NEXT_CAPTURE: AtomicU64 = AtomicU64::new(1);

fn element_screenshot(
    view: &WKWebView,
    reference: String,
    css: bool,
    recording: bool,
    finish: impl FnOnce(Result<Capture>) + 'static,
) {
    let css = css || recording;
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let weak_view = Weak::new(view);
    let measure = reveal::script(ELEMENT_BOX);
    let (before, after) = if recording {
        let sample =
            |first: bool| dom_call("recording_box", &format!("[{number}, {measure}, {first}]"));
        (sample(true), sample(false))
    } else {
        let node = format!("globalThis.__clastPage?.nodes.get({number})");
        // A capture that timed out or that a dialog cut short can still be
        // under way: the next one puts its changes back first, and it leaves
        // the next one's alone. A page that is left can come back as it was.
        let capture = NEXT_CAPTURE.fetch_add(1, Ordering::Relaxed);
        let before = format!(
            "(() => {{ \
             if (!globalThis.__clastPutBack) {{ \
               const putBack = globalThis.__clastPutBack = () => {{ {PUT_BACK} }}; \
               addEventListener('pagehide', (event) => {{ if (event.isTrusted) putBack(); }}); \
             }} \
             globalThis.__clastPutBack(); \
             let box; \
             try {{ box = ({measure})({node}, true); }} \
             finally {{ if (box?.status !== 'ok') globalThis.__clastPutBack(); }} \
             if (globalThis.__clastRevealed) globalThis.__clastRevealed.capture = {capture}; \
             return JSON.stringify(box); }})()"
        );
        let after = format!(
            "(() => {{ try {{ return JSON.stringify(({measure})({node}, false)); }} \
             finally {{ if (globalThis.__clastRevealed?.capture === {capture}) \
             globalThis.__clastPutBack(); }} }})()"
        );
        (before, after)
    };
    evaluate_script(view, &before, move |result| {
        let document_box = result.and_then(|json| parse(&json));
        let (frame, content, pointer, scroll) = match document_box {
            Ok(ElementBox::Ok {
                frame,
                content,
                pointer,
                scroll,
            }) => (frame, content, pointer, scroll),
            Ok(ElementBox::Stale) if previously_issued => {
                return finish(Err(EngineError::StaleRef(reference)));
            }
            Ok(ElementBox::Stale) => return finish(Err(EngineError::UnknownRef(reference))),
            Ok(ElementBox::Hidden) if !recording => {
                return finish(Err(EngineError::NotInteractable(
                    reference,
                    "element has no visible box".into(),
                )));
            }
            Ok(ElementBox::Offscreen | ElementBox::Hidden) => {
                return finish(Err(EngineError::NotInteractable(
                    reference,
                    "offscreen".into(),
                )));
            }
            Ok(ElementBox::Unsupported { reason }) => {
                return finish(Err(reason.map_or_else(zoomed, EngineError::CannotCapture)));
            }
            Err(error) => return finish(Err(error)),
        };
        let Some(view) = weak_view.load() else {
            return finish(Err(engine("web view closed")));
        };
        let [x, y, width, height] = frame.rect;
        let crop = if recording {
            recording_crop(frame.rect)
        } else {
            Ok(NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)))
        };
        // CSS viewport coordinates match WebKit snapshot coordinates at unit page zoom.
        // SAFETY: This view is owned by the AppKit main thread.
        let crop = match unsafe { view.pageZoom() } {
            1.0 => crop,
            _ => Err(zoomed()),
        };
        // The page may have moved for the capture, so `after` runs also when
        // that failed.
        let area = crop.as_ref().map_or(NSRect::ZERO, |crop| *crop);
        let drawn = !recording && !contains(view.bounds(), enclosing(area));
        let scroll = scroll.unwrap_or_default();
        let captured = move |result: Result<(Image, Option<CaptureGeometry>)>| {
            let Some(view) = weak_view.load() else {
                return finish(Err(engine("web view closed")));
            };
            let bounds = view.bounds();
            // The DOM lookup and native capture are separate async operations.
            // Check that neither navigation nor layout changed the target.
            evaluate_script(&view, &after, move |measured| {
                let captured = result.and_then(|(image, mut geometry)| match parse(&measured?)? {
                    ElementBox::Ok {
                        frame: after,
                        content: after_content,
                        scroll: after_scroll,
                        ..
                    } if (match drawn {
                        // A drawing shows a place in the document, whatever
                        // the person scrolls to meanwhile.
                        true => same_place(
                            (frame.rect, scroll),
                            (after.rect, after_scroll.unwrap_or_default()),
                        ),
                        false => after.rect == frame.rect,
                    }) && (!css
                        || (after.style == frame.style && after_content == content)) =>
                    {
                        // A transformed element's bounding box has no known
                        // mapping onto the original element's frame.
                        if recording
                            || content.is_none()
                            || geometry.is_some_and(|geometry| {
                                geometry.viewport != [bounds.size.width, bounds.size.height]
                            })
                        {
                            geometry = None;
                        }
                        // Record the crop in document coordinates, so a
                        // scroll between two captures keeps them comparable.
                        if let Some(geometry) = &mut geometry {
                            geometry.crop[0] += scroll[0];
                            geometry.crop[1] += scroll[1];
                        }
                        let content = if recording {
                            Some([0.0, 0.0, area.size.width, area.size.height])
                        } else {
                            content.filter(|_| css)
                        };
                        let pointer = pointer.and_then(|[px, py, feedback]| {
                            let (x, y) = (px - area.origin.x, py - area.origin.y);
                            (x >= 0.0 && y >= 0.0 && x < area.size.width && y < area.size.height)
                                .then_some([x, y, feedback])
                        });
                        let element = content.map(|content| CapturedElement {
                            frame,
                            content,
                            pointer,
                        });
                        Ok((image, element, geometry))
                    }
                    ElementBox::Stale => Err(EngineError::StaleRef(reference)),
                    ElementBox::Offscreen | ElementBox::Hidden if recording => {
                        Err(EngineError::NotInteractable(reference, "offscreen".into()))
                    }
                    ElementBox::Ok { .. } if recording => {
                        Err(EngineError::NotInteractable(reference, "moving".into()))
                    }
                    ElementBox::Unsupported { reason } if recording => {
                        Err(reason.map_or_else(zoomed, EngineError::CannotCapture))
                    }
                    _ => Err(engine("element moved during screenshot; retry")),
                });
                finish(captured);
            });
        };
        match crop {
            Err(error) => captured(Err(error)),
            Ok(crop) if drawn => draw_element(&view, crop, scroll, css, captured),
            Ok(crop) => capture(&view, Some(crop), css, move |shot| {
                captured(shot.map(|shot| (Image::Png(shot.png), shot.geometry)));
            }),
        }
    });
}

/// Whether two readings of `(rect in the view, scroll offset)` are the same
/// place in the document. Their sum can differ in its last bits.
fn same_place(
    (before, [sx, sy]): ([f64; 4], [f64; 2]),
    (after, [tx, ty]): ([f64; 4], [f64; 2]),
) -> bool {
    let before = [before[0] + sx, before[1] + sy, before[2], before[3]];
    let after = [after[0] + tx, after[1] + ty, after[2], after[3]];
    before.iter().zip(after).all(|(a, b)| (a - b).abs() < 0.01)
}

/// Draws the element at `crop` in the view, which is not all in view, from
/// the document. The image has one pixel per CSS pixel.
fn draw_element(
    view: &WKWebView,
    crop: NSRect,
    [sx, sy]: [f64; 2],
    css: bool,
    finish: impl FnOnce(Result<(Image, Option<CaptureGeometry>)>) + 'static,
) {
    // WebKit draws whole pixels of the document.
    let shift = |rect: NSRect, [x, y]: [f64; 2]| {
        let origin = NSPoint::new(rect.origin.x + x, rect.origin.y + y);
        NSRect::new(origin, rect.size)
    };
    let whole = enclosing(shift(crop, [sx, sy]));
    if let Err(error) = check_size(whole.size) {
        return finish(Err(error));
    }
    let place = shift(whole, [-sx, -sy]);
    let shown = if css { crop } else { place };
    let size = NSSize::new(shown.size.width.ceil(), shown.size.height.ceil());
    let at = NSPoint::new(
        place.origin.x - shown.origin.x,
        place.origin.y - shown.origin.y,
    );
    let viewport = view.bounds().size;
    let geometry = CaptureGeometry {
        viewport: [viewport.width, viewport.height],
        crop: [
            shown.origin.x,
            shown.origin.y,
            shown.size.width,
            shown.size.height,
        ],
        scale: 1.0,
    };
    full_page::draw(view, Some(whole), move |pdf| {
        finish(pdf.map(|pdf| (Image::Pdf(pdf, Some((size, at))), Some(geometry))));
    });
}

const RECORDING_MAX_SIDE: f64 = 2048.0;
const RECORDING_MAX_AREA: f64 = 2_073_600.0;

fn recording_crop([x, y, width, height]: [f64; 4]) -> Result<NSRect> {
    if width.max(height) > RECORDING_MAX_SIDE || width * height > RECORDING_MAX_AREA {
        return Err(EngineError::CannotCapture(format!(
            "the recording area exceeds {RECORDING_MAX_SIDE} px per side or {RECORDING_MAX_AREA} px total"
        )));
    }
    // Keep only whole cells inside the CSS border box. Rounding out would
    // put neighboring pixels in the recording at fractional edges.
    let origin = NSPoint::new(x.ceil(), y.ceil());
    let size = NSSize::new(
        (x + width).floor() - origin.x,
        (y + height).floor() - origin.y,
    );
    if size.width <= 0.0 || size.height <= 0.0 {
        return Err(EngineError::CannotCapture(
            "the recording area is smaller than one pixel".into(),
        ));
    }
    Ok(NSRect::new(origin, size))
}

pub(crate) fn ref_number(reference: &str) -> Option<u64> {
    reference
        .strip_prefix('e')
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| *n > 0 && *n <= MAX_JS_INTEGER && reference == format!("e{n}"))
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum InputResult {
    Ok,
    Stale,
    Hidden,
    Rejected { reason: String },
}

/// What [`input`] does to the element.
pub(crate) enum Action {
    /// Click it, with these held modifiers.
    Click(u8),
    /// Check that a click would reach it and focus it if it can take
    /// focus, so a focus handler runs before the click is sent.
    Reach,
    /// Focus it with no other check, as `select_option` first does.
    FocusSelect,
    /// Focus it and insert text at the caret.
    Type(String),
    /// Focus it, for native keys sent next.
    Focus,
    /// Focus it and select all of its text, for native text sent next.
    Select,
}

/// Runs `action` on the element behind `reference` by dispatching DOM
/// events from the isolated client world.
pub(crate) fn input(
    view: &WKWebView,
    reference: String,
    action: Action,
    reply: impl FnOnce(Result<()>) + 'static,
) {
    input_asking(view, None, reference, action, reply);
}

/// [`input`] as a call's first stage: the call begins once the page runs
/// its script, not when AppKit hands it over. A refused call's script still
/// runs once the dialog is answered, as WebKit queued it: it does nothing,
/// and the caller's later stages send nothing.
pub(crate) fn first_input(
    view: &WKWebView,
    begin: dialog::Begin,
    reference: String,
    action: Action,
    reply: impl FnOnce(Result<()>) + 'static,
) {
    // Before the wait, so a dialog that opens meanwhile refuses the call.
    let asking = begin.on_page(view);
    if !backstage::awaits_focus(view) {
        input_asking(view, Some(asking), reference, action, reply);
        return;
    }
    // A field focused before the page itself is never gets its focus event.
    let wait = format!(
        "await new Promise((done) => {{
            addEventListener('focus', done, {{ once: true }});
            setTimeout(done, {});
        }}); return '';",
        backstage::FOCUS_WITHIN.as_millis()
    );
    let retained = view.retain();
    evaluate_async_script(view, &wait, move |_| {
        input_asking(&retained, Some(asking), reference, action, reply);
    });
}

fn input_asking(
    view: &WKWebView,
    asking: Option<dialog::Asking>,
    reference: String,
    action: Action,
    reply: impl FnOnce(Result<()>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        reply(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let (operation, argument) = match &action {
        Action::Type(text) => ("type", serde_json::json!([number, text])),
        Action::Click(0) => ("click", serde_json::json!([number])),
        &Action::Click(held) => (
            "click",
            serde_json::json!([number, {
                "altKey": held & ALT != 0,
                "ctrlKey": held & CONTROL != 0,
                "metaKey": held & META != 0,
                "shiftKey": held & SHIFT != 0,
            }]),
        ),
        Action::Reach => ("reach", serde_json::json!([number])),
        Action::FocusSelect => ("select_focus", serde_json::json!([number])),
        Action::Focus => ("focus", serde_json::json!([number])),
        Action::Select => ("fill", serde_json::json!([number])),
    };
    let mut script = dom_call(operation, &argument.to_string());
    // The question goes before anything the script does.
    if let Some(asking) = &asking {
        let refused = serde_json::json!({
            "status": "rejected",
            "reason": "a dialog opened before the call ran",
        });
        script = format!(
            "{} ? JSON.stringify({refused}) : {script}",
            asking.refused()
        );
    }
    evaluate_script(view, &script, move |result| {
        drop(asking);
        reply(result.and_then(|json| input_result(&json, reference, previously_issued)));
    });
}

/// What a script that answers an [`InputResult`] did to the element behind
/// `reference`, a ref this view issued before when `issued`.
pub(super) fn input_result(json: &str, reference: String, issued: bool) -> Result<()> {
    match parse(json)? {
        InputResult::Ok => Ok(()),
        InputResult::Stale if issued => Err(EngineError::StaleRef(reference)),
        InputResult::Stale => Err(EngineError::UnknownRef(reference)),
        InputResult::Hidden => Err(EngineError::NotInteractable(
            reference,
            "element has no visible box".into(),
        )),
        InputResult::Rejected { reason } => Err(EngineError::NotInteractable(reference, reason)),
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum SelectResult {
    Ok { value: String, label: String },
    Stale,
    Rejected { reason: String },
}

/// Chooses the option of the `<select>` behind `reference` whose value, or
/// else label, is `option`, firing `input` and `change` when it changes.
pub(crate) fn select_option(
    view: &WKWebView,
    reference: String,
    option: &str,
    finish: impl FnOnce(Result<SelectedOption>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let argument = serde_json::json!([number, option]).to_string();
    evaluate(view, "select_option", argument, move |result| {
        finish(result.and_then(|json| match parse(&json)? {
            SelectResult::Ok { value, label } => Ok(SelectedOption { value, label }),
            SelectResult::Stale if previously_issued => Err(EngineError::StaleRef(reference)),
            SelectResult::Stale => Err(EngineError::UnknownRef(reference)),
            SelectResult::Rejected { reason } => {
                Err(EngineError::NotInteractable(reference, reason))
            }
        }));
    });
}

/// Binds the password, username or email field behind `reference` for a
/// saved-login fill: the sign-in bridge keeps the field under a fresh
/// binding id. Answers the id, the origin of the document holding the field
/// and the kind of field.
pub(crate) fn bind_login(
    view: &WKWebView,
    reference: String,
    finish: impl FnOnce(Result<(String, String, LoginField)>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let view = view.retain();
    let armed = view.clone();
    sign_in::arm_bind(&armed, move |nonce| {
        let nonce = match nonce {
            Ok(nonce) if !nonce.is_empty() => nonce,
            Ok(_) => return finish(Err(engine("the page cannot bind a login field"))),
            Err(error) => return finish(Err(error)),
        };
        let argument = serde_json::json!([number, nonce]).to_string();
        let bound = view.clone();
        evaluate(&view, "bind_login", argument, move |result| {
            let result =
                result.and_then(|json| input_result(&json, reference.clone(), previously_issued));
            if let Err(error) = result {
                return finish(Err(error));
            }
            let binding = nonce.clone();
            sign_in::bound_field(&bound, &binding, move |bound| {
                finish(bound.and_then(|bound| match bound {
                    Some((origin, field)) => Ok((nonce, origin, field)),
                    None => Err(EngineError::NotInteractable(
                        reference,
                        "the page keeps no login field there".into(),
                    )),
                }));
            });
        });
    });
}

#[derive(Deserialize)]
struct PasteResult {
    insert: bool,
}

/// Sends the focused element a cancelable `paste` event carrying `text`;
/// whether the page left the insertion to the browser.
pub(crate) fn paste_event(
    view: &WKWebView,
    text: &str,
    finish: impl FnOnce(Result<bool>) + 'static,
) {
    let argument = serde_json::to_string(text).expect("a string serializes");
    evaluate(view, "paste", argument, move |result| {
        finish(result.and_then(|json| Ok(parse::<PasteResult>(&json)?.insert)));
    });
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum ValueResult {
    Ok { value: String },
    Stale,
}

/// The text the field behind `reference` holds.
pub(crate) fn field_value(
    view: &WKWebView,
    reference: String,
    finish: impl FnOnce(Result<String>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    evaluate(view, "value", number.to_string(), move |result| {
        finish(result.and_then(|json| match parse(&json)? {
            ValueResult::Ok { value } => Ok(value),
            ValueResult::Stale => Err(EngineError::StaleRef(reference)),
        }));
    });
}

/// Runs the DOM script with `argument`, a JSON value.
pub(super) fn evaluate(
    view: &WKWebView,
    operation: &str,
    argument: String,
    finish: impl FnOnce(Result<String>) + 'static,
) {
    evaluate_script(view, &dom_call(operation, &argument), finish);
}

/// The OpenSearch description `view`'s page links to.
pub fn search_link(view: &WKWebView, finish: impl FnOnce(Option<SearchLink>) + 'static) {
    evaluate_script(view, SearchLink::SCRIPT, move |result| {
        finish(result.ok().and_then(|result| SearchLink::parse(&result)));
    });
}

/// The DOM script's call of `operation` with `argument`, a JSON value.
fn dom_call(operation: &str, argument: &str) -> String {
    // The file is one function expression; Prettier ends it with `;`.
    let function = DOM.trim_end().trim_end_matches(';');
    format!("({function})(\"{operation}\", {argument})")
}

pub(super) fn overlay_script(layer: &str, items: &[clast_browser_engine::OverlayItem]) -> String {
    let layer = serde_json::json!(layer);
    let overlay = clast_browser_engine::overlay_expression();
    if items.is_empty() {
        return format!("JSON.stringify(({overlay})({layer}, []))");
    }
    let numbers: Vec<_> = items.iter().map(|item| ref_number(&item.r#ref)).collect();
    let nodes = dom_call("overlay_nodes", &serde_json::json!(numbers).to_string());
    let items = serde_json::json!(items);
    format!("JSON.stringify(({overlay})({layer}, {items}, ...({nodes})))")
}

pub(super) fn evaluate_script(
    view: &WKWebView,
    script: &str,
    finish: impl FnOnce(Result<String>) + 'static,
) {
    let script = NSString::from_str(script);
    let callback = script_callback(finish);
    // SAFETY: main-thread objects and a block WebKit copies. The script
    // uses the main frame in the native client's isolated world.
    unsafe {
        let world = WKContentWorld::defaultClientWorld(view.mtm());
        view.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
            &script,
            None,
            &world,
            Some(&callback),
        );
    }
}

pub(super) fn evaluate_async_script(
    view: &WKWebView,
    body: &str,
    finish: impl FnOnce(Result<String>) + 'static,
) {
    let body = NSString::from_str(body);
    let callback = script_callback(finish);
    // SAFETY: same main-frame world and lifetime as evaluate_script.
    unsafe {
        let world = WKContentWorld::defaultClientWorld(view.mtm());
        view.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
            &body,
            None,
            None,
            &world,
            Some(&callback),
        );
    }
}

pub(super) fn script_callback(
    finish: impl FnOnce(Result<String>) + 'static,
) -> RcBlock<dyn Fn(*mut AnyObject, *mut NSError)> {
    let finish = Cell::new(Some(finish));
    RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
        let Some(finish) = finish.take() else { return };
        // SAFETY: WebKit supplies live objects for the duration of this block.
        let result = match unsafe { (value.as_ref(), error.as_ref()) } {
            (_, Some(error)) => Err(engine(error.localizedDescription().to_string())),
            (Some(value), None) => value
                .downcast_ref::<NSString>()
                .map(ToString::to_string)
                .ok_or_else(|| engine("unexpected WebKit page script result")),
            (None, None) => Err(engine("missing WebKit page script result")),
        };
        finish(result);
    })
}

/// The largest capture of the view, in points.
const MAX_SIDE: f64 = 4096.0;
const MAX_AREA: f64 = 8_388_608.0;

fn check_size(NSSize { width, height }: NSSize) -> Result<()> {
    if width.max(height) > MAX_SIDE || width * height > MAX_AREA {
        return Err(EngineError::CannotCapture(format!(
            "the area is too large; the limit is {MAX_SIDE} points a side and {MAX_AREA} in all"
        )));
    }
    Ok(())
}

/// The whole points `rect` lies on.
fn enclosing(rect: NSRect) -> NSRect {
    let (x, y) = (rect.origin.x.floor(), rect.origin.y.floor());
    NSRect::new(
        NSPoint::new(x, y),
        NSSize::new(
            (rect.origin.x + rect.size.width).ceil() - x,
            (rect.origin.y + rect.size.height).ceil() - y,
        ),
    )
}

fn contains(outer: NSRect, inner: NSRect) -> bool {
    inner.origin.x >= outer.origin.x
        && inner.origin.y >= outer.origin.y
        && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width
        && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height
}

pub(crate) fn capture(
    view: &WKWebView,
    crop: Option<NSRect>,
    css: bool,
    finish: impl FnOnce(Result<CapturedPng>) + 'static,
) {
    let bounds = view.bounds();
    let rect = crop.map_or(bounds, enclosing);
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 || !contains(bounds, rect) {
        return finish(Err(EngineError::CannotCapture(match crop {
            Some(_) => "the element does not fit inside the view".into(),
            None => "the view has no size".into(),
        })));
    }
    if let Err(error) = check_size(rect.size) {
        return finish(Err(error));
    }

    let css_crop = crop.filter(|_| css);
    // SAFETY: This view is owned by the AppKit main thread.
    let unit_zoom = unsafe { view.pageZoom() } == 1.0;
    let finish = Cell::new(Some(finish));
    let callback = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
        let Some(finish) = finish.take() else { return };
        // SAFETY: WebKit supplies live objects for the duration of this block.
        let result = match unsafe { (image.as_ref(), error.as_ref()) } {
            (_, Some(error)) => Err(engine(error.localizedDescription().to_string())),
            (Some(image), None) => snapshot_bitmap(image, css_crop.map(|crop| (crop, rect)))
                .and_then(|bitmap| {
                    let captured = css_crop.unwrap_or(rect);
                    let [x, y] = [captured.origin.x, captured.origin.y];
                    let [width, height] = [captured.size.width, captured.size.height];
                    let scale = if css_crop.is_some() {
                        Some(1.0)
                    } else {
                        let sx = bitmap.pixelsWide() as f64 / width;
                        let sy = bitmap.pixelsHigh() as f64 / height;
                        (sx == sy).then_some(sx)
                    };
                    Ok(CapturedPng {
                        png: encode(&bitmap)?,
                        geometry: scale.filter(|_| unit_zoom).map(|scale| CaptureGeometry {
                            viewport: [bounds.size.width, bounds.size.height],
                            crop: [x, y, width, height],
                            scale,
                        }),
                    })
                }),
            (None, None) => Err(engine("WebKit returned no screenshot image")),
        };
        finish(result);
    });
    // SAFETY: Main-thread objects, a checked rect within the view's bounds,
    // and an owned block that WebKit copies for asynchronous delivery.
    unsafe {
        let configuration = WKSnapshotConfiguration::new(view.mtm());
        configuration.setRect(rect);
        view.takeSnapshotWithConfiguration_completionHandler(Some(&configuration), &callback);
    }
}

fn snapshot_bitmap(
    image: &NSImage,
    css: Option<(NSRect, NSRect)>,
) -> Result<Retained<NSBitmapImageRep>> {
    match css {
        Some((crop, captured)) => css_bitmap(image, crop, captured),
        None => {
            let tiff = image
                .TIFFRepresentation()
                .ok_or_else(|| engine("WebKit image has no bitmap data"))?;
            NSBitmapImageRep::imageRepWithData(&tiff).ok_or_else(|| engine("invalid WebKit bitmap"))
        }
    }
}

pub(crate) fn encode(bitmap: &NSBitmapImageRep) -> Result<Vec<u8>> {
    // SAFETY: The properties dictionary is empty and is typed to the API.
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .ok_or_else(|| engine("could not encode WebKit image as PNG"))?;
    Ok(png.to_vec())
}

/// Draw the native snapshot at one pixel per CSS pixel, aligned to the
/// element's border corner even when the snapshot's enclosing rect began
/// at an earlier whole pixel.
fn css_bitmap(
    image: &NSImage,
    crop: NSRect,
    captured: NSRect,
) -> Result<Retained<NSBitmapImageRep>> {
    let size = NSSize::new(crop.size.width.ceil(), crop.size.height.ceil());
    // Snapshot coordinates start at the top, AppKit drawing at the bottom.
    let destination = NSRect::new(
        NSPoint::new(
            captured.origin.x - crop.origin.x,
            size.height - captured.size.height + crop.origin.y - captured.origin.y,
        ),
        captured.size,
    );
    bitmap(size, || {
        NSRectFillUsingOperation(
            NSRect::new(NSPoint::ZERO, size),
            NSCompositingOperation::Clear,
        );
        image.drawInRect(destination);
    })
}

/// An RGBA bitmap of `size` whole pixels, with `draw` as its content.
pub(crate) fn bitmap(size: NSSize, draw: impl FnOnce()) -> Result<Retained<NSBitmapImageRep>> {
    // SAFETY: Null planes let AppKit allocate storage for this RGBA bitmap.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), ptr::null_mut(), size.width as isize, size.height as isize,
            8, 4, true, false, NSDeviceRGBColorSpace, 0, 0,
        )
    }
    .ok_or_else(|| engine("could not allocate screenshot bitmap"))?;
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)
        .ok_or_else(|| engine("could not draw screenshot bitmap"))?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    draw();
    NSGraphicsContext::restoreGraphicsState_class();
    Ok(bitmap)
}

/// The element a picked element's DOM anchor names in the current
/// document, as a ref; `None` when nothing or several elements match. A
/// commit during the lookup fails it as stale, as for a snapshot.
pub(crate) fn find_anchor(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    anchor: &str,
    reply: Sender<Result<Option<String>>>,
) {
    let revision = delegate.revision();
    let candidate = match reserve_refs(1) {
        Ok(candidate) => candidate,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };
    let dom = DOM.trim_end().trim_end_matches(';');
    let anchor = serde_json::Value::from(anchor);
    let script = format!(
        "((dom, anchor) => {{ const node = anchor('find', {anchor}); \
         return JSON.stringify(node ? dom('pick', [{candidate}, node]) : null); }})\
         (({dom}), ({}))",
        clast_browser_engine::anchor_expression(),
    );
    let weak_view = Weak::new(view);
    evaluate_script(view, &script, move |result| {
        let result = result.and_then(|json| {
            if delegate.revision() != revision {
                return Err(EngineError::StaleRevision(
                    "page changed while finding the anchor".into(),
                ));
            }
            let Some(number) = parse::<Option<u64>>(&json)? else {
                return Ok(None);
            };
            if number == candidate {
                let view = weak_view.load().ok_or_else(|| engine("web view closed"))?;
                remember(&view, candidate..candidate + 1);
            }
            Ok(Some(format!("e{number}")))
        });
        let _ = reply.send(result);
    });
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum AnchorResult {
    Found {
        number: u64,
    },
    Ambiguous,
    Missing,
    Invalid,
    Unreadable,
    /// The match is unique, but the page already holds the most refs it
    /// may: `dom('pick')` could not name it.
    Full,
}

pub(crate) fn lookup_anchor(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    anchor: &str,
    reply: Sender<Result<AnchorMatch>>,
) {
    let revision = delegate.revision();
    let candidate = match reserve_refs(1) {
        Ok(candidate) => candidate,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };
    let dom = DOM.trim_end().trim_end_matches(';');
    let anchor = serde_json::Value::from(anchor);
    let script = format!(
        "((dom, anchor) => {{ const match = anchor('lookup', {anchor}); \
         if (match.status !== 'found') return JSON.stringify(match); \
         const ref = dom('pick', [{candidate}, match.element]); \
         return JSON.stringify(ref === null ? {{ status: 'full' }} : {{ status: 'found', number: ref }}); }})\
         (({dom}), ({}))",
        clast_browser_engine::anchor_expression(),
    );
    let weak_view = Weak::new(view);
    evaluate_script(view, &script, move |result| {
        let result = result.and_then(|json| {
            if delegate.revision() != revision {
                return Err(EngineError::StaleRevision(
                    "page changed while looking up the anchor".into(),
                ));
            }
            match parse::<AnchorResult>(&json)? {
                AnchorResult::Found { number } => {
                    if number == candidate {
                        let view = weak_view.load().ok_or_else(|| engine("web view closed"))?;
                        remember(&view, candidate..candidate + 1);
                    }
                    Ok(AnchorMatch::Found {
                        r#ref: format!("e{number}"),
                    })
                }
                AnchorResult::Ambiguous => Ok(AnchorMatch::Ambiguous),
                AnchorResult::Missing => Ok(AnchorMatch::Missing),
                AnchorResult::Invalid => Err(EngineError::InvalidAnchor),
                AnchorResult::Unreadable => Err(engine("could not read the anchor's matches")),
                AnchorResult::Full => Err(engine("too many element refs on this page")),
            }
        });
        let _ = reply.send(result);
    });
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Found {
    Ok {
        r#ref: Option<u64>,
        #[serde(default)]
        more: bool,
    },
    Invalid,
    Full,
}

/// The first element matching the CSS `selector`, as a ref in the snapshot
/// series (an element a snapshot already named keeps its ref), and whether
/// another element matches too. A commit
/// during the lookup fails it, so the ref never pairs with the wrong
/// document.
pub(crate) fn locate(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    selector: String,
    reply: Sender<Result<Option<Located>>>,
) {
    let revision = delegate.revision();
    let candidate = match reserve_refs(1) {
        Ok(candidate) => candidate,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };
    let argument = serde_json::json!([candidate, selector]).to_string();
    let weak_view = Weak::new(view);
    evaluate(view, "locate", argument, move |result| {
        let result = result.and_then(|json| match parse(&json)? {
            Found::Invalid => Err(EngineError::InvalidSelector(selector)),
            _ if delegate.revision() != revision => {
                // "navigated" is what a workflow wait retries on.
                Err(engine("page navigated while locating; retry"))
            }
            Found::Full => Err(engine("too many element refs on this page")),
            Found::Ok { r#ref: None, .. } => Ok(None),
            Found::Ok {
                r#ref: Some(number),
                more,
            } => {
                if number == candidate {
                    let view = weak_view.load().ok_or_else(|| engine("web view closed"))?;
                    remember(&view, candidate..candidate + 1);
                }
                Ok(Some(Located {
                    r#ref: format!("e{number}"),
                    more,
                }))
            }
        });
        let _ = reply.send(result);
    });
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Visibility {
    Ok { visible: bool },
    Stale,
}

/// Whether the element behind `reference` is attached, has a size and is
/// not hidden by CSS.
pub(crate) fn is_visible(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    reference: String,
    reply: Sender<Result<bool>>,
) {
    let Some(number) = ref_number(&reference) else {
        let _ = reply.send(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let revision = delegate.revision();
    let previously_issued = was_issued(view, number);
    evaluate(view, "visible", number.to_string(), move |result| {
        let result = result.and_then(|json| match parse(&json)? {
            _ if delegate.revision() != revision => Err(EngineError::StaleRef(reference)),
            Visibility::Ok { visible } => Ok(visible),
            Visibility::Stale if previously_issued => Err(EngineError::StaleRef(reference)),
            Visibility::Stale => Err(EngineError::UnknownRef(reference)),
        });
        let _ = reply.send(result);
    });
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Description {
    /// With what the page's password fields hold now.
    Ok {
        described: String,
        held: Vec<String>,
    },
    Stale,
}

#[derive(Deserialize)]
struct Cut {
    #[serde(default)]
    cut: bool,
}

/// What [`describe`] read.
pub(crate) struct Read {
    pub(crate) described: Described,
    /// A text of it was cut off.
    pub(crate) cut: bool,
    /// What the page's password fields hold now.
    pub(crate) held: Vec<String>,
}

/// The label, text and test id of the element behind `reference`.
pub(crate) fn describe(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    reference: String,
    reply: Sender<Result<Read>>,
) {
    let Some(number) = ref_number(&reference) else {
        let _ = reply.send(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let revision = delegate.revision();
    let previously_issued = was_issued(view, number);
    let script = format!(
        "(() => {{ const node = globalThis.__clastPage?.nodes.get({number}); \
         return JSON.stringify(node?.isConnected ? {{ status: 'ok', described: ({})(node), held: {} }} \
         : {{ status: 'stale' }}); }})()",
        describe_expression(),
        dom_call("held", "null"),
    );
    evaluate_script(view, &script, move |result| {
        let result = result.and_then(|json| match parse(&json)? {
            _ if delegate.revision() != revision => Err(EngineError::StaleRef(reference)),
            Description::Ok { described, held } => Ok(Read {
                cut: parse::<Cut>(&described)?.cut,
                described: parse(&described)?,
                held,
            }),
            Description::Stale if previously_issued => Err(EngineError::StaleRef(reference)),
            Description::Stale => Err(EngineError::UnknownRef(reference)),
        });
        let _ = reply.send(result);
    });
}

/// The markup of `target` and the selectors that find it.
pub(crate) fn inspect(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    target: InspectTarget,
    options: &InspectOptions,
    reply: Sender<Result<Option<Inspected>>>,
) {
    let (script, options) = (inspect_expression(), options.arguments());
    let (script, issued) = match &target {
        InspectTarget::Selector(selector) => {
            let selector = serde_json::Value::from(selector.as_str());
            (format!("({script})(null, {selector}, {options})"), false)
        }
        InspectTarget::Ref(r) => {
            let Some(number) = ref_number(r) else {
                let _ = reply.send(Err(EngineError::UnknownRef(r.clone())));
                return;
            };
            let script = format!(
                "(() => {{ const node = globalThis.__clastPage?.nodes.get({number}); \
                 return node?.isConnected ? ({script})(node, null, {options}) : 'detached'; }})()"
            );
            (script, was_issued(view, number))
        }
    };
    let revision = delegate.revision();
    evaluate_script(view, &script, move |result| {
        let moved = delegate.revision() != revision;
        let result = result.and_then(|json| match &target {
            InspectTarget::Ref(r) if moved || (issued && json == "detached") => {
                Err(EngineError::StaleRef(r.clone()))
            }
            InspectTarget::Ref(r) if json == "detached" => Err(EngineError::UnknownRef(r.clone())),
            InspectTarget::Selector(_) if moved => {
                Err(engine("page navigated while inspecting; retry"))
            }
            _ => parse_inspected(&json, &target),
        });
        let _ = reply.send(result);
    });
}

pub(crate) fn parse<T: for<'de> Deserialize<'de>>(json: &str) -> Result<T> {
    clast_browser_engine::from_page_json(json)
        .map_err(|error| engine(format!("invalid WebKit page script result: {error}")))
}

fn zoomed() -> EngineError {
    EngineError::CannotCapture("element screenshots need the page at 100% zoom".into())
}

pub(crate) fn engine(message: impl Into<String>) -> EngineError {
    EngineError::Engine(message.into())
}
