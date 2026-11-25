//! Page operations on the AppKit main thread. The semantic snapshot covers
//! common HTML/ARIA roles and names in the top-frame light DOM. WebKit's
//! native screenshot API captures a rectangle inside the live view's bounds.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::ptr;

use block2::RcBlock;
use clast_browser_engine::{Area, Capability, EngineError, PageSnapshot, Result, Screenshot};
use objc2::MainThreadOnly;
use objc2::rc::{Retained, Weak};

use crate::navigation::NavigationDelegate;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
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
    reply: Sender<Result<PageSnapshot>>,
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
    let argument = match &root {
        Some((number, ..)) => serde_json::json!([first, number]).to_string(),
        None => first.to_string(),
    };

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
            Ok(PageSnapshot {
                url,
                text: projection.text,
                revision,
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

/// Fails with a retryable error when a new document commits during the
/// capture, so the PNG never claims the wrong revision.
pub(crate) fn screenshot(
    view: &WKWebView,
    delegate: Retained<NavigationDelegate>,
    area: Area,
    reply: Sender<Result<Screenshot>>,
) {
    let revision = delegate.revision();
    let finish = move |result: Result<Vec<u8>>| {
        let result = result.and_then(|png| {
            if delegate.revision() == revision {
                Ok(Screenshot {
                    png,
                    revision,
                    element: None,
                })
            } else {
                Err(engine("page changed during screenshot; retry"))
            }
        });
        let _ = reply.send(result);
    };
    match area {
        Area::Viewport => capture(view, None, finish),
        Area::FullPage => full_screenshot(view, finish),
        Area::Element(reference) => element_screenshot(view, reference, finish),
    }
}

fn full_screenshot(view: &WKWebView, finish: impl FnOnce(Result<Vec<u8>>) + 'static) {
    let weak_view = Weak::new(view);
    evaluate(view, "full", "0".into(), move |result| {
        // A fitting document is entirely visible. Do not substitute a
        // viewport capture for a document with overflowing content.
        let document = match result {
            Ok(status) if status != "overflow" => status,
            Ok(_) => return finish(Err(unsupported())),
            Err(error) => return finish(Err(error)),
        };
        let Some(view) = weak_view.load() else {
            return finish(Err(engine("web view closed")));
        };
        capture(&view, None, move |result| {
            let png = match result {
                Ok(png) => png,
                Err(error) => return finish(Err(error)),
            };
            let Some(view) = weak_view.load() else {
                return finish(Err(engine("web view closed")));
            };
            evaluate(&view, "full", "0".into(), move |result| {
                finish(result.and_then(|current| {
                    if current == document {
                        Ok(png)
                    } else {
                        Err(engine("page changed during screenshot; retry"))
                    }
                }));
            });
        });
    });
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum ElementBox {
    Ok { rect: [f64; 4] },
    Stale,
    Hidden,
    Unsupported,
}

fn element_screenshot(
    view: &WKWebView,
    reference: String,
    finish: impl FnOnce(Result<Vec<u8>>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let weak_view = Weak::new(view);
    evaluate(view, "element", number.to_string(), move |result| {
        let document_box = result.and_then(|json| parse(&json));
        let [x, y, width, height] = match document_box {
            Ok(ElementBox::Ok { rect }) => rect,
            Ok(ElementBox::Stale) if previously_issued => {
                return finish(Err(EngineError::StaleRef(reference)));
            }
            Ok(ElementBox::Stale) => return finish(Err(EngineError::UnknownRef(reference))),
            Ok(ElementBox::Hidden) => {
                return finish(Err(EngineError::NotInteractable(
                    reference,
                    "element has no visible box".into(),
                )));
            }
            Ok(ElementBox::Unsupported) => return finish(Err(unsupported())),
            Err(error) => return finish(Err(error)),
        };
        let Some(view) = weak_view.load() else {
            return finish(Err(engine("web view closed")));
        };
        // CSS viewport coordinates match WebKit snapshot coordinates at unit
        // page zoom. Round outward to cover fractional CSS border boxes.
        // SAFETY: This view is owned by the AppKit main thread.
        if unsafe { view.pageZoom() } != 1.0 {
            return finish(Err(unsupported()));
        }
        let crop = NSRect::new(
            NSPoint::new(x.floor(), y.floor()),
            NSSize::new(
                (x + width).ceil() - x.floor(),
                (y + height).ceil() - y.floor(),
            ),
        );
        capture(&view, Some(crop), move |result| {
            let png = match result {
                Ok(png) => png,
                Err(error) => return finish(Err(error)),
            };
            let Some(view) = weak_view.load() else {
                return finish(Err(engine("web view closed")));
            };
            // The DOM lookup and native capture are separate async operations.
            // Check that neither navigation nor layout changed the target.
            evaluate(&view, "element", number.to_string(), move |result| {
                finish(result.and_then(|json| match parse(&json)? {
                    ElementBox::Ok { rect } if rect == [x, y, width, height] => Ok(png),
                    ElementBox::Stale => Err(EngineError::StaleRef(reference)),
                    _ => Err(engine("element moved during screenshot; retry")),
                }));
            });
        });
    });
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
    Click,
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
    let Some(number) = ref_number(&reference) else {
        reply(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let previously_issued = was_issued(view, number);
    let (operation, argument) = match &action {
        Action::Type(text) => ("type", serde_json::json!([number, text])),
        Action::Click => ("click", serde_json::json!([number])),
        Action::Focus => ("focus", serde_json::json!([number])),
        Action::Select => ("fill", serde_json::json!([number])),
    };
    evaluate(view, operation, argument.to_string(), move |result| {
        let result = result.and_then(|json| match parse(&json)? {
            InputResult::Ok => Ok(()),
            InputResult::Stale if previously_issued => Err(EngineError::StaleRef(reference)),
            InputResult::Stale => Err(EngineError::UnknownRef(reference)),
            InputResult::Hidden => Err(EngineError::NotInteractable(
                reference,
                "element has no visible box".into(),
            )),
            InputResult::Rejected { reason } => {
                Err(EngineError::NotInteractable(reference, reason))
            }
        });
        reply(result);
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
    // The file is one function expression; Prettier ends it with `;`.
    let function = DOM.trim_end().trim_end_matches(';');
    evaluate_script(
        view,
        &format!("({function})(\"{operation}\", {argument})"),
        finish,
    );
}

pub(super) fn evaluate_script(
    view: &WKWebView,
    script: &str,
    finish: impl FnOnce(Result<String>) + 'static,
) {
    let script = NSString::from_str(script);
    let finish = Cell::new(Some(finish));
    let callback = RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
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
    });
    // SAFETY: All calls are on the AppKit main thread and WebKit copies the
    // completion block for asynchronous delivery. The script uses the main
    // frame in the native client's isolated world, never the page's globals.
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

fn capture(view: &WKWebView, crop: Option<NSRect>, finish: impl FnOnce(Result<Vec<u8>>) + 'static) {
    let bounds = view.bounds();
    let rect = crop.unwrap_or(bounds);
    let (width, height) = (rect.size.width, rect.size.height);
    let inside = rect.origin.x >= bounds.origin.x
        && rect.origin.y >= bounds.origin.y
        && rect.origin.x + width <= bounds.origin.x + bounds.size.width
        && rect.origin.y + height <= bounds.origin.y + bounds.size.height;
    if !(width > 0.0 && height > 0.0 && inside)
        || width.max(height) > 4096.0
        || width * height > 8_388_608.0
    {
        finish(Err(unsupported()));
        return;
    }

    let finish = Cell::new(Some(finish));
    let callback = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
        let Some(finish) = finish.take() else { return };
        // SAFETY: WebKit supplies live objects for the duration of this block.
        let result = match unsafe { (image.as_ref(), error.as_ref()) } {
            (_, Some(error)) => Err(engine(error.localizedDescription().to_string())),
            (Some(image), None) => encode_png(image),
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

fn encode_png(image: &NSImage) -> Result<Vec<u8>> {
    let tiff = image
        .TIFFRepresentation()
        .ok_or_else(|| engine("WebKit image has no bitmap data"))?;
    let bitmap =
        NSBitmapImageRep::imageRepWithData(&tiff).ok_or_else(|| engine("invalid WebKit bitmap"))?;
    // SAFETY: The properties dictionary is empty and is typed to the API.
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .ok_or_else(|| engine("could not encode WebKit image as PNG"))?;
    Ok(png.to_vec())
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

fn parse<T: for<'de> Deserialize<'de>>(json: &str) -> Result<T> {
    serde_json::from_str(json)
        .map_err(|error| engine(format!("invalid WebKit page script result: {error}")))
}

fn unsupported() -> EngineError {
    EngineError::Unsupported(Capability::Screenshot)
}

pub(crate) fn engine(message: impl Into<String>) -> EngineError {
    EngineError::Engine(message.into())
}
