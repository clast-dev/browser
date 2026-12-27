//! Screenshots of what lies outside the view: a full page, or an element
//! ([`draw`]). WebKit's snapshot API stops at the view's bounds, and scrolling
//! or resizing the view would move the page a person looks at. A document that
//! overflows the view is instead drawn by WebKit as one PDF page, which leaves
//! the view alone, and turned into pixels off the AppKit thread.

use std::cell::Cell;

use block2::RcBlock;
use clast_browser_engine::{EngineError, Result};
use objc2::MainThreadOnly as _;
use objc2::rc::{Weak, autoreleasepool};
use objc2_app_kit::{NSColor, NSPDFImageRep, NSRectFill};
use objc2_foundation::{NSData, NSError, NSPoint, NSRect, NSSize};
use objc2_web_kit::{WKPDFConfiguration, WKWebView};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::page::{Image, bitmap, capture, encode, engine, evaluate, parse};

/// The longest side in points. WebKit splits a longer document into several
/// PDF pages.
const MAX_SIDE: f64 = 14_400.0;
const MAX_AREA: f64 = 33_554_432.0;
/// The largest drawing, which holds the page's images, copied out of WebKit.
const MAX_PDF: usize = 128 << 20;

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
            Ok(()) => draw(&view, None, move |pdf| {
                finish(pdf.map(|pdf| Image::Pdf(pdf, None)));
            }),
            Err(error) => finish(Err(error)),
        }
    });
}

/// The viewport is the whole document, unless it changes meanwhile.
fn fitting(view: &WKWebView, document: Document, finish: impl FnOnce(Result<Image>) + 'static) {
    let weak_view = Weak::new(view);
    capture(view, None, false, move |result| {
        let png = match result {
            Ok(png) => png.png,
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

/// What of a drawing an image shows: its size, and where the drawing's top
/// left corner goes in it.
pub(crate) type Part = (NSSize, NSPoint);

/// Draws `area` of the document, or all of it, as one PDF page.
pub(crate) fn draw(
    view: &WKWebView,
    area: Option<NSRect>,
    finish: impl FnOnce(Result<Vec<u8>>) + 'static,
) {
    let finish = Cell::new(Some(finish));
    let callback = RcBlock::new(move |data: *mut NSData, error: *mut NSError| {
        let Some(finish) = finish.take() else { return };
        // SAFETY: WebKit supplies live objects for the duration of this block.
        finish(match unsafe { (data.as_ref(), error.as_ref()) } {
            (_, Some(error)) => Err(engine(error.localizedDescription().to_string())),
            (Some(data), None) if data.len() > MAX_PDF => Err(EngineError::CannotCapture(format!(
                "the page's drawing is larger than {} MiB. Take element or viewport screenshots",
                MAX_PDF >> 20
            ))),
            (Some(data), None) => Ok(data.to_vec()),
            (None, None) => Err(engine("WebKit returned no page drawing")),
        });
    });
    // SAFETY: Main-thread objects, and an owned block that WebKit copies for
    // asynchronous delivery. Without a configuration it draws the document's
    // whole bounds.
    unsafe {
        let configuration = area.map(|area| {
            let configuration = WKPDFConfiguration::new(view.mtm());
            configuration.setRect(area);
            configuration
        });
        view.createPDFWithConfiguration_completionHandler(configuration.as_deref(), &callback);
    }
}

/// The PNG of a document WebKit drew, or of a `part` of it, one pixel per
/// point. A long page takes a while, so it runs off the AppKit thread. The
/// caller waits until `by` at most: the tab's later calls wait for it.
pub(crate) async fn png(pdf: Vec<u8>, part: Option<Part>, by: Instant) -> Result<Vec<u8>> {
    let work = async {
        let permit = RASTERIZING.acquire().await.expect("never closed");
        tokio::task::spawn_blocking(move || {
            // The work goes on when its caller stops waiting.
            let _permit = permit;
            rasterize(pdf, part)
        })
        .await
        .map_err(|e| engine(format!("draw the page: {e}")))?
    };
    tokio::time::timeout_at(by, work)
        .await
        .map_err(|_| EngineError::Timeout("screenshot".into()))?
}

fn rasterize(mut pdf: Vec<u8>, part: Option<Part>) -> Result<Vec<u8>> {
    keep_colors(&mut pdf);
    autoreleasepool(|_| {
        let page = NSPDFImageRep::imageRepWithData(&NSData::with_bytes(&pdf))
            .ok_or_else(|| engine("invalid WebKit page drawing"))?;
        // The document may have grown since it was measured.
        let size = page.bounds().size;
        if page.pageCount() != 1 {
            return Err(too_large());
        }
        let whole = NSSize::new(size.width.ceil(), size.height.ceil());
        let (canvas, at) = part.unwrap_or((whole, NSPoint::ZERO));
        check_size(canvas)?;
        let mut drawn = false;
        let bitmap = bitmap(canvas, || {
            NSColor::whiteColor().set();
            NSRectFill(NSRect::new(NSPoint::ZERO, canvas));
            let origin = NSPoint::new(at.x, canvas.height - size.height - at.y);
            drawn = page.drawInRect(NSRect::new(origin, size));
        })?;
        if !drawn {
            return Err(engine("could not draw the page"));
        }
        encode(&bitmap)
    })
}

/// Blanks the color space of each transparency group. WebKit puts the page in
/// one of Apple's Generic RGB, which has no saturated red, green or blue: an
/// image or a canvas in it would lose them. Without its own, a group takes the
/// bitmap's, as a snapshot of the view does.
fn keep_colors(pdf: &mut [u8]) {
    const GROUP: &[u8] = b"/Transparency";
    let mut from = 0;
    while let Some(at) = pdf[from..].windows(GROUP.len()).position(|w| w == GROUP) {
        from += at + GROUP.len();
        // `/CS 8 0 R`, wrapped anywhere.
        let mut words = pdf[from..]
            .split_inclusive(u8::is_ascii_whitespace)
            .filter(|word| !word.trim_ascii().is_empty())
            .take(4);
        let number = |word: Option<&[u8]>| {
            word.is_some_and(|word| word.trim_ascii().iter().all(u8::is_ascii_digit))
        };
        let named = words.next().is_some_and(|word| word.trim_ascii() == b"/CS")
            && number(words.next())
            && number(words.next());
        let Some(end) = words
            .next()
            .filter(|word| named && word.trim_ascii() == b"R")
        else {
            continue;
        };
        let end = end.as_ptr_range().end as usize - pdf.as_ptr() as usize;
        pdf[from..end].fill(b' ');
    }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn only_a_groups_color_space_is_blanked() {
        let mut pdf = b"/S /Transparency\n/CS 8 0\nR >> /CS 9 0 R /Transparency /I true".to_vec();
        keep_colors(&mut pdf);
        let blank = " ".repeat("\n/CS 8 0\nR ".len());
        let want = format!("/S /Transparency{blank}>> /CS 9 0 R /Transparency /I true");
        assert_eq!(String::from_utf8(pdf).unwrap(), want);
    }

    #[tokio::test]
    async fn a_stuck_drawing_does_not_hold_the_next_caller() {
        let _stuck = RASTERIZING.acquire().await.unwrap();
        let by = Instant::now() + Duration::from_millis(20);
        let late = png(Vec::new(), None, by).await;
        assert!(matches!(late, Err(EngineError::Timeout(_))), "{late:?}");
    }
}
