//! Full-page screenshots. WebKit's snapshot API stops at the view's bounds,
//! and scrolling or resizing the view would move the page a person looks at.
//! A document that overflows the view is instead drawn by WebKit as one PDF
//! page, which leaves the view alone, and turned into pixels off the AppKit
//! thread.

use std::cell::Cell;

use block2::RcBlock;
use clast_browser_engine::{EngineError, Result};
use objc2::rc::{Weak, autoreleasepool};
use objc2_app_kit::{NSColor, NSPDFImageRep, NSRectFill};
use objc2_foundation::{NSData, NSError, NSPoint, NSRect, NSSize};
use objc2_web_kit::WKWebView;
use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::page::{Image, bitmap, capture, encode, engine, evaluate, parse};

/// The longest side in points. WebKit splits a longer document into several
/// PDF pages.
const MAX_SIDE: f64 = 14_400.0;
const MAX_AREA: f64 = 33_554_432.0;

/// Held while a page turns into pixels: a bitmap at the limit takes 128 MiB,
/// so the app makes one at a time. A page WebKit still draws holds nothing,
/// so one that hangs stops no other tab.
static RASTERIZING: Semaphore = Semaphore::const_new(1);

#[derive(Deserialize)]
struct Document {
    /// Set when the whole document is in view: what identifies it and its
    /// viewport.
    fits: Option<(f64, String, f64, f64)>,
    width: f64,
    height: f64,
}

pub(crate) fn screenshot(view: &WKWebView, finish: impl FnOnce(Result<Image>) + 'static) {
    let weak_view = Weak::new(view);
    evaluate(view, "full", "0".into(), move |result| {
        let document: Document = match result.and_then(|json| parse(&json)) {
            Ok(document) => document,
            Err(error) => return finish(Err(error)),
        };
        let Some(view) = weak_view.load() else {
            return finish(Err(engine("web view closed")));
        };
        if document.fits.is_some() {
            return fitting(&view, document, finish);
        }
        // SAFETY: This callback runs on the view's AppKit thread.
        let scale = unsafe { view.pageZoom() * view.magnification() };
        let size = NSSize::new(document.width * scale, document.height * scale);
        match check_size(size) {
            Ok(()) => draw(&view, finish),
            Err(error) => finish(Err(error)),
        }
    });
}

/// The viewport is the whole document, unless it changes meanwhile.
fn fitting(view: &WKWebView, document: Document, finish: impl FnOnce(Result<Image>) + 'static) {
    let weak_view = Weak::new(view);
    capture(view, None, false, move |result| {
        let png = match result {
            Ok(png) => png,
            Err(error) => return finish(Err(error)),
        };
        let Some(view) = weak_view.load() else {
            return finish(Err(engine("web view closed")));
        };
        evaluate(&view, "full", "0".into(), move |result| {
            finish(result.and_then(|json| {
                if parse::<Document>(&json)?.fits == document.fits {
                    Ok(Image::Png(png))
                } else {
                    Err(engine("page changed during screenshot; retry"))
                }
            }));
        });
    });
}

fn draw(view: &WKWebView, finish: impl FnOnce(Result<Image>) + 'static) {
    let finish = Cell::new(Some(finish));
    let callback = RcBlock::new(move |data: *mut NSData, error: *mut NSError| {
        let Some(finish) = finish.take() else { return };
        // SAFETY: WebKit supplies live objects for the duration of this block.
        finish(match unsafe { (data.as_ref(), error.as_ref()) } {
            (_, Some(error)) => Err(engine(error.localizedDescription().to_string())),
            (Some(data), None) => Ok(Image::Pdf(data.to_vec())),
            (None, None) => Err(engine("WebKit returned no page drawing")),
        });
    });
    // SAFETY: A main-thread view, and an owned block that WebKit copies for
    // asynchronous delivery. Without a configuration it draws the document's
    // whole bounds.
    unsafe { view.createPDFWithConfiguration_completionHandler(None, &callback) };
}

/// The PNG of a document WebKit drew, one pixel per point. A long page takes
/// a while, so it runs off the AppKit thread.
pub(crate) async fn png(pdf: Vec<u8>) -> Result<Vec<u8>> {
    let permit = RASTERIZING.acquire().await.expect("never closed");
    let work = tokio::task::spawn_blocking(move || {
        // The work goes on when its caller stops waiting.
        let _permit = permit;
        rasterize(&pdf)
    });
    work.await
        .map_err(|e| engine(format!("draw the page: {e}")))?
}

fn rasterize(pdf: &[u8]) -> Result<Vec<u8>> {
    autoreleasepool(|_| {
        let page = NSPDFImageRep::imageRepWithData(&NSData::with_bytes(pdf))
            .ok_or_else(|| engine("invalid WebKit page drawing"))?;
        // The document may have grown since it was measured.
        let size = page.bounds().size;
        if page.pageCount() != 1 {
            return Err(too_large());
        }
        check_size(size)?;
        let canvas = NSSize::new(size.width.ceil(), size.height.ceil());
        let bitmap = bitmap(canvas, || {
            NSColor::whiteColor().set();
            NSRectFill(NSRect::new(NSPoint::ZERO, canvas));
            page.drawInRect(NSRect::new(
                NSPoint::new(0.0, canvas.height - size.height),
                size,
            ));
        })?;
        encode(&bitmap)
    })
}

fn check_size(size: NSSize) -> Result<()> {
    if size.width.max(size.height) > MAX_SIDE || size.width * size.height > MAX_AREA {
        return Err(too_large());
    }
    Ok(())
}

fn too_large() -> EngineError {
    EngineError::CannotCapture(format!(
        "the page is too large for one image; the limit is {MAX_SIDE} pixels a side and \
         {MAX_AREA} in all. Take element or viewport screenshots"
    ))
}
