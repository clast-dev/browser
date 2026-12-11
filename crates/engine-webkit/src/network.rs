//! The requests a tab made, from WebKit's private `_WKResourceLoadDelegate`
//! (`_WKResourceLoadDelegate.h`, `_WKResourceLoadInfo.h`). WebKit calls it in
//! this process, so the page can neither see nor change the record. On a
//! WebKit without it, reading the requests is unsupported.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::rc::Rc;

use clast_browser_engine::{
    BriefRequest, BriefTraffic, EngineError, NetworkRequest, Recorded, RequestDetails, RequestStep,
    Result, SentBody, Traffic, TrafficPoint,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{
    NSDate, NSDictionary, NSError, NSHTTPURLResponse, NSString, NSURL, NSURLRequest, NSURLResponse,
};
use objc2_web_kit::WKWebView;

use crate::RECORDS_KEPT;
use crate::bodies::{Source, Target, unavailable};
use crate::dialog::bounded;

/// The newest requests since the tab opened, whichever document made them.
pub(super) struct Log {
    requests: VecDeque<Entry>,
    /// The loads sent and not ended, listed or not. One the page cancelled
    /// never ends, so only the newest [`MAX_RUNNING`] are kept.
    running: BTreeSet<u64>,
    log: u32,
    recorded: u64,
    kept_bytes: usize,
    /// The tab's count of committed documents, which the navigation delegate
    /// keeps.
    revision: Rc<Cell<u64>>,
    /// The newest main-frame loads, apart from the bounded request list, so
    /// the current document stays known after its entry was dropped.
    documents: VecDeque<Document>,
}

/// A main-frame load: the one that commits as revision `commits`.
struct Document {
    commits: u64,
    number: u64,
}

const MAX_DOCUMENTS: usize = 64;
const MAX_RUNNING: usize = 10 * RECORDS_KEPT;
const MAX_DETAILS: usize = 8 << 20;
const MAX_HEADERS: usize = 8 << 10;
const MAX_SENT_BODY: usize = 64 << 10;
const MAX_INLINE_BODY: usize = 1 << 20;

type Headers = Vec<(String, String)>;

struct Entry {
    request: NetworkRequest,
    number: u64,
    /// The tab's committed documents when it was sent: a subresource belongs
    /// to the document committed then, even if a newer load was already on
    /// its way.
    revision: u64,
    main_frame: bool,
    /// Sent by the top frame, whose documents the revision counts. A child
    /// frame can change document without it.
    top_frame: bool,
    document_url: Option<String>,
    redirected: bool,
    observed_start: bool,
    /// WebKit reported its end. Kept apart from the running set, which is
    /// bounded and can forget a load that still runs.
    ended: bool,
    details: Option<Detail>,
}

#[derive(Default)]
struct Detail {
    request_headers: Headers,
    response_headers: Headers,
    body: Option<SentBody>,
    started: Option<f64>,
    response: Option<f64>,
    finished: Option<f64>,
    incomplete: bool,
}

impl Detail {
    fn size(&self) -> usize {
        let body = self.body.as_ref().and_then(|b| b.bytes.as_ref());
        self.request_headers
            .iter()
            .chain(&self.response_headers)
            .map(|(name, value)| name.len() + value.len())
            .sum::<usize>()
            + body.map_or(0, Vec::len)
    }
}

/// What a response says of itself.
struct Answer {
    status: Option<u16>,
    mime_type: Option<String>,
    headers: Headers,
    incomplete: bool,
    at: Option<f64>,
}

/// What every callback says of its load.
struct Load {
    id: u64,
    method: String,
    url: String,
    resource_type: &'static str,
    main_frame: bool,
    top_frame: bool,
    document_url: Option<String>,
    details: Detail,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            requests: VecDeque::new(),
            running: BTreeSet::new(),
            log: RandomState::new().hash_one(0) as u32,
            recorded: 0,
            kept_bytes: 0,
            revision: Rc::default(),
            documents: VecDeque::new(),
        }
    }
}

impl Log {
    fn latest(&mut self, id: u64) -> Option<&mut Entry> {
        let id = id.to_string();
        self.requests.iter_mut().rev().find(|r| r.request.id == id)
    }

    fn trim_details(&mut self) {
        for entry in &mut self.requests {
            if self.kept_bytes <= MAX_DETAILS {
                break;
            }
            if let Some(detail) = entry.details.take() {
                self.kept_bytes -= detail.size();
            }
        }
    }

    fn sent(&mut self, load: Load) {
        self.running.insert(load.id);
        if self.running.len() > MAX_RUNNING {
            self.running.pop_first();
        }
        if self.requests.len() == RECORDS_KEPT
            && let Some(details) = self.requests.pop_front().and_then(|entry| entry.details)
        {
            self.kept_bytes -= details.size();
        }
        self.recorded += 1;
        if load.main_frame {
            if self.documents.len() == MAX_DOCUMENTS {
                // Loads that never committed go first: the shown document
                // stays however many of them pile up after it.
                let shown = self.revision.get();
                let at = self.documents.iter().position(|d| d.commits != shown);
                self.documents.remove(at.unwrap_or(0));
            }
            self.documents.push_back(Document {
                commits: self.revision.get() + 1,
                number: self.recorded,
            });
        }
        self.kept_bytes += load.details.size();
        self.requests.push_back(Entry {
            request: NetworkRequest {
                id: load.id.to_string(),
                method: bounded(&load.method),
                url: bounded(&load.url),
                resource_type: load.resource_type.into(),
                status: None,
                mime_type: None,
                failure: None,
                script: None,
                messages: None,
            },
            number: self.recorded,
            revision: self.revision.get(),
            main_frame: load.main_frame,
            top_frame: load.top_frame,
            document_url: load.document_url,
            redirected: false,
            observed_start: true,
            ended: false,
            details: Some(load.details),
        });
        self.trim_details();
    }

    /// A redirect keeps the id: the hop so far ends with its status, and the
    /// next one is a new entry.
    fn redirected(&mut self, next: Load, answer: Answer) {
        let finished = answer.at;
        self.answered(next.id, answer, finished);
        self.sent(next);
        if let Some(entry) = self.requests.back_mut() {
            entry.redirected = true;
        }
    }

    fn answered(&mut self, id: u64, answer: Answer, finished: Option<f64>) {
        let Some(entry) = self.latest(id) else {
            return;
        };
        entry.request.status = answer.status;
        entry.request.mime_type = answer.mime_type.map(|mime| bounded(&mime));
        if let Some(details) = &mut entry.details {
            let before = details.size();
            details.response_headers = answer.headers;
            details.incomplete |= answer.incomplete;
            details.response = details
                .response
                .or(answer.at.filter(|_| finished.is_none()));
            details.finished = finished;
            let after = details.size();
            self.kept_bytes = self.kept_bytes - before + after;
            self.trim_details();
        }
    }

    /// The end of a load that was never sent (the disk cache had it) or whose
    /// answer was not announced (a synchronous XHR) is all WebKit reports.
    fn ended(&mut self, load: Load, answer: Option<Answer>, failure: Option<String>) {
        let id = load.id;
        let finished = load.details.started;
        if !self.running.contains(&id) {
            let main_frame = load.main_frame;
            self.sent(Load {
                details: Detail {
                    incomplete: true,
                    ..Detail::default()
                },
                ..load
            });
            if let Some(entry) = self.requests.back_mut() {
                entry.observed_start = false;
            }
            // A document seen only as it finished (from the disk cache) has
            // already committed: it is the one shown now, not the next.
            if main_frame && let Some(document) = self.documents.back_mut() {
                document.commits = self.revision.get();
            }
        }
        self.running.remove(&id);
        // None for one that the list dropped while it ran.
        let Some(entry) = self.latest(id) else {
            return;
        };
        entry.ended = true;
        if let Some(failure) = failure {
            entry.request.failure = Some(bounded(&failure));
        }
        if let Some(details) = &mut entry.details {
            details.finished = finished;
        }
        if let Some(answer) = answer {
            self.answered(id, answer, finished);
        }
    }

    fn point(&self, documents: u64) -> TrafficPoint {
        TrafficPoint {
            log: self.log,
            documents,
            requests: self.recorded,
            messages: 0,
        }
    }

    /// Where WebKit keeps the body of request `id`, if it keeps it at all: the
    /// current document's bytes, or a subresource of that document. A fetch,
    /// an XHR and anything from an earlier document are in neither.
    ///
    /// `revision` is the tab's committed documents now: the document is the
    /// newest main-frame load that committed as it, so a same-document change
    /// of the address does not matter and the request list's bound does not
    /// either.
    fn body_target(&self, id: &str, revision: u64) -> Result<Target> {
        let entry = self
            .requests
            .iter()
            .rev()
            .find(|entry| entry.request.id == id)
            .ok_or_else(|| EngineError::UnknownRequest(id.into()))?;
        let document = self.documents.iter().rev().find(|d| d.commits == revision);
        // A main-frame load is sent before it commits; anything else must
        // have been sent while this document was the committed one.
        let current = document.is_some_and(|document| {
            entry.number >= document.number && (entry.main_frame || entry.revision == revision)
        });
        let source = match &*entry.request.resource_type {
            _ if !current => {
                return Err(unavailable(id, "it belongs to a document that is gone"));
            }
            // WebKit keeps no bytes for a failed load; the archive could
            // answer with another request's response for the same address.
            _ if entry.request.failure.is_some() => {
                return Err(unavailable(id, "the load failed"));
            }
            // Likewise for one still loading: the archive holds only
            // finished responses, possibly another request's.
            "Script" | "Stylesheet" | "Image" | "Font" | "Media" if !entry.ended => {
                return Err(unavailable(id, "the load has not finished"));
            }
            // A child frame's document can change while the tab's revision
            // stays, and the archive then holds the new document's response
            // for the address.
            "Script" | "Stylesheet" | "Image" | "Font" | "Media" if !entry.top_frame => {
                return Err(unavailable(id, "a frame inside the page loaded it"));
            }
            "Document" if document.is_some_and(|d| d.number == entry.number) => Source::Document,
            "Script" | "Stylesheet" | "Image" | "Font" | "Media" => Source::Subresource,
            kind => {
                return Err(unavailable(
                    id,
                    &format!("WebKit does not keep the response of a {kind} load"),
                ));
            }
        };
        Ok(Target {
            request: id.into(),
            url: entry.request.url.clone(),
            source,
            revision,
        })
    }

    /// WebKit can use an id again, so only the hops that led to the newest
    /// entry with it belong to the same request.
    fn details(&self, id: &str) -> Result<RequestDetails> {
        let unknown = || EngineError::UnknownRequest(id.into());
        let mut hops = Vec::new();
        for entry in self.requests.iter().rev().filter(|e| e.request.id == id) {
            hops.push((entry, entry.details.as_ref().ok_or_else(unknown)?));
            if !entry.redirected {
                break;
            }
        }
        hops.reverse();
        let (&(first, first_detail), &(last, last_detail)) =
            hops.first().zip(hops.last()).ok_or_else(unknown)?;
        let started_at_ms = first_detail.started;
        let elapsed = |at: Option<f64>| {
            at.zip(started_at_ms)
                .map(|(at, start)| (at - start).max(0.0))
        };
        let missed_events = first.redirected || hops.iter().any(|(_, detail)| detail.incomplete);
        let steps = hops
            .iter()
            .map(|(entry, detail)| RequestStep {
                method: entry.request.method.clone(),
                url: entry.request.url.clone(),
                request_headers: detail.request_headers.clone(),
                response_headers: detail.response_headers.clone(),
                body: detail.body.clone(),
                status: entry.request.status,
            })
            .collect();
        Ok(RequestDetails {
            steps,
            resource_type: last.request.resource_type.clone(),
            mime_type: last.request.mime_type.clone(),
            failure: last.request.failure.clone(),
            script: None,
            started_at_ms,
            response_ms: elapsed(last_detail.response),
            finished_ms: elapsed(last_detail.finished),
            missed_events,
        })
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
    // SAFETY: WebKit passes its delegate a `_WKResourceLoadInfo`. Installation
    // checks these selectors on that class before registering the delegate.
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
    let top_frame = info.respondsToSelector(sel!(frame))
        && info.respondsToSelector(sel!(parentFrame))
        && unsafe {
            let frame: Option<Retained<NSObject>> = msg_send![info, frame];
            let parent: Option<Retained<NSObject>> = msg_send![info, parentFrame];
            frame.is_some() && parent.is_none()
        };
    let main_frame = kind == 3 && top_frame;
    Load {
        id,
        method: method.map_or_else(|| "GET".into(), |m| m.to_string()),
        url: address(url.as_deref()),
        resource_type: resource_type(kind),
        main_frame,
        top_frame,
        document_url: None,
        details: Detail {
            started: event_time(info),
            ..Detail::default()
        },
    }
}

fn event_time(info: &NSObject) -> Option<f64> {
    if !info.respondsToSelector(sel!(eventTimestamp)) {
        return None;
    }
    // SAFETY: _WKResourceLoadInfo's eventTimestamp is an NSDate.
    let time: Option<Retained<NSDate>> = unsafe { msg_send![info, eventTimestamp] };
    time.map(|time| time.timeIntervalSince1970() * 1000.0)
}

fn address(url: Option<&NSURL>) -> String {
    url.and_then(|url| url.absoluteString())
        .map(|url| url.to_string())
        .unwrap_or_default()
}

/// The load as `request` now asks for it: a redirect changes its address
/// and can change its method.
fn load_of(info: &NSObject, request: &NSURLRequest) -> Load {
    let mut load = Load {
        url: address(request.URL().as_deref()),
        method: request
            .HTTPMethod()
            .map_or_else(|| "GET".into(), |m| m.to_string()),
        ..load(info)
    };
    let referer = request.valueForHTTPHeaderField(&NSString::from_str("Referer"));
    let origin = request.valueForHTTPHeaderField(&NSString::from_str("Origin"));
    load.document_url = referer.or(origin).map(|value| bounded(&value.to_string()));
    let headers = request.allHTTPHeaderFields();
    let (headers, incomplete) = headers.as_deref().map_or_else(
        || (Vec::new(), false),
        |headers| {
            let (names, values) = headers.to_vecs();
            keep_headers(names.iter().zip(&values).map(|(n, v)| (&**n, &**v)))
        },
    );
    load.details.body = sent_body(request);
    load.details.request_headers = headers;
    load.details.incomplete = incomplete;
    load
}

fn keep_headers<'a>(
    headers: impl Iterator<Item = (&'a NSString, &'a NSString)>,
) -> (Headers, bool) {
    let mut kept = Vec::new();
    let mut remaining = MAX_HEADERS;
    let mut incomplete = false;
    for (name, value) in headers {
        let bytes = name.len() + value.len();
        if bytes > remaining {
            incomplete = true;
            continue;
        }
        remaining -= bytes;
        kept.push((name.to_string(), value.to_string()));
    }
    (kept, incomplete)
}

fn sent_body(request: &NSURLRequest) -> Option<SentBody> {
    let data = request.HTTPBody();
    if let Some(data) = data {
        // SAFETY: NSURLRequest supplies immutable NSData on this thread.
        let bytes = unsafe { data.as_bytes_unchecked() };
        let size = bytes.len();
        return Some(SentBody {
            bytes: (size <= MAX_INLINE_BODY).then(|| bytes[..size.min(MAX_SENT_BODY)].to_vec()),
            size: Some(size as u64),
            truncated: size > MAX_SENT_BODY,
        });
    }
    // A stream can name a file and consuming it would change the request.
    let stream: Option<Retained<NSObject>> = unsafe { msg_send![request, HTTPBodyStream] };
    let size = request
        .valueForHTTPHeaderField(&NSString::from_str("Content-Length"))
        .and_then(|length| length.to_string().parse::<u64>().ok());
    (stream.is_some() || size.is_some_and(|size| size > 0)).then_some(SentBody {
        bytes: None,
        size,
        truncated: true,
    })
}

fn answer(info: &NSObject, response: &NSURLResponse) -> Answer {
    let http = response.downcast_ref::<NSHTTPURLResponse>();
    let (headers, incomplete) = http.map_or_else(
        || (Vec::new(), false),
        |http| {
            let headers: Retained<NSDictionary> = http.allHeaderFields();
            let (names, values) = headers.to_vecs();
            keep_headers(names.iter().zip(&values).filter_map(|(name, value)| {
                Some((
                    name.downcast_ref::<NSString>()?,
                    value.downcast_ref::<NSString>()?,
                ))
            }))
        },
    );
    Answer {
        status: http.and_then(|http| u16::try_from(http.statusCode()).ok()),
        mime_type: response.MIMEType().map(|mime| mime.to_string()),
        headers,
        incomplete,
        at: event_time(info),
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
            let load = load_of(info, request);
            if load.id != 0 {
                self.ivars().borrow_mut().sent(load);
            }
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
            if next.id != 0 {
                self.ivars().borrow_mut().redirected(next, answer(info, response));
            }
        }

        #[unsafe(method(webView:resourceLoad:didReceiveResponse:))]
        fn did_receive(&self, _: &WKWebView, info: &NSObject, response: &NSURLResponse) {
            let mut log = self.ivars().borrow_mut();
            log.answered(load(info).id, answer(info, response), None);
        }

        #[unsafe(method(webView:resourceLoad:didCompleteWithError:response:))]
        fn did_complete(
            &self,
            _: &WKWebView,
            info: &NSObject,
            error: Option<&NSError>,
            response: Option<&NSURLResponse>,
        ) {
            let load = load(info);
            if load.id != 0 {
                let failure = error.map(|e| e.localizedDescription().to_string());
                self.ivars().borrow_mut().ended(load, response.map(|r| answer(info, r)), failure);
            }
        }
    }
);

impl NetworkDelegate {
    /// Records the requests of `view`, which keeps only a weak reference.
    /// `None` when this WebKit has no resource load delegate.
    pub(super) fn install(
        mtm: MainThreadMarker,
        view: &WKWebView,
        revision: Rc<Cell<u64>>,
    ) -> Option<Retained<Self>> {
        if !view.respondsToSelector(sel!(_setResourceLoadDelegate:)) {
            return None;
        }
        let info = AnyClass::get(c"_WKResourceLoadInfo")?;
        if [
            sel!(resourceLoadID),
            sel!(resourceType),
            sel!(originalURL),
            sel!(originalHTTPMethod),
        ]
        .into_iter()
        .any(|selector| info.instance_method(selector).is_none())
        {
            return None;
        }
        let log = Log {
            revision,
            ..Log::default()
        };
        let this = Self::alloc(mtm).set_ivars(RefCell::new(log));
        // SAFETY: the view responds to this setter, which takes an object
        // whose delegate methods are all optional.
        unsafe {
            let this: Retained<Self> = msg_send![super(this), init];
            let _: () = msg_send![view, _setResourceLoadDelegate: &*this];
            Some(this)
        }
    }

    pub(super) fn requests(&self) -> Vec<NetworkRequest> {
        self.ivars()
            .borrow()
            .requests
            .iter()
            .map(|entry| entry.request.clone())
            .collect()
    }

    pub(super) fn details(&self, request: &str) -> Result<RequestDetails> {
        self.ivars().borrow().details(request)
    }

    pub(super) fn body_target(&self, request: &str, revision: u64) -> Result<Target> {
        self.ivars().borrow().body_target(request, revision)
    }

    pub(super) fn point(&self, documents: u64) -> TrafficPoint {
        self.ivars().borrow().point(documents)
    }

    pub(super) fn since(&self, documents: u64, since: Option<TrafficPoint>) -> Result<Traffic> {
        let log = self.ivars().borrow();
        let now = log.point(documents);
        if since.is_some_and(|point| {
            point.log != now.log
                || point.requests > now.requests
                || point.documents > now.documents
                || point.messages != 0
        }) {
            return Err(EngineError::UnknownCursor);
        }
        let after = since.map_or(0, |point| point.requests);
        let newer = log.requests.iter().filter(|entry| entry.number > after);
        let missed_events = since.is_some() && newer.clone().any(|entry| !entry.observed_start);
        let entries = newer
            .filter(|entry| since.is_none() || entry.observed_start)
            .map(|entry| entry.request.clone())
            .collect();
        Ok(Traffic {
            recorded: Recorded {
                entries,
                missed_events,
            },
            now: Some(now),
            dropped: (now.requests - log.requests.len() as u64).saturating_sub(after),
            navigated: since.is_some_and(|point| point.documents != now.documents),
        })
    }

    pub(super) fn brief(
        &self,
        documents: u64,
        credential_header: fn(&str) -> bool,
    ) -> BriefTraffic {
        let log = self.ivars().borrow();
        let mut credential_headers = std::collections::HashMap::<_, Headers>::new();
        let entries = log
            .requests
            .iter()
            .map(|entry| {
                if let Some(details) = &entry.details {
                    for (name, value) in details
                        .request_headers
                        .iter()
                        .chain(&details.response_headers)
                    {
                        if credential_header(name) {
                            credential_headers
                                .entry(entry.request.id.clone())
                                .or_default()
                                .push((name.clone(), value.clone()));
                        }
                    }
                }
                BriefRequest {
                    request: entry.request.clone(),
                    number: entry.number,
                    document_url: entry.document_url.clone(),
                    main_frame: entry.main_frame,
                }
            })
            .collect();
        BriefTraffic {
            now: log.point(documents),
            dropped: log.recorded - log.requests.len() as u64,
            missed_events: log
                .requests
                .iter()
                .any(|entry| entry.details.as_ref().is_none_or(|d| d.incomplete)),
            entries,
            credential_headers,
        }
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
            main_frame: false,
            top_frame: true,
            document_url: None,
            details: Detail::default(),
        }
    }

    fn answer(status: u16) -> Answer {
        Answer {
            status: Some(status),
            mime_type: Some("text/html".into()),
            headers: Vec::new(),
            incomplete: false,
            at: None,
        }
    }

    #[test]
    fn requests_follow_redirects_responses_and_failures() {
        let mut log = Log::default();
        log.sent(load(1, "http://a/old"));
        log.sent(load(2, "http://b/"));
        log.redirected(load(1, "http://a/new"), answer(301));
        log.answered(1, answer(404), None);
        log.ended(load(1, "http://a/old"), Some(answer(404)), None);
        log.ended(load(2, "http://b/"), None, Some("refused".into()));
        log.answered(9, answer(200), None);
        // A synchronous XHR's answer comes only with its end.
        log.sent(load(3, "http://a/sync"));
        log.ended(load(3, "http://a/sync"), Some(answer(404)), None);
        let seen: Vec<_> = log
            .requests
            .iter()
            .map(|r| (&*r.request.url, r.request.status))
            .collect();
        assert_eq!(
            seen,
            [
                ("http://a/old", Some(301)),
                ("http://b/", None),
                ("http://a/new", Some(404)),
                ("http://a/sync", Some(404)),
            ]
        );
        assert_eq!(log.requests[1].request.failure.as_deref(), Some("refused"));
        assert_eq!(
            log.requests[2].request.mime_type.as_deref(),
            Some("text/html")
        );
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
        assert_eq!(log.requests[0].request.url, "http://a/moved");
        // One that ends after the list dropped it does not come back.
        log.ended(load(2, "http://a/slow"), Some(answer(200)), None);
        assert_eq!(log.requests[0].request.url, "http://a/moved");
        // The disk cache's are listed, also with an id that was used before.
        for id in [2 * kept, 2] {
            log.ended(load(id, "http://a/cached"), Some(answer(200)), None);
            let last = log.requests.back().unwrap();
            assert_eq!(
                (&*last.request.url, last.request.status),
                ("http://a/cached", Some(200))
            );
        }
        assert_eq!(log.requests.len(), RECORDS_KEPT);
        for id in 0..2 * MAX_RUNNING as u64 {
            log.sent(load(id, "http://a/cancelled"));
        }
        assert_eq!(log.running.len(), MAX_RUNNING);
    }

    #[test]
    fn request_details_leave_out_an_earlier_load_with_the_same_id() {
        let mut log = Log::default();
        log.sent(load(1, "http://a/earlier"));
        log.ended(load(1, "http://a/earlier"), Some(answer(200)), None);
        log.sent(load(1, "http://b/old"));
        log.redirected(load(1, "http://b/new"), answer(302));
        let details = log.details("1").unwrap();
        let urls: Vec<_> = details.steps.iter().map(|step| &*step.url).collect();
        assert_eq!(urls, ["http://b/old", "http://b/new"]);
        assert!(!details.missed_events);
    }

    #[test]
    fn request_details_keep_redirects_and_drop_old_payloads_before_rows() {
        let mut log = Log::default();
        let mut first = load(1, "http://a/");
        first.details.body = Some(SentBody {
            bytes: Some(vec![1, 2, 3]),
            size: Some(3),
            truncated: false,
        });
        log.sent(first);
        log.redirected(
            load(1, "http://a/moved"),
            Answer {
                headers: vec![("Location".into(), "/moved".into())],
                ..answer(302)
            },
        );
        log.answered(1, answer(200), None);
        let details = log.details("1").unwrap();
        assert_eq!(details.steps.len(), 2);
        assert_eq!(
            details.steps[0].body.as_ref().unwrap().bytes.as_deref(),
            Some(&[1, 2, 3][..])
        );
        assert_eq!(details.steps[0].response_headers[0].1, "/moved");
        assert_eq!(details.steps[1].status, Some(200));
        for id in 2..=(MAX_DETAILS / MAX_SENT_BODY + 2) as u64 {
            let mut large = load(id, "http://a/large");
            large.details.body = Some(SentBody {
                bytes: Some(vec![b'a'; MAX_SENT_BODY]),
                size: Some(MAX_SENT_BODY as u64),
                truncated: false,
            });
            log.sent(large);
        }
        assert!(log.kept_bytes <= MAX_DETAILS);
        assert_eq!(log.requests[0].request.id, "1");
        assert!(matches!(
            log.details("1"),
            Err(EngineError::UnknownRequest(_))
        ));
    }

    fn main_load(id: u64, url: &str, kind: &'static str, main_frame: bool) -> Load {
        Load {
            resource_type: kind,
            main_frame,
            ..load(id, url)
        }
    }

    /// A script the current page loaded to the end.
    fn finished(log: &mut Log, id: u64, url: &str) {
        log.sent(main_load(id, url, "Script", false));
        log.ended(main_load(id, url, "Script", false), None, None);
    }

    #[test]
    fn a_script_a_child_frame_loaded_has_no_body() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        let frame = |id| Load {
            top_frame: false,
            ..main_load(id, "http://a/app.js", "Script", false)
        };
        log.sent(frame(2));
        log.ended(frame(2), None, None);
        assert!(log.body_target("2", 1).is_err());
    }

    #[test]
    fn a_script_still_loading_has_no_body_even_when_its_address_loaded_elsewhere() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        finished(&mut log, 2, "http://a/app.js");
        log.sent(main_load(3, "http://a/app.js", "Script", false));
        assert!(log.body_target("2", 1).is_ok());
        assert!(log.body_target("3", 1).is_err());
    }

    #[test]
    fn the_document_outlives_its_dropped_request_and_follows_commits() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        finished(&mut log, 2, "http://a/app.js");
        let script = log.body_target("2", 1).unwrap();
        assert!(matches!(script.source, Source::Subresource));
        assert_eq!(script.revision, 1);
        // The bounded list drops the document's own entry.
        for id in 3..3 + RECORDS_KEPT as u64 {
            log.sent(main_load(id, "http://a/x", "Image", false));
        }
        assert!(log.requests.iter().all(|entry| !entry.main_frame));
        finished(&mut log, 2000, "http://a/late.js");
        assert!(log.body_target("2000", 1).is_ok());
        // A later commit makes it another document.
        log.sent(main_load(3000, "http://a/next", "Document", true));
        log.revision.set(2);
        finished(&mut log, 3001, "http://a/next.js");
        assert!(log.body_target("2000", 2).is_err());
        assert!(matches!(
            log.body_target("3000", 2).unwrap().source,
            Source::Document
        ));
        assert!(log.body_target("3001", 2).is_ok());
    }

    #[test]
    fn a_request_the_old_page_sent_during_a_navigation_stays_with_it() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        log.sent(main_load(2, "http://b/", "Document", true));
        // The old page still loads while the new one is provisional.
        finished(&mut log, 3, "http://a/late.js");
        log.revision.set(2);
        finished(&mut log, 4, "http://b/app.js");
        assert!(log.body_target("3", 2).is_err());
        assert!(log.body_target("4", 2).is_ok());
    }

    #[test]
    fn a_failed_load_has_no_body_even_when_its_address_loaded_elsewhere() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        log.ended(main_load(2, "http://a/app.js", "Script", false), None, None);
        log.sent(main_load(3, "http://a/app.js", "Script", false));
        log.ended(
            main_load(3, "http://a/app.js", "Script", false),
            None,
            Some("refused".into()),
        );
        assert!(log.body_target("2", 1).is_ok());
        assert!(log.body_target("3", 1).is_err());
    }

    #[test]
    fn the_shown_document_outlives_navigations_that_never_commit() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        for id in 2..2 + MAX_DOCUMENTS as u64 {
            log.sent(main_load(id, "http://a/refused", "Document", true));
        }
        finished(&mut log, 500, "http://a/app.js");
        assert!(log.body_target("500", 1).is_ok());
    }

    #[test]
    fn a_document_seen_only_as_it_finished_is_the_committed_one() {
        let mut log = Log::default();
        // The disk cache reports the load only at its end, after the commit.
        log.revision.set(1);
        log.ended(main_load(1, "http://a/", "Document", true), None, None);
        finished(&mut log, 2, "http://a/app.js");
        assert!(matches!(
            log.body_target("1", 1).unwrap().source,
            Source::Document
        ));
        assert!(log.body_target("2", 1).is_ok());
    }

    #[test]
    fn a_navigation_that_never_commits_leaves_the_document_alone() {
        let mut log = Log::default();
        log.sent(main_load(1, "http://a/", "Document", true));
        log.revision.set(1);
        finished(&mut log, 2, "http://a/app.js");
        log.sent(main_load(3, "http://a/refused", "Document", true));
        assert!(log.body_target("2", 1).is_ok());
        assert!(matches!(
            log.body_target("1", 1).unwrap().source,
            Source::Document
        ));
    }
}
