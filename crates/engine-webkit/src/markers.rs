//! Geometry comes from the picker content world. The badges themselves are
//! AppKit chrome, so the page cannot inspect them or intercept their input.

use std::cell::{Cell, RefCell};

use clast_browser_engine::{EngineError, MarkerPlacement, MarkerTarget, Result, from_page_json};
use objc2::rc::{Retained, Weak};
use objc2::runtime::NSObjectProtocol;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSColor, NSCompositingOperation, NSFrameRectWithWidth, NSRectFill,
    NSRectFillUsingOperation, NSStringDrawing, NSView, NSWindowOrderingMode,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::WKWebView;
use serde::Deserialize;

use crate::page;

type Badge = (String, f64, f64);
/// The visible part of the outlined element: x, y, width, height.
type Outline = [f64; 4];

#[derive(Deserialize)]
pub(super) struct Report {
    generation: u64,
    hidden: Vec<String>,
    badges: Vec<Badge>,
    #[serde(default)]
    outline: Option<Outline>,
}

type OutlineObserver = std::rc::Weak<dyn Fn([f64; 4])>;

#[derive(Default)]
struct Drawing {
    badges: Vec<Badge>,
    outline: Option<Outline>,
}

#[derive(Default)]
pub(super) struct Markers {
    pub(super) observer: RefCell<Option<OutlineObserver>>,
    generation: Cell<Option<u64>>,
    /// Notes whose element was still in the document at the last report.
    anchored: Cell<usize>,
    overlay: RefCell<Option<Retained<MarkerOverlay>>>,
}

define_class!(
    // SAFETY: NSView permits subclassing and all access is on AppKit's thread.
    #[unsafe(super(NSView))]
    #[name = "ClastNoteMarkerOverlay"]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Drawing>]
    struct MarkerOverlay;

    unsafe impl NSObjectProtocol for MarkerOverlay {}

    impl MarkerOverlay {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _: NSPoint) -> Option<Retained<NSView>> {
            None
        }

        #[unsafe(method(drawRect:))]
        fn draw(&self, _: NSRect) {
            let bounds = self.bounds();
            let drawing = self.ivars().borrow();
            if let Some([x, y, width, height]) = drawing.outline {
                // The picker's highlight colors (picker.js), drawn as chrome.
                let rect = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
                let blue = NSColor::colorWithSRGBRed_green_blue_alpha(0.102, 0.451, 0.910, 1.0);
                blue.colorWithAlphaComponent(0.18).setFill();
                NSRectFillUsingOperation(rect, NSCompositingOperation::SourceOver);
                blue.setFill();
                NSFrameRectWithWidth(rect, 2.0);
            }
            for (note, x, y) in &drawing.badges {
                let text = NSString::from_str(note);
                // SAFETY: Measures with the same default attributes the draw uses.
                let text_width = unsafe { text.sizeWithAttributes(None) }.width;
                let size = NSSize::new(14.0 + text_width, 20.0);
                let x = (*x - 4.0).clamp(0.0, (bounds.size.width - size.width).max(0.0));
                let y = (*y - size.height).max(0.0);
                NSColor::systemOrangeColor().setFill();
                NSRectFill(NSRect::new(NSPoint::new(x, y), size));
                // SAFETY: AppKit has installed the drawing context for drawRect.
                unsafe {
                    text.drawAtPoint_withAttributes(NSPoint::new(x + 7.0, y + 2.0), None);
                }
            }
        }
    }
);

impl Markers {
    pub(super) fn clear(&self) {
        self.generation.set(None);
        if let Some(overlay) = self.overlay.borrow_mut().take() {
            overlay.removeFromSuperview();
        }
    }

    /// Removes the badges of a replacement that failed after it took over,
    /// unless a newer set has replaced it since.
    pub(super) fn discard(&self, generation: u64) {
        if self.generation.get() == Some(generation) {
            self.clear();
        }
    }

    /// `finish` receives the generation the replacement took over, if any.
    pub(super) fn replace(
        &self,
        view: &WKWebView,
        markers: &[MarkerTarget],
        finish: impl FnOnce(&WKWebView, Option<u64>, Result<Report>) + 'static,
    ) {
        let generation = match page::reserve_refs(1) {
            Ok(generation) => generation,
            Err(e) => return finish(view, None, Err(e)),
        };
        let targets: Vec<_> = markers
            .iter()
            .filter_map(|marker| {
                let reference = marker.r#ref.strip_prefix('e')?.parse::<u64>().ok()?;
                Some((&marker.note, reference, marker.outline, marker.reveal))
            })
            .collect();
        let argument = serde_json::json!([generation, targets]).to_string();
        self.generation.set(Some(generation));
        let weak_view = Weak::new(view);
        page::evaluate(view, "markers", argument, move |result| {
            if let Some(view) = weak_view.load() {
                let result = result.and_then(|json| {
                    from_page_json(&json).map_err(|e| EngineError::Engine(e.to_string()))
                });
                finish(&view, Some(generation), result);
            }
        });
    }

    /// Applies a report the page sent on its own. Returns whether an anchor
    /// left the document since the last report: the page drops it for good,
    /// so only a new marker set can tell whether its note is missing.
    pub(super) fn update(&self, view: &WKWebView, json: &str) -> bool {
        let before = self.anchored.get();
        from_page_json(json)
            .ok()
            .and_then(|report| self.apply(view, report).ok())
            .is_some_and(|_| self.anchored.get() < before)
    }

    pub(super) fn apply(&self, view: &WKWebView, report: Report) -> Result<MarkerPlacement> {
        if self.generation.get() != Some(report.generation) {
            return Err(EngineError::StaleRevision(
                "the marker set was replaced".into(),
            ));
        }
        self.anchored.set(report.badges.len() + report.hidden.len());
        if let Some(rect) = report.outline
            && let Some(observer) = self
                .observer
                .borrow()
                .as_ref()
                .and_then(std::rc::Weak::upgrade)
        {
            observer(rect);
        }
        let drawn = report
            .badges
            .iter()
            .map(|(note, ..)| note.clone())
            .collect();
        let mut overlay = self.overlay.borrow_mut();
        if report.badges.is_empty() && report.outline.is_none() {
            if let Some(overlay) = overlay.take() {
                overlay.removeFromSuperview();
            }
        } else {
            let overlay = overlay.get_or_insert_with(|| {
                let this = MarkerOverlay::alloc(view.mtm()).set_ivars(RefCell::default());
                // SAFETY: this NSView was allocated on the main thread.
                let overlay: Retained<MarkerOverlay> =
                    unsafe { msg_send![super(this), initWithFrame: view.bounds()] };
                overlay.setAutoresizingMask(
                    NSAutoresizingMaskOptions::ViewWidthSizable
                        | NSAutoresizingMaskOptions::ViewHeightSizable,
                );
                view.addSubview_positioned_relativeTo(&overlay, NSWindowOrderingMode::Above, None);
                overlay
            });
            *overlay.ivars().borrow_mut() = Drawing {
                badges: report.badges,
                outline: report.outline,
            };
            overlay.setNeedsDisplay(true);
        }
        Ok(MarkerPlacement {
            drawn,
            hidden: report.hidden,
        })
    }
}
