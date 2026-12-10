//! Response bodies WebKit keeps: the original bytes of the current document,
//! and the subresources (scripts, style sheets, images, fonts, media) of its
//! web archive. Both come from the private `-[WKWebView
//! _getMainResourceDataWithCompletionHandler:]` and `_getWebArchiveData...`
//! (`WKWebViewPrivate.h`). WebKit answers from the bytes its loaders hold, so
//! nothing is requested again, the page can neither see nor change them, and
//! Web Inspector is not involved. The archive's own main resource is the
//! page's live DOM, which a script can change, so it is never used. A fetch or
//! XHR response is in neither place.

use std::cell::Cell;

use block2::RcBlock;
use clast_browser_engine::{BodyContent, EngineError, ResponseBody, Result};
use objc2::Message as _;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, sel};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSObjectProtocol as _, NSPropertyListSerialization,
    NSString,
};
use objc2_web_kit::WKWebView;
use tokio::sync::oneshot;

/// The largest archive that is read. WebKit builds it in one piece.
const MAX_ARCHIVE: usize = 64 << 20;
const DEPTH: usize = 8;

/// Which copy of the response WebKit keeps.
#[derive(Clone, Copy)]
pub(super) enum Source {
    /// The current document's original bytes.
    Document,
    /// A subresource of the current document.
    Subresource,
}

pub(super) struct Target {
    pub(super) request: String,
    pub(super) url: String,
    pub(super) source: Source,
}

pub(super) fn unavailable(request: &str, why: &str) -> EngineError {
    EngineError::Engine(format!("body of {request} is not available: {why}"))
}

pub(super) fn read(
    view: &WKWebView,
    target: Target,
    max_bytes: usize,
    reply: oneshot::Sender<Result<ResponseBody>>,
) {
    let source = target.source;
    let selector = match source {
        Source::Document => sel!(_getMainResourceDataWithCompletionHandler:),
        Source::Subresource => sel!(_getWebArchiveDataWithCompletionHandler:),
    };
    if !view.respondsToSelector(selector) {
        let _ = reply.send(Err(EngineError::Unsupported(
            clast_browser_engine::Capability::Network,
        )));
        return;
    }
    if matches!(source, Source::Document) && !shows(view, &target.url) {
        let _ = reply.send(Err(unavailable(
            &target.request,
            "the tab left that document",
        )));
        return;
    }
    let reply = Cell::new(Some(reply));
    let callback = RcBlock::new(move |data: *mut NSData, error: *mut NSError| {
        let Some(reply) = reply.take() else { return };
        // SAFETY: WebKit supplies live objects for the duration of this block.
        let (data, error) = unsafe { (data.as_ref(), error.as_ref()) };
        let result = match (data, error) {
            (_, Some(error)) => Err(unavailable(
                &target.request,
                &error.localizedDescription().to_string(),
            )),
            (Some(data), None) => {
                // SAFETY: the data is immutable and read before this block ends.
                let bytes = unsafe { data.as_bytes_unchecked() };
                match target.source {
                    Source::Document => Ok(body(&target.url, bytes.to_vec(), max_bytes)),
                    Source::Subresource => resource(bytes, &target.url)
                        .map(|bytes| body(&target.url, bytes, max_bytes))
                        .ok_or_else(|| {
                            unavailable(&target.request, "WebKit no longer holds its bytes")
                        }),
                }
            }
            (None, None) => Err(unavailable(&target.request, "WebKit returned nothing")),
        };
        let _ = reply.send(result);
    });
    // SAFETY: the view responds to the selector, which takes a completion
    // block of this shape and copies it.
    unsafe {
        match source {
            Source::Document => {
                let _: () = msg_send![view, _getMainResourceDataWithCompletionHandler: &*callback];
            }
            Source::Subresource => {
                let _: () = msg_send![view, _getWebArchiveDataWithCompletionHandler: &*callback];
            }
        }
    }
}

/// Whether the view shows the document that `url` loaded, apart from a
/// fragment a same-document navigation added.
fn shows(view: &WKWebView, url: &str) -> bool {
    // SAFETY: called on the view's AppKit thread.
    let current = unsafe { view.URL() }
        .and_then(|url| url.absoluteString())
        .map(|url| url.to_string());
    let bare = |url: &str| url.split('#').next().unwrap_or_default().to_owned();
    current.is_some_and(|current| bare(&current) == bare(url))
}

fn body(url: &str, mut bytes: Vec<u8>, max_bytes: usize) -> ResponseBody {
    let truncated = bytes.len() > max_bytes;
    match String::from_utf8(bytes) {
        Ok(mut text) => {
            if truncated {
                let mut cut = max_bytes;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            ResponseBody {
                url: url.into(),
                content: BodyContent::Text(text),
                truncated,
            }
        }
        Err(invalid) => {
            bytes = invalid.into_bytes();
            bytes.truncate(max_bytes);
            ResponseBody {
                url: url.into(),
                content: BodyContent::Binary(bytes),
                truncated,
            }
        }
    }
}

/// The bytes of subresource `url` in a web archive, in its frames' archives
/// too. Not the archive's main resources: they are serialized DOMs.
fn resource(archive: &[u8], url: &str) -> Option<Vec<u8>> {
    if archive.len() > MAX_ARCHIVE {
        return None;
    }
    let data = NSData::with_bytes(archive);
    // SAFETY: a null format pointer is allowed.
    let list = unsafe {
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &data,
            objc2_foundation::NSPropertyListMutabilityOptions::Immutable,
            std::ptr::null_mut(),
        )
    }
    .ok()?;
    find(&list, url, DEPTH)
}

fn find(archive: &AnyObject, url: &str, depth: usize) -> Option<Vec<u8>> {
    let archive = archive.downcast_ref::<NSDictionary>()?;
    let list = |key: &str| -> Option<Retained<NSArray>> {
        let value = archive.objectForKey(&NSString::from_str(key))?;
        Some(value.downcast_ref::<NSArray>()?.retain())
    };
    for entry in list("WebSubresources")?.to_vec() {
        let Some(entry) = entry.downcast_ref::<NSDictionary>() else {
            continue;
        };
        let text = |key: &str| entry.objectForKey(&NSString::from_str(key));
        let named = text("WebResourceURL")
            .and_then(|value| value.downcast_ref::<NSString>().map(ToString::to_string));
        if named.as_deref() == Some(url) {
            let data = text("WebResourceData")?;
            return Some(data.downcast_ref::<NSData>()?.to_vec());
        }
    }
    if depth == 0 {
        return None;
    }
    list("WebSubframeArchives")?
        .to_vec()
        .iter()
        .find_map(|frame| find(frame, url, depth - 1))
}
