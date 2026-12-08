//! The requests a tab made, from WebKit's private `_WKResourceLoadDelegate`
//! (`_WKResourceLoadDelegate.h`, `_WKResourceLoadInfo.h`). WebKit calls it in
//! this process, so the page can neither see nor change the record. On a
//! WebKit without it, reading the requests is unsupported.

use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};

use clast_browser_engine::NetworkRequest;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{NSError, NSHTTPURLResponse, NSString, NSURL, NSURLRequest, NSURLResponse};
use objc2_web_kit::WKWebView;

use crate::RECORDS_KEPT;
use crate::dialog::bounded;

/// The newest requests since the tab opened, whichever document made them.
#[derive(Default)]
pub(super) struct Log {
    requests: VecDeque<NetworkRequest>,
    /// The loads sent and not ended, listed or not. One the page cancelled
    /// never ends, so only the newest [`MAX_RUNNING`] are kept.
    running: BTreeSet<u64>,
}

const MAX_RUNNING: usize = 10 * RECORDS_KEPT;

/// What a response says of itself.
struct Answer {
    status: Option<u16>,
    mime_type: Option<String>,
}

/// What every callback says of its load.
struct Load {
    id: u64,
    method: String,
    url: String,
    resource_type: &'static str,
}

impl Log {
    fn latest(&mut self, id: u64) -> Option<&mut NetworkRequest> {
        let id = id.to_string();
        self.requests.iter_mut().rev().find(|r| r.id == id)
    }

    fn sent(&mut self, load: Load) {
        self.running.insert(load.id);
        if self.running.len() > MAX_RUNNING {
            self.running.pop_first();
        }
        if self.requests.len() == RECORDS_KEPT {
            self.requests.pop_front();
        }
        self.requests.push_back(NetworkRequest {
            id: load.id.to_string(),
            method: bounded(&load.method),
            url: bounded(&load.url),
            resource_type: load.resource_type.into(),
            status: None,
            mime_type: None,
            failure: None,
            script: None,
            messages: None,
        });
    }

    /// A redirect keeps the id: the hop so far ends with its status, and the
    /// next one is a new entry.
    fn redirected(&mut self, next: Load, answer: Answer) {
        if let Some(hop) = self.latest(next.id) {
            hop.status = answer.status;
        }
        self.sent(next);
    }

    fn answered(&mut self, id: u64, answer: Answer) {
        if let Some(request) = self.latest(id) {
            request.status = answer.status;
            request.mime_type = answer.mime_type.map(|mime| bounded(&mime));
        }
    }

    /// The end of a load that was never sent (the disk cache had it) or whose
    /// answer was not announced (a synchronous XHR) is all WebKit reports.
    fn ended(&mut self, load: Load, answer: Option<Answer>, failure: Option<String>) {
        let id = load.id;
        if !self.running.contains(&id) {
            self.sent(load);
        }
        self.running.remove(&id);
        // None for one that the list dropped while it ran.
        let Some(request) = self.latest(id) else {
            return;
        };
        if let Some(failure) = failure {
            request.failure = Some(bounded(&failure));
        } else if let (None, Some(answer)) = (request.status, answer) {
            self.answered(id, answer);
        }
    }
}

/// `_WKResourceLoadInfoResourceType`, named as Chromium names them.
fn resource_type(kind: isize) -> &'static str {
    match kind {
        0 => "Manifest",
        1 | 9 => "Ping",
        2 => "CSPViolationReport",
        3 => "Document",
        4 => "Image",
        5 => "Fetch",
        6 => "Font",
        7 => "Media",
        10 => "Script",
        11 => "Stylesheet",
        12 => "XHR",
        _ => "Other",
    }
}

/// Reads a `_WKResourceLoadInfo`.
fn load(info: &NSObject) -> Load {
    // SAFETY: WebKit passes its delegate a `_WKResourceLoadInfo`, which has
    // these properties with these types.
    let (id, kind, url, method): (
        u64,
        isize,
        Option<Retained<NSURL>>,
        Option<Retained<NSString>>,
    ) = unsafe {
        (
            msg_send![info, resourceLoadID],
            msg_send![info, resourceType],
            msg_send![info, originalURL],
            msg_send![info, originalHTTPMethod],
        )
    };
    Load {
        id,
        method: method.map_or_else(|| "GET".into(), |m| m.to_string()),
        url: address(url.as_deref()),
        resource_type: resource_type(kind),
    }
}

fn address(url: Option<&NSURL>) -> String {
    url.and_then(|url| url.absoluteString())
        .map(|url| url.to_string())
        .unwrap_or_default()
}

/// The load as `request` now asks for it: a redirect changes its address
/// and can change its method.
fn load_of(info: &NSObject, request: &NSURLRequest) -> Load {
    Load {
        url: address(request.URL().as_deref()),
        method: request
            .HTTPMethod()
            .map_or_else(|| "GET".into(), |m| m.to_string()),
        ..load(info)
    }
}

fn answer(response: &NSURLResponse) -> Answer {
    Answer {
        status: response
            .downcast_ref::<NSHTTPURLResponse>()
            .and_then(|http| u16::try_from(http.statusCode()).ok()),
        mime_type: response.MIMEType().map(|mime| mime.to_string()),
    }
}

define_class!(
    // SAFETY: NSObject permits subclassing. WebKit calls its resource load
    // delegate on the main thread, and the ivars stay there with the view.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Log>]
    pub(super) struct NetworkDelegate;

    unsafe impl NSObjectProtocol for NetworkDelegate {}

    impl NetworkDelegate {
        #[unsafe(method(webView:resourceLoad:didSendRequest:))]
        fn did_send(&self, _: &WKWebView, info: &NSObject, request: &NSURLRequest) {
            self.ivars().borrow_mut().sent(load_of(info, request));
        }

        #[unsafe(method(webView:resourceLoad:didPerformHTTPRedirection:newRequest:))]
        fn did_redirect(
            &self,
            _: &WKWebView,
            info: &NSObject,
            response: &NSURLResponse,
            request: &NSURLRequest,
        ) {
            let next = load_of(info, request);
            self.ivars().borrow_mut().redirected(next, answer(response));
        }

        #[unsafe(method(webView:resourceLoad:didReceiveResponse:))]
        fn did_receive(&self, _: &WKWebView, info: &NSObject, response: &NSURLResponse) {
            let mut log = self.ivars().borrow_mut();
            log.answered(load(info).id, answer(response));
        }

        #[unsafe(method(webView:resourceLoad:didCompleteWithError:response:))]
        fn did_complete(
            &self,
            _: &WKWebView,
            info: &NSObject,
            error: Option<&NSError>,
            response: Option<&NSURLResponse>,
        ) {
            let failure = error.map(|e| e.localizedDescription().to_string());
            let mut log = self.ivars().borrow_mut();
            log.ended(load(info), response.map(answer), failure);
        }
    }
);

impl NetworkDelegate {
    /// Records the requests of `view`, which keeps only a weak reference.
    /// `None` when this WebKit has no resource load delegate.
    pub(super) fn install(mtm: MainThreadMarker, view: &WKWebView) -> Option<Retained<Self>> {
        if !view.respondsToSelector(sel!(_setResourceLoadDelegate:)) {
            return None;
        }
        let this = Self::alloc(mtm).set_ivars(RefCell::default());
        // SAFETY: the view responds to this setter, which takes an object
        // whose delegate methods are all optional.
        unsafe {
            let this: Retained<Self> = msg_send![super(this), init];
            let _: () = msg_send![view, _setResourceLoadDelegate: &*this];
            Some(this)
        }
    }

    pub(super) fn requests(&self) -> Vec<NetworkRequest> {
        self.ivars().borrow().requests.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(id: u64, url: &str) -> Load {
        Load {
            id,
            method: "GET".into(),
            url: url.into(),
            resource_type: "Fetch",
        }
    }

    fn answer(status: u16) -> Answer {
        Answer {
            status: Some(status),
            mime_type: Some("text/html".into()),
        }
    }

    #[test]
    fn requests_follow_redirects_responses_and_failures() {
        let mut log = Log::default();
        log.sent(load(1, "http://a/old"));
        log.sent(load(2, "http://b/"));
        log.redirected(load(1, "http://a/new"), answer(301));
        log.answered(1, answer(404));
        log.ended(load(1, "http://a/old"), Some(answer(404)), None);
        log.ended(load(2, "http://b/"), None, Some("refused".into()));
        log.answered(9, answer(200));
        // A synchronous XHR's answer comes only with its end.
        log.sent(load(3, "http://a/sync"));
        log.ended(load(3, "http://a/sync"), Some(answer(404)), None);
        let seen: Vec<_> = log.requests.iter().map(|r| (&*r.url, r.status)).collect();
        assert_eq!(
            seen,
            [
                ("http://a/old", Some(301)),
                ("http://b/", None),
                ("http://a/new", Some(404)),
                ("http://a/sync", Some(404)),
            ]
        );
        assert_eq!(log.requests[1].failure.as_deref(), Some("refused"));
        assert_eq!(log.requests[2].mime_type.as_deref(), Some("text/html"));
    }

    #[test]
    fn a_cached_load_is_listed_and_the_newest_requests_stay() {
        let mut log = Log::default();
        let kept = RECORDS_KEPT as u64;
        for id in 1..=kept {
            log.sent(load(id, "http://a/"));
        }
        // A redirect puts an old id among newer ones.
        log.redirected(load(1, "http://a/moved"), answer(302));
        for id in kept + 1..2 * kept {
            log.sent(load(id, "http://a/"));
        }
        assert_eq!(log.requests[0].url, "http://a/moved");
        // One that ends after the list dropped it does not come back.
        log.ended(load(2, "http://a/slow"), Some(answer(200)), None);
        assert_eq!(log.requests[0].url, "http://a/moved");
        // The disk cache's are listed, also with an id that was used before.
        for id in [2 * kept, 2] {
            log.ended(load(id, "http://a/cached"), Some(answer(200)), None);
            let last = log.requests.back().unwrap();
            assert_eq!((&*last.url, last.status), ("http://a/cached", Some(200)));
        }
        assert_eq!(log.requests.len(), RECORDS_KEPT);
        for id in 0..2 * MAX_RUNNING as u64 {
            log.sent(load(id, "http://a/cancelled"));
        }
        assert_eq!(log.running.len(), MAX_RUNNING);
    }
}
