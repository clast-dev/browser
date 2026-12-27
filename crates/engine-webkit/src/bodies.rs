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
use std::rc::Rc;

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
    /// The tab's committed documents when the request was found. The bytes
    /// WebKit holds are the current document's only while it is unchanged.
    pub(super) revision: u64,
}

pub(super) fn unavailable(request: &str, why: &str) -> EngineError {
    EngineError::Engine(format!("body of {request} is not available: {why}"))
}

pub(super) fn read(
    view: &WKWebView,
    target: Target,
    revision: Rc<Cell<u64>>,
    passwords: Vec<String>,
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
    // The read is asynchronous, so a navigation can commit before WebKit
    // answers; the bytes are then the next document's.
    let left = move || revision.get() != target.revision;
    if left() {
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
            _ if left() => Err(unavailable(&target.request, "the tab left that document")),
            (_, Some(error)) => Err(unavailable(
                &target.request,
                &error.localizedDescription().to_string(),
            )),
            (Some(data), None) => {
                // SAFETY: the data is immutable and read before this block ends.
                let bytes = unsafe { data.as_bytes_unchecked() };
                let bytes = match target.source {
                    Source::Document => Ok(bytes.to_vec()),
                    Source::Subresource => resource(bytes, &target.url)
                        .map_err(|why| unavailable(&target.request, why)),
                };
                bytes.and_then(|bytes| {
                    body(&target.url, bytes, max_bytes, &passwords)
                        .ok_or_else(|| unavailable(&target.request, "it holds a typed password"))
                })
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

/// The response as the service gets it: text when it is text, binary
/// otherwise, and neither with a password the person typed in it. `None` for
/// binary bytes that hold one, which cannot be hidden.
fn body(url: &str, bytes: Vec<u8>, max_bytes: usize, passwords: &[String]) -> Option<ResponseBody> {
    // The control bytes that make `traffic::plain_text` in the service call
    // valid UTF-8 binary, such as silent 16-bit PCM.
    let control = |b: &u8| b.is_ascii_control() && !b"\t\n\r\x0c".contains(b);
    let url = clast_browser_engine::shown::hide(url, passwords);
    match String::from_utf8(bytes) {
        Ok(text) if !text.bytes().any(|b| control(&b)) => {
            let mut text = clast_browser_engine::shown::hide(&text, passwords);
            let truncated = text.len() > max_bytes;
            if truncated {
                let mut cut = max_bytes;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            Some(ResponseBody {
                url,
                content: BodyContent::Text(text),
                truncated,
            })
        }
        Ok(text) => binary(url, text.into_bytes(), max_bytes, passwords),
        Err(invalid) => binary(url, invalid.into_bytes(), max_bytes, passwords),
    }
}

fn binary(
    url: String,
    mut bytes: Vec<u8>,
    max_bytes: usize,
    passwords: &[String],
) -> Option<ResponseBody> {
    let holds = |password: &String| {
        !password.is_empty()
            && bytes
                .windows(password.len())
                .any(|window| window == password.as_bytes())
    };
    if passwords.iter().any(holds) {
        return None;
    }
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    Some(ResponseBody {
        url,
        content: BodyContent::Binary(bytes),
        truncated,
    })
}

/// The bytes of subresource `url` in a web archive, in its frames' archives
/// too. Not the archive's main resources: they are serialized DOMs. Frames
/// that loaded the same URL with different bytes cannot be told apart by what
/// the archive keeps, so that is not an answer.
fn resource(archive: &[u8], url: &str) -> std::result::Result<Vec<u8>, &'static str> {
    const GONE: &str = "WebKit no longer holds its bytes";
    if archive.len() > MAX_ARCHIVE {
        return Err(GONE);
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
    .map_err(|_| GONE)?;
    let mut found = Vec::new();
    find(&list, url, DEPTH, &mut found);
    let first = found.pop().ok_or(GONE)?;
    if found.iter().any(|other| *other != first) {
        return Err("frames of the document loaded that URL with different bytes");
    }
    Ok(first)
}

fn find(archive: &AnyObject, url: &str, depth: usize, found: &mut Vec<Vec<u8>>) {
    let Some(archive) = archive.downcast_ref::<NSDictionary>() else {
        return;
    };
    let list = |key: &str| -> Option<Retained<NSArray>> {
        let value = archive.objectForKey(&NSString::from_str(key))?;
        Some(value.downcast_ref::<NSArray>()?.retain())
    };
    for entry in list("WebSubresources")
        .iter()
        .flat_map(|list| list.to_vec())
    {
        let Some(entry) = entry.downcast_ref::<NSDictionary>() else {
            continue;
        };
        let text = |key: &str| entry.objectForKey(&NSString::from_str(key));
        let named = text("WebResourceURL")
            .and_then(|value| value.downcast_ref::<NSString>().map(ToString::to_string));
        if named.as_deref() == Some(url)
            && let Some(data) = text("WebResourceData")
            && let Some(data) = data.downcast_ref::<NSData>()
        {
            found.push(data.to_vec());
        }
    }
    if depth == 0 {
        return;
    }
    for frame in list("WebSubframeArchives")
        .iter()
        .flat_map(|list| list.to_vec())
    {
        find(&frame, url, depth - 1, found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(body: Option<ResponseBody>) -> String {
        match body.unwrap().content {
            BodyContent::Text(text) => text,
            BodyContent::Binary(_) => panic!("binary"),
        }
    }

    fn archive(entries: &[(&str, &str)], frames: &[&[(&str, &str)]]) -> String {
        let resources = |entries: &[(&str, &str)]| {
            entries
                .iter()
                .map(|(url, data)| {
                    let data = base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        data.as_bytes(),
                    );
                    format!(
                        "<dict><key>WebResourceURL</key><string>{url}</string>\
                         <key>WebResourceData</key><data>{data}</data></dict>"
                    )
                })
                .collect::<String>()
        };
        let frames = frames
            .iter()
            .map(|frame| {
                format!(
                    "<dict><key>WebSubresources</key><array>{}</array></dict>",
                    resources(frame)
                )
            })
            .collect::<String>();
        format!(
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
             <key>WebSubresources</key><array>{}</array>\
             <key>WebSubframeArchives</key><array>{frames}</array></dict></plist>",
            resources(entries)
        )
    }

    #[test]
    fn a_typed_password_is_hidden_from_the_text_and_the_url() {
        let passwords = ["hunter2-secret".to_owned()];
        let body = body(
            "http://a/?p=hunter2-secret",
            br#"{"echo":"hunter2-secret"}"#.to_vec(),
            1 << 10,
            &passwords,
        );
        let url = body.as_ref().unwrap().url.clone();
        assert!(!url.contains("hunter2-secret"), "{url}");
        assert!(!text(body).contains("hunter2-secret"));
        // Binary bytes cannot be hidden, so they are not returned.
        let mut bytes = b"\0\0hunter2-secret".to_vec();
        bytes.push(0);
        assert!(super::body("http://a/", bytes, 1 << 10, &passwords).is_none());
    }

    #[test]
    fn valid_utf8_with_control_bytes_is_binary() {
        // Silent 16-bit PCM is a run of NULs: valid UTF-8, not text.
        let silence = vec![0u8; 64];
        let wav = body("http://a/s.wav", silence.clone(), 1 << 10, &[]).unwrap();
        assert!(matches!(wav.content, BodyContent::Binary(ref b) if *b == silence));
        let page = body("http://a/", b"a\tb\r\n\x0c".to_vec(), 1 << 10, &[]);
        assert_eq!(text(page), "a\tb\r\n\x0c");
        let cut = body("http://a/", "héllo".as_bytes().to_vec(), 2, &[]).unwrap();
        assert!(cut.truncated && matches!(cut.content, BodyContent::Text(ref t) if t == "h"));
    }

    #[test]
    fn frames_with_different_bytes_for_one_url_are_not_an_answer() {
        let same = archive(&[("http://a/x.js", "top")], &[&[("http://a/x.js", "top")]]);
        assert_eq!(resource(same.as_bytes(), "http://a/x.js").unwrap(), b"top");
        let apart = archive(
            &[("http://a/x.js", "top")],
            &[&[("http://a/x.js", "child")]],
        );
        assert!(resource(apart.as_bytes(), "http://a/x.js").is_err());
        let child = archive(&[], &[&[("http://a/y.js", "child")]]);
        assert_eq!(
            resource(child.as_bytes(), "http://a/y.js").unwrap(),
            b"child"
        );
        assert!(resource(child.as_bytes(), "http://a/none.js").is_err());
    }
}
