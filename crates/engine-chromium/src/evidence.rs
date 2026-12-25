//! Per-tab console and network log, filled from CDP events by the pipe
//! reader ([`crate::cdp`]) before any later event or reply is delivered, so
//! a call that waited for an event finds what came before it in the log.
//! Both lists are bounded: the oldest entries go first, and every
//! page-controlled string is copied at most [`MAX_TEXT`] bytes long.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use clast_browser_engine::{
    BriefRequest, BriefTraffic, ConsoleMessage, Level, Message, Messages, NetworkRequest, Recorded,
    RequestDetails, RequestStep, ScriptPosition, SentBody, Traffic, TrafficPoint,
    passwords::Passwords,
};
use serde_json::{Value, json};

/// Entries kept per list and tab.
const MAX_ENTRIES: usize = 1000;
/// Longest string kept (console text, URLs), in bytes; longer ones are cut.
const MAX_TEXT: usize = 8 << 10;
/// Largest request body Chromium reports; it leaves out a larger one whole.
pub const MAX_SENT_BODY: usize = 1 << 20;
/// How much of a request body is kept.
const KEPT_SENT_BODY: usize = 64 << 10;
/// Headers kept per message.
const MAX_HEADERS: usize = 100;
/// Request details kept per tab, in bytes; the oldest go first.
const MAX_DETAILS: usize = 8 << 20;
/// How much of a WebSocket message or a server-sent event is kept.
const KEPT_MESSAGE: usize = 64 << 10;
/// Messages kept per tab, in bytes with [`MESSAGE_COST`] for each; the
/// oldest go first.
const MAX_MESSAGES: usize = 4 << 20;
const MESSAGE_COST: usize = 128;

#[derive(Default)]
pub struct Log {
    id: LogId,
    /// With the id Chromium takes an exception back by.
    console: VecDeque<(Option<i64>, ConsoleMessage)>,
    requests: VecDeque<Entry>,
    /// Documents, requests and messages seen so far.
    documents: u64,
    main_frame: Option<String>,
    started: u64,
    messages: u64,
    /// Bytes of messages kept, and the number of the newest message whose
    /// request is no longer listed.
    message_bytes: usize,
    unlisted: u64,
    /// What [`Log::requests`] leaves out, one entry per id, oldest first.
    exchanges: VecDeque<Exchange>,
    questions: VecDeque<Question>,
    /// Filled by the pipe reader ([`crate::cdp`]), which never falls behind.
    pub passwords: Held,
}

/// What the password fields of a tab held, the same for each clone.
#[derive(Clone, Default)]
pub struct Held {
    pub own: Arc<Mutex<Passwords>>,
    /// Those of the tab whose page opened this one. Shared, as a page can also
    /// send a tab it opened earlier what is typed later.
    opener: Arc<OnceLock<Arc<Mutex<Passwords>>>>,
}

impl Held {
    pub fn read(&self) -> Passwords {
        let mut held = lock(&self.own).clone();
        if let Some(opener) = self.opener.get() {
            held.restore(lock(opener).clone());
        }
        held
    }

    /// The page of the tab that held `opener` opened this one. What that one's
    /// own opener held is copied, so that a chain of them keeps no more.
    pub fn opened_by(&self, opener: &Self) {
        if let Some(earlier) = opener.opener.get() {
            let earlier = lock(earlier).clone();
            lock(&self.own).restore(earlier);
        }
        let _ = self.opener.set(opener.own.clone());
    }
}

fn lock(held: &Mutex<Passwords>) -> std::sync::MutexGuard<'_, Passwords> {
    held.lock().unwrap_or_else(|e| e.into_inner())
}

/// Random, so that no point of an earlier record, also of an earlier run of
/// the service, is taken for one of this record.
struct LogId(u32);

impl Default for LogId {
    fn default() -> Self {
        use std::hash::{BuildHasher, RandomState};
        Self(RandomState::new().hash_one(0) as u32)
    }
}

/// The failure Chromium reports for a request that was given up.
const ABORTED: &str = "net::ERR_ABORTED";

/// The failure of a request that [`Log::drop_certificate`] is about.
const DROPPED: &str = "net::ERR_ABORTED: Chromium dropped its certificate check while a page or frame loaded; load it again";

/// The failure of a request that [`Log::worker_ended`] is about.
const WORKER_ENDED: &str = "the worker ended before Chromium reported that its script ran";

/// A listed request and its number, counted from 1.
struct Entry {
    number: u64,
    request: NetworkRequest,
    stream: Option<Stream>,
    document_url: Option<String>,
    frame: Option<String>,
    /// Why its certificate check ends it ([`Log::refuse_certificate`],
    /// [`Log::drop_certificate`]).
    refused: Option<String>,
    /// The script a dedicated worker starts with. Its page hears of the answer
    /// only by the headers on the wire.
    worker: bool,
    /// Its status or failure is what became of its worker
    /// ([`Log::worker_ran`], [`Log::worker_ended`]), which may be known before
    /// Chromium's word on the answer.
    assumed: bool,
}

impl Entry {
    fn is_inline(&self) -> bool {
        let url = &self.request.url;
        url.starts_with("blob:") || url.starts_with("data:")
    }
}

/// What Chromium asked about a certificate. The browser asks, but a page's own
/// process reports what it sent: the request can be listed after the question
/// and even after its answer.
struct Question {
    event: i64,
    url: String,
    /// In seconds since the epoch, like the request's `wallTime`.
    asked: f64,
    /// The requests that wait for the answer, by number. Chromium does not
    /// say which one it asks about, but the same host answers each with the
    /// same certificate.
    waiting: Vec<u64>,
    /// Why they end, once that is known.
    ends: Option<String>,
}

/// The messages of a WebSocket or an event stream, each with its number
/// among all the tab's messages, counted from 1.
struct Stream {
    open: bool,
    kept: VecDeque<(u64, Message)>,
    total: u64,
    last: u64,
    dropped: u64,
    last_dropped: u64,
}

impl Stream {
    fn new() -> Self {
        Self {
            open: true,
            kept: VecDeque::new(),
            total: 0,
            last: 0,
            dropped: 0,
            last_dropped: 0,
        }
    }
}

impl Log {
    pub fn console(&self) -> Recorded<ConsoleMessage> {
        Recorded {
            entries: self.console.iter().map(|(_, m)| m.clone()).collect(),
            missed_events: false,
        }
    }

    pub fn now(&self) -> TrafficPoint {
        TrafficPoint {
            log: self.id.0,
            documents: self.documents,
            requests: self.started,
            messages: self.messages,
        }
    }

    /// The requests that started after `since`, and the connections from
    /// before it that had messages after it.
    pub fn traffic(&self, since: Option<TrafficPoint>) -> Traffic {
        let (requests, messages) = since.map_or((0, 0), |s| (s.requests, s.messages));
        let mut started = 0;
        let mut entries = Vec::new();
        for e in &self.requests {
            let after = e.number > requests;
            started += u64::from(after);
            if after || e.stream.as_ref().is_some_and(|s| s.last > messages) {
                entries.push(NetworkRequest {
                    messages: e.stream.as_ref().map(|s| s.total),
                    ..e.request.clone()
                });
            }
        }
        let dropped = self.started.saturating_sub(requests + started);
        Traffic {
            recorded: Recorded {
                entries,
                missed_events: false,
            },
            now: Some(self.now()),
            // A connection from before `since` can be gone as well.
            dropped: dropped.max(u64::from(self.unlisted > messages)),
            navigated: since.is_some_and(|s| s.documents != self.documents),
        }
    }

    pub fn brief_traffic(&self, credential_header: fn(&str) -> bool) -> BriefTraffic {
        let mut credential_headers = HashMap::<String, Headers>::new();
        let mut matched = HashMap::new();
        for exchange in &self.exchanges {
            let headers = exchange
                .steps
                .iter()
                .flat_map(|step| step.request_headers.iter().chain(&step.response_headers))
                .chain(exchange.wire_sent.iter().flatten())
                .chain(exchange.wire_received.iter().flatten())
                .filter(|(name, _)| {
                    *matched
                        .entry(name.as_str())
                        .or_insert_with(|| credential_header(name))
                });
            let headers: Headers = headers.cloned().collect();
            if !headers.is_empty() {
                credential_headers
                    .entry(exchange.id.clone())
                    .or_default()
                    .extend(headers);
            }
        }
        BriefTraffic {
            entries: self
                .requests
                .iter()
                .map(|entry| BriefRequest {
                    request: entry.request.clone(),
                    number: entry.number,
                    document_url: entry.document_url.clone(),
                    main_frame: entry.frame.is_some() && entry.frame == self.main_frame,
                })
                .collect(),
            credential_headers,
            now: self.now(),
            dropped: self.started.saturating_sub(self.requests.len() as u64),
            missed_events: false,
        }
    }

    /// The messages of the latest request with this id; `None` when it has
    /// no messages to read or is not listed.
    pub fn messages(&self, id: &str, since: Option<TrafficPoint>) -> Option<Messages> {
        let entry = self.requests.iter().rev().find(|e| e.request.id == id)?;
        let stream = entry.stream.as_ref()?;
        let after = since.map_or(0, |s| s.messages);
        let kept = stream.kept.iter().filter(|(number, _)| *number > after);
        Some(Messages {
            url: entry.request.url.clone(),
            entries: kept.map(|(_, m)| m.clone()).collect(),
            dropped: if stream.last_dropped > after {
                stream.dropped
            } else {
                0
            },
            open: stream.open,
            now: self.now(),
            missed_events: false,
        })
    }

    /// Lists a request. The oldest makes room, but not an open connection or
    /// a document still on its way, whose end a load waits for
    /// ([`Log::refused_document`]), as long as there is another.
    fn push_request(
        &mut self,
        request: NetworkRequest,
        stream: Option<Stream>,
        document_url: Option<String>,
        frame: Option<String>,
    ) {
        if self.requests.len() == MAX_ENTRIES {
            let open = |e: &Entry| {
                let r = &e.request;
                let on_its_way = r.status.is_none() && r.failure.is_none();
                e.stream.as_ref().is_some_and(|s| s.open)
                    || (r.resource_type == "Document" && on_its_way)
            };
            let at = self.requests.iter().position(|e| !open(e)).unwrap_or(0);
            if let Some(gone) = self.requests.remove(at).and_then(|e| e.stream) {
                self.unlisted = self.unlisted.max(gone.last);
                self.message_bytes -= gone.kept.iter().map(|(_, m)| cost(m)).sum::<usize>();
            }
        }
        self.started += 1;
        self.requests.push_back(Entry {
            number: self.started,
            request,
            stream,
            document_url,
            frame,
            refused: None,
            worker: false,
            assumed: false,
        });
    }

    fn push_message(&mut self, id: &str, message: Message) {
        self.messages += 1;
        let number = self.messages;
        let Some(entry) = self.requests.iter_mut().rev().find(|e| e.request.id == id) else {
            self.unlisted = number;
            return;
        };
        let stream = entry.stream.get_or_insert_with(Stream::new);
        self.message_bytes += cost(&message);
        stream.kept.push_back((number, message));
        stream.total += 1;
        stream.last = number;
        while self.message_bytes > MAX_MESSAGES {
            let streams = self.requests.iter_mut().filter_map(|e| e.stream.as_mut());
            let oldest = streams
                .filter(|s| !s.kept.is_empty())
                .min_by_key(|s| s.kept[0].0);
            let Some((stream, (number, gone))) =
                oldest.and_then(|s| s.kept.pop_front().map(|m| (s, m)))
            else {
                return;
            };
            stream.dropped += 1;
            stream.last_dropped = number;
            self.message_bytes -= cost(&gone);
        }
    }

    fn close_stream(&mut self, id: &str) {
        if let Some(entry) = self.latest(id)
            && let Some(stream) = &mut entry.stream
        {
            stream.open = false;
        }
    }

    /// URL of the latest request with this id, if this tab recorded it.
    pub fn url_of(&self, id: &str) -> Option<String> {
        self.requests
            .iter()
            .rev()
            .find(|e| e.request.id == id)
            .map(|e| e.request.url.clone())
    }

    /// The latest request to `url`.
    pub fn latest_to(&self, url: &str) -> Option<&NetworkRequest> {
        let mut requests = self.requests.iter().rev().map(|e| &e.request);
        requests.find(|r| r.url == url)
    }

    /// No request the tab made is missing from the list.
    pub fn has_all_requests(&self) -> bool {
        self.requests.len() < MAX_ENTRIES
    }

    /// Everything kept about the request with this id.
    pub fn details(&self, id: &str) -> Option<RequestDetails> {
        let exchange = self.exchanges.iter().rev().find(|e| e.id == id)?;
        exchange.details()
    }

    /// Adds an event to its request's details.
    fn record_exchange(&mut self, method: &str, p: &Value) {
        let Some(id) = str_at(p, "/requestId") else {
            return;
        };
        // Only a redirect continues an id that has sent a request already.
        let sent = matches!(
            method,
            "Network.requestWillBeSent" | "Network.webSocketCreated"
        );
        let starts = sent && p.get("redirectResponse").is_none();
        let at = self.exchanges.iter().rposition(|e| e.id == id);
        let at = at.filter(|&i| !(starts && !self.exchanges[i].steps.is_empty()));
        let at = match at {
            Some(at) => at,
            // Chromium may report the headers on the wire before the request.
            None if sent || method.ends_with("ExtraInfo") => {
                push_bounded(
                    &mut self.exchanges,
                    Exchange {
                        id: id.to_owned(),
                        ..Default::default()
                    },
                );
                self.exchanges.len() - 1
            }
            None => return,
        };
        self.exchanges[at].record(method, p);
        let mut kept: usize = self.exchanges.iter().map(|e| e.size).sum();
        while kept > MAX_DETAILS && self.exchanges.len() > 1 {
            kept -= self.exchanges.pop_front().map_or(0, |e| e.size);
        }
    }

    /// Notes which requests wait for the URL that Chromium asks about.
    /// Here and not where it is answered: the browser may have aborted them
    /// by then.
    fn certificate_question(&mut self, p: &Value) {
        let Some(event) = p.get("eventId").and_then(Value::as_i64) else {
            return;
        };
        let url = asked_url(p);
        let waits = |r: &NetworkRequest| r.status.is_none() && r.failure.is_none();
        let waiting = (self.requests.iter()).filter(|e| e.request.url == url && waits(&e.request));
        let waiting = waiting.map(|e| e.number).collect();
        let since_epoch = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
        let question = Question {
            event,
            url,
            asked: since_epoch.as_secs_f64(),
            waiting,
            ends: None,
        };
        push_bounded(&mut self.questions, question);
    }

    /// Adds the newest request, sent at `sent`, to the questions about its
    /// URL that came after it was sent.
    fn join_questions(&mut self, sent: f64) {
        let Some(e) = self.requests.back_mut() else {
            return;
        };
        for q in &mut self.questions {
            if q.url == e.request.url && sent <= q.asked {
                match &q.ends {
                    Some(why) => e.refused = Some(why.clone()),
                    None => q.waiting.push(e.number),
                }
            }
        }
    }

    /// Notes that `question` was answered with no: its requests end because
    /// of their certificate.
    pub fn refuse_certificate(&mut self, question: &Value, error: &str) {
        self.end_asked(question, &format!("net::{error}"));
    }

    /// Notes that Chromium dropped `question` and aborted its requests,
    /// though their certificate is accepted.
    pub fn drop_certificate(&mut self, question: &Value) {
        self.end_asked(question, DROPPED);
    }

    /// Notes that `question` was answered with yes.
    pub fn accept_certificate(&mut self, question: &Value) {
        if let Some(at) = self.open_question(question) {
            self.questions.remove(at);
        }
    }

    /// Whether a question about this request has no answer yet.
    pub fn asks_certificate(&self, id: &str) -> bool {
        let latest = self.requests.iter().rev().find(|e| e.request.id == id);
        let asks = |q: &Question, e: &Entry| q.ends.is_none() && q.waiting.contains(&e.number);
        latest.is_some_and(|e| self.questions.iter().any(|q| asks(q, e)))
    }

    fn open_question(&self, p: &Value) -> Option<usize> {
        let (event, url) = (p.get("eventId")?.as_i64()?, asked_url(p));
        let open = |q: &Question| q.ends.is_none() && q.event == event && q.url == url;
        self.questions.iter().position(open)
    }

    /// Chromium reports what a certificate ended as aborted, like a request
    /// the page gave up: `why` is the failure of those without an answer,
    /// whether the abort is recorded already or still comes.
    fn end_asked(&mut self, question: &Value, why: &str) {
        let Some(at) = self.open_question(question) else {
            return;
        };
        let question = &mut self.questions[at];
        question.ends = Some(why.to_owned());
        let mut recorded = Vec::new();
        for e in &mut self.requests {
            if !question.waiting.contains(&e.number) || e.request.status.is_some() {
                continue;
            }
            match e.request.failure.as_deref() {
                None => {}
                Some(ABORTED) => {
                    e.request.failure = Some(why.to_owned());
                    recorded.push(e.request.id.clone());
                }
                Some(_) => continue,
            }
            e.refused = Some(why.to_owned());
        }
        for x in &mut self.exchanges {
            if recorded.contains(&x.id) && x.failure.as_deref() == Some(ABORTED) {
                x.failure = Some(why.to_owned());
            }
        }
    }

    /// The certificate error that ended this request, if one did.
    pub fn refused_certificate(&self, id: &str) -> Option<&str> {
        let latest = self.requests.iter().rev().find(|e| e.request.id == id)?;
        latest.refused.as_deref()
    }

    /// The URL and certificate error of this request, if one ended it while
    /// it loaded a document for `frame` and it started after `since`.
    pub fn refused_document(
        &self,
        id: &str,
        frame: &str,
        since: TrafficPoint,
    ) -> Option<(String, String)> {
        // A redirect is listed as one more request with the same id.
        let mut hops = self.requests.iter().filter(|e| e.request.id == id);
        let first = hops.next()?;
        let last = hops.next_back().unwrap_or(first);
        let ours = first.number > since.requests
            && last.request.resource_type == "Document"
            && last.frame.as_deref() == Some(frame);
        if !ours {
            return None;
        }
        Some((last.request.url.clone(), last.refused.clone()?))
    }

    pub fn record(&mut self, method: &str, p: &Value) {
        if method == "Security.certificateError" {
            return self.certificate_question(p);
        }
        let refused = (method == "Network.loadingFailed"
            && str_at(p, "/errorText") == Some(ABORTED))
        .then(|| self.refused_certificate(str_at(p, "/requestId")?))
        .flatten();
        let named = refused.map(|error| {
            let mut p = p.clone();
            p["errorText"] = error.into();
            p
        });
        let p = named.as_ref().unwrap_or(p);
        // Data chunks and messages are the frequent ones, and say nothing
        // kept in the details.
        let frequent = matches!(
            method,
            "Network.dataReceived"
                | "Network.webSocketFrameSent"
                | "Network.webSocketFrameReceived"
                | "Network.eventSourceMessageReceived"
        );
        if method.starts_with("Network.") && !frequent {
            self.record_exchange(method, p);
        }
        match method {
            "Page.frameNavigated" if p.pointer("/frame/parentId").is_none() => {
                self.main_frame = str_at(p, "/frame/id").map(bounded);
                self.documents += 1;
                // Chromium need not report the end of a connection whose
                // document is gone.
                let streams = self.requests.iter_mut().filter_map(|e| e.stream.as_mut());
                streams.for_each(|s| s.open = false);
            }
            "Runtime.consoleAPICalled" => {
                let kind = str_at(p, "/type").unwrap_or("log");
                // Copies no more than `bounded` keeps: this runs on the pipe
                // reader, which every tab's replies wait for. The few bytes
                // past the limit, a whole character's worth, mark the cut.
                let mut text = String::new();
                let args = p.get("args").and_then(Value::as_array);
                for arg in args.into_iter().flatten() {
                    let room = (MAX_TEXT + 4).saturating_sub(text.len());
                    if room == 0 {
                        break;
                    }
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(cut(&arg_text(arg), room));
                }
                let url = str_at(p, "/stackTrace/callFrames/0/url");
                self.push_console(level(kind), &text, url);
            }
            "Runtime.exceptionThrown" => {
                let d = p.get("exceptionDetails").unwrap_or(&Value::Null);
                self.push_console(Level::Error, &thrown_text(d), str_at(d, "/url"));
                if let Some((id, _)) = self.console.back_mut() {
                    *id = d.get("exceptionId").and_then(Value::as_i64);
                }
            }
            // Something handles the rejection after all, such as the reader of
            // a page script's result, which reports it in the reply.
            "Runtime.exceptionRevoked" => {
                let id = p.get("exceptionId").and_then(Value::as_i64);
                self.console.retain(|(of, _)| of.is_none() || *of != id);
            }
            // Another process may count its exceptions from the start.
            "Runtime.executionContextsCleared" => {
                self.console.iter_mut().for_each(|(id, _)| *id = None);
            }
            "Network.requestWillBeSent" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                // A redirect reuses the id: the previous hop ends with the
                // redirect's status, the next hop is a new entry.
                if let Some(status) = p
                    .pointer("/redirectResponse/status")
                    .and_then(Value::as_f64)
                    && let Some(prev) = self.latest(id)
                {
                    prev.request.status = Some(status as u16);
                    // Only the last hop of an event stream has messages.
                    prev.stream = None;
                }
                let resource_type = bounded(str_at(p, "/type").unwrap_or("Other"));
                let stream = (resource_type == "EventSource").then(Stream::new);
                let request = NetworkRequest {
                    id: id.to_owned(),
                    method: bounded(str_at(p, "/request/method").unwrap_or("GET")),
                    url: bounded(str_at(p, "/request/url").unwrap_or_default()),
                    resource_type,
                    status: None,
                    mime_type: None,
                    failure: None,
                    script: script(p),
                    messages: None,
                };
                let headers = p.pointer("/request/headers");
                let document_url = if request.resource_type == "Document" {
                    // documentURL describes the destination on a navigation.
                    document_header(headers)
                } else {
                    str_at(p, "/documentURL")
                        .and_then(http_document)
                        .or_else(|| document_header(headers))
                };
                let worker =
                    request.resource_type == "Script" && str_at(p, "/loaderId") == Some("");
                self.push_request(
                    request,
                    stream,
                    document_url,
                    str_at(p, "/frameId").map(bounded),
                );
                if let Some(entry) = self.requests.back_mut() {
                    entry.worker = worker;
                }
                if let Some(sent) = p.get("wallTime").and_then(Value::as_f64) {
                    self.join_questions(sent);
                }
            }
            "Network.webSocketCreated" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                let request = NetworkRequest {
                    id: id.to_owned(),
                    method: "GET".into(),
                    url: bounded(str_at(p, "/url").unwrap_or_default()),
                    resource_type: "WebSocket".into(),
                    status: None,
                    mime_type: None,
                    failure: None,
                    script: script(p),
                    messages: None,
                };
                self.push_request(request, Some(Stream::new()), None, None);
            }
            "Network.webSocketWillSendHandshakeRequest" => {
                if let Some(e) = str_at(p, "/requestId").and_then(|id| self.latest(id)) {
                    e.document_url = document_header(p.pointer("/request/headers"));
                }
            }
            "Network.webSocketHandshakeResponseReceived" => {
                if let Some(e) = str_at(p, "/requestId").and_then(|id| self.latest(id)) {
                    if e.document_url.is_none() {
                        e.document_url = document_header(p.pointer("/response/requestHeaders"));
                    }
                    let status = p.pointer("/response/status").and_then(Value::as_f64);
                    e.request.status = status.map(|s| s as u16);
                }
            }
            // The reason can quote the server, so only the details have it.
            "Network.webSocketFrameError" => {
                if let Some(e) = str_at(p, "/requestId").and_then(|id| self.latest(id)) {
                    e.request.failure = Some("WebSocket error".into());
                }
            }
            "Network.webSocketClosed" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                self.close_stream(id);
                if let Some(e) = self.latest(id)
                    && e.request.status.is_none()
                    && e.request.failure.is_none()
                {
                    e.request.failure = Some("closed before it was open".into());
                }
            }
            "Network.webSocketFrameSent" | "Network.webSocketFrameReceived" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                let data = str_at(p, "/response/payloadData").unwrap_or_default();
                let (text, size) = match p.pointer("/response/opcode").and_then(Value::as_f64) {
                    Some(1.0) => (Some(cut(data, KEPT_MESSAGE).to_owned()), data.len()),
                    // Chromium gives a binary message as base64.
                    _ => (None, base64_size(data)),
                };
                let message = Message {
                    sent: method == "Network.webSocketFrameSent",
                    event: None,
                    text,
                    size: size as u64,
                };
                self.push_message(id, message);
            }
            "Network.eventSourceMessageReceived" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                let data = str_at(p, "/data").unwrap_or_default();
                let message = Message {
                    sent: false,
                    event: str_at(p, "/eventName").map(bounded),
                    text: Some(cut(data, KEPT_MESSAGE).to_owned()),
                    size: data.len() as u64,
                };
                self.push_message(id, message);
            }
            "Network.loadingFinished" => {
                if let Some(id) = str_at(p, "/requestId") {
                    self.close_stream(id);
                }
            }
            "Network.responseReceivedExtraInfo" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                let found = self.requests.iter_mut().rev().find(|e| e.request.id == id);
                let Some(e) = found else {
                    return;
                };
                if !e.worker || (e.request.status.is_some() && !e.assumed) {
                    return;
                }
                if std::mem::take(&mut e.assumed) && e.request.failure.take().is_some() {
                    let failed = self.exchanges.iter_mut().rev().find(|x| x.id == id);
                    failed.into_iter().for_each(|x| x.failure = None);
                }
                let status = &p["statusCode"];
                let header = |name: &str| {
                    let headers = p.get("headers")?.as_object()?;
                    let mut named = headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name));
                    named.next()?.1.as_str()
                };
                let redirects = matches!(status.as_u64(), Some(301..=303 | 307 | 308));
                let next = header("location").filter(|_| redirects).and_then(|to| {
                    let from = url::Url::parse(&e.request.url).ok()?;
                    // Chromium does not follow one to another origin.
                    let to = from.join(to).ok()?;
                    (to.origin() == from.origin()).then_some(to)
                });
                let mime = header("content-type").and_then(|v| v.split(';').next());
                let response = json!({
                    "status": status, "headers": p["headers"], "mimeType": mime.map(str::trim),
                });
                let id = &e.request.id;
                // The events Chromium sends for any other request.
                let (method, event) = match next {
                    Some(url) => {
                        let request = json!({ "url": url.as_str() });
                        let event = json!({
                            "requestId": id, "type": "Script", "loaderId": "",
                            "documentURL": e.document_url, "frameId": e.frame,
                            "redirectResponse": response, "request": request,
                        });
                        ("Network.requestWillBeSent", event)
                    }
                    None => {
                        let event = json!({ "requestId": id, "response": response });
                        ("Network.responseReceived", event)
                    }
                };
                self.record(method, &event);
            }
            "Network.responseReceived" => {
                let Some(e) = str_at(p, "/requestId").and_then(|id| self.latest(id)) else {
                    return;
                };
                // Answered: its certificate does not end it any more.
                e.refused = None;
                e.assumed = false;
                let r = &mut e.request;
                r.status = p
                    .pointer("/response/status")
                    .and_then(Value::as_f64)
                    .map(|s| s as u16);
                r.mime_type = str_at(p, "/response/mimeType").map(bounded);
            }
            "Network.loadingFailed" => {
                let Some(id) = str_at(p, "/requestId") else {
                    return;
                };
                self.close_stream(id);
                let reason = str_at(p, "/blockedReason")
                    .or_else(|| str_at(p, "/errorText"))
                    .unwrap_or("failed");
                if let Some(e) = self.latest(id) {
                    e.request.failure = Some(bounded(reason));
                    e.assumed = false;
                }
            }
            _ => {}
        }
    }

    /// Notes that the worker whose script this request is for has its answer.
    /// That can be an error, but a `blob:` or `data:` URL has none to give: one
    /// that cannot be read starts no worker.
    pub fn worker_started(&mut self, id: &str) {
        if self.latest(id).is_some_and(|e| e.is_inline()) {
            self.worker_ran(id);
        }
    }

    /// Notes that the worker whose script this request is for ran it, or found
    /// an error in it. Without an answer on the wire it came from the cache, a service worker, a
    /// `blob:` or a `data:` URL. Chromium takes only a script that came with a
    /// status from 200 to 299, and does not say which.
    pub fn worker_ran(&mut self, id: &str) {
        self.assume(
            "Network.responseReceived",
            json!({ "requestId": id, "response": { "status": 200 } }),
        );
    }

    /// Notes that this worker is gone. When nothing else was heard, its script
    /// failed without the network, or it closed so soon that Chromium did not
    /// get to report that it ran. The latter for a `blob:` or `data:` URL:
    /// Chromium reports one that cannot be read.
    pub fn worker_ended(&mut self, id: &str) {
        if self.latest(id).is_some_and(|e| e.is_inline()) {
            return;
        }
        self.assume(
            "Network.loadingFailed",
            json!({ "requestId": id, "errorText": WORKER_ENDED }),
        );
    }

    /// Records an event Chromium did not send, for a worker's script that has
    /// no answer. The headers on the wire may still come and correct it.
    fn assume(&mut self, method: &str, event: Value) {
        let id = str_at(&event, "/requestId").unwrap_or_default();
        let open =
            |e: &&mut Entry| e.worker && e.request.status.is_none() && e.request.failure.is_none();
        if self.latest(id).filter(open).is_none() {
            return;
        }
        self.record(method, &event);
        if let Some(e) = self.latest(id) {
            e.assumed = true;
        }
    }

    fn latest(&mut self, id: &str) -> Option<&mut Entry> {
        self.requests.iter_mut().rev().find(|e| e.request.id == id)
    }

    fn push_console(&mut self, level: Level, text: &str, url: Option<&str>) {
        let message = ConsoleMessage {
            level,
            text: bounded(text),
            url: url.filter(|u| !u.is_empty()).map(bounded),
        };
        push_bounded(&mut self.console, (None, message));
    }
}

fn http_document(value: &str) -> Option<String> {
    (value.starts_with("https://") || value.starts_with("http://")).then(|| bounded(value))
}

fn document_header(headers: Option<&Value>) -> Option<String> {
    let headers = headers?.as_object()?;
    let get = |key| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
    };
    let (_, value) = get("origin").or_else(|| get("referer"))?;
    http_document(value.as_str()?)
}

type Headers = Vec<(String, String)>;

/// A request with its redirects, which share its id.
#[derive(Default)]
struct Exchange {
    id: String,
    steps: Vec<RequestStep>,
    /// Headers as they were on the wire, cookies included. They come in step
    /// order, but before or after the steps they belong to.
    wire_sent: Vec<Headers>,
    wire_received: Vec<Headers>,
    /// Steps the network did not serve (a cache): they have no wire headers.
    off_wire: Vec<usize>,
    resource_type: String,
    mime_type: Option<String>,
    failure: Option<String>,
    script: Option<ScriptPosition>,
    wall_time: Option<f64>,
    /// Browser clock, in seconds.
    started: Option<f64>,
    responded: Option<f64>,
    finished: Option<f64>,
    /// Bytes of text and body kept.
    size: usize,
}

impl Exchange {
    fn record(&mut self, method: &str, p: &Value) {
        let time = p.get("timestamp").and_then(Value::as_f64);
        match method {
            "Network.requestWillBeSent" => {
                if let Some(response) = p.get("redirectResponse") {
                    self.response(response, p.get("redirectHasExtraInfo"));
                }
                if self.steps.is_empty() {
                    self.started = time;
                    self.wall_time = p.get("wallTime").and_then(Value::as_f64);
                    self.script = script(p);
                    let script = self.script.as_ref();
                    self.size += script.map_or(0, |s| s.url.len() + s.function.len());
                }
                self.resource_type = bounded(str_at(p, "/type").unwrap_or("Other"));
                let r = p.get("request").unwrap_or(&Value::Null);
                let step = RequestStep {
                    method: bounded(str_at(r, "/method").unwrap_or("GET")),
                    url: bounded(str_at(r, "/url").unwrap_or_default()),
                    request_headers: headers(r.get("headers")),
                    body: sent_body(r),
                    ..Default::default()
                };
                let body = step.body.as_ref().and_then(|b| b.bytes.as_ref());
                self.size += step.method.len() + step.url.len() + size_of(&step.request_headers);
                self.size += body.map_or(0, Vec::len);
                self.steps.push(step);
            }
            "Network.requestWillBeSentExtraInfo" => {
                let headers = headers(p.get("headers"));
                self.size += size_of(&headers);
                self.wire_sent.push(headers);
            }
            "Network.responseReceivedExtraInfo" => {
                let headers = headers(p.get("headers"));
                self.size += size_of(&headers);
                self.wire_received.push(headers);
            }
            "Network.responseReceived" => {
                // When the headers came; the event itself can be later than
                // the end of a short body. A cached response repeats the
                // timing of the one that filled the cache.
                let timing = |key| p.pointer("/response/timing")?.get(key)?.as_f64();
                let headers_at = timing("requestTime")
                    .zip(timing("receiveHeadersEnd"))
                    .map(|(sent, ms)| sent + ms / 1000.0)
                    .filter(|at| self.started.is_some_and(|started| *at >= started));
                self.responded = headers_at.or(time);
                if let Some(response) = p.get("response") {
                    self.mime_type = str_at(response, "/mimeType").map(bounded);
                    self.size += self.mime_type.as_ref().map_or(0, String::len);
                    self.response(response, p.get("hasExtraInfo"));
                }
            }
            // A WebSocket's handshake. Its answer names the headers that
            // were on the wire, so no others come for it.
            "Network.webSocketCreated" => {
                self.resource_type = "WebSocket".into();
                self.script = script(p);
                let step = RequestStep {
                    method: "GET".into(),
                    url: bounded(str_at(p, "/url").unwrap_or_default()),
                    ..Default::default()
                };
                let script = self.script.as_ref();
                self.size += step.url.len() + script.map_or(0, |s| s.url.len() + s.function.len());
                self.steps.push(step);
            }
            "Network.webSocketWillSendHandshakeRequest" => {
                self.started = time;
                self.wall_time = p.get("wallTime").and_then(Value::as_f64);
                self.handshake_headers(p.pointer("/request/headers"));
            }
            "Network.webSocketHandshakeResponseReceived" => {
                self.responded = time;
                if let Some(response) = p.get("response") {
                    if response.get("requestHeaders").is_some() {
                        self.handshake_headers(response.get("requestHeaders"));
                    }
                    self.response(response, Some(&Value::Bool(false)));
                }
            }
            "Network.webSocketFrameError" => {
                let reason = str_at(p, "/errorMessage").unwrap_or("failed");
                self.failure = Some(bounded(reason));
            }
            "Network.loadingFinished" | "Network.webSocketClosed" => self.finished = time,
            "Network.loadingFailed" => {
                self.finished = time;
                let reason = str_at(p, "/blockedReason").or_else(|| str_at(p, "/errorText"));
                self.failure = Some(bounded(reason.unwrap_or("failed")));
            }
            _ => {}
        }
    }

    fn handshake_headers(&mut self, sent: Option<&Value>) {
        if let Some(step) = self.steps.last_mut() {
            step.request_headers = headers(sent);
            self.size += size_of(&step.request_headers);
        }
    }

    /// The last step's response. `on_wire` is false when no wire headers
    /// come for that step.
    fn response(&mut self, response: &Value, on_wire: Option<&Value>) {
        let Some(last) = self.steps.len().checked_sub(1) else {
            return;
        };
        let step = &mut self.steps[last];
        let status = response.get("status").and_then(Value::as_f64);
        step.status = status.map(|s| s as u16);
        // While a tab has rules, a worker's script is answered twice.
        self.size -= size_of(&step.response_headers);
        step.response_headers = headers(response.get("headers"));
        self.size += size_of(&step.response_headers);
        if on_wire == Some(&Value::Bool(false)) {
            self.off_wire.push(last);
        }
    }

    fn details(&self) -> Option<RequestDetails> {
        if self.steps.is_empty() {
            return None;
        }
        let mut steps = self.steps.clone();
        let (mut sent, mut received) = (self.wire_sent.iter(), self.wire_received.iter());
        for (i, step) in steps.iter_mut().enumerate() {
            if !self.off_wire.contains(&i) {
                if let Some(headers) = sent.next() {
                    step.request_headers.clone_from(headers);
                }
                if let Some(headers) = received.next() {
                    step.response_headers.clone_from(headers);
                }
            }
            if let Some(body) = &mut step.body
                && body.size.is_none()
            {
                let length = step
                    .request_headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"));
                body.size = length.and_then(|(_, value)| value.parse().ok());
            }
        }
        let since = |at: Option<f64>| Some((at? - self.started?) * 1000.0);
        Some(RequestDetails {
            steps,
            resource_type: self.resource_type.clone(),
            mime_type: self.mime_type.clone(),
            failure: self.failure.clone(),
            script: self.script.clone(),
            started_at_ms: self.wall_time.map(|s| s * 1000.0),
            response_ms: since(match (self.responded, self.finished) {
                (Some(responded), Some(finished)) => Some(responded.min(finished)),
                (responded, _) => responded,
            }),
            finished_ms: since(self.finished),
            missed_events: false,
        })
    }
}

/// CDP's header object. It joins a repeated header's values with newlines.
fn headers(v: Option<&Value>) -> Headers {
    let all = v.and_then(Value::as_object).into_iter().flatten();
    all.filter_map(|(name, value)| Some((name, value.as_str()?)))
        .flat_map(|(name, value)| value.split('\n').map(move |v| (bounded(name), bounded(v))))
        .take(MAX_HEADERS)
        .collect()
}

fn size_of(headers: &Headers) -> usize {
    headers.iter().map(|(n, v)| n.len() + v.len()).sum()
}

/// The body of a CDP `Request`. Chromium gives no bytes of one that has a
/// file or blob in it, or is over [`MAX_SENT_BODY`].
fn sent_body(request: &Value) -> Option<SentBody> {
    let entries = request.get("postDataEntries").and_then(Value::as_array);
    let Some(entries) = entries.filter(|e| !e.is_empty()) else {
        let has_body = request.get("hasPostData") == Some(&Value::Bool(true));
        return has_body.then_some(SentBody {
            bytes: None,
            size: None,
            truncated: false,
        });
    };
    let part = |e: &Value| {
        let data = str_at(e, "/bytes")?;
        base64::engine::general_purpose::STANDARD.decode(data).ok()
    };
    // Keeps only the start, without joining the parts: this runs on the
    // pipe reader.
    let (mut kept, mut size) = (Vec::new(), 0);
    for entry in entries {
        let Some(part) = part(entry) else {
            return Some(SentBody {
                bytes: None,
                size: None,
                truncated: false,
            });
        };
        size += part.len();
        let room = KEPT_SENT_BODY - kept.len();
        kept.extend_from_slice(&part[..part.len().min(room)]);
    }
    Some(SentBody {
        truncated: kept.len() < size,
        bytes: Some(kept),
        size: Some(size as u64),
    })
}

/// The innermost script frame that started a request.
fn script(p: &Value) -> Option<ScriptPosition> {
    let frames = p.pointer("/initiator/stack/callFrames")?.as_array()?;
    let frame = frames
        .iter()
        .find(|f| str_at(f, "/url").is_some_and(|u| !u.is_empty()))?;
    let place = |key| Some(frame.get(key)?.as_u64()? as u32 + 1);
    Some(ScriptPosition {
        url: bounded(str_at(frame, "/url")?),
        function: bounded(str_at(frame, "/functionName").unwrap_or_default()),
        line: place("lineNumber")?,
        column: place("columnNumber")?,
    })
}

/// A fresh copy of at most [`MAX_TEXT`] bytes, so a huge page string never
/// stays behind as an oversized allocation.
pub(crate) fn bounded(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_owned();
    }
    format!("{} …", cut(s, MAX_TEXT))
}

/// The start of `s`, at most `max` bytes of whole characters.
pub(crate) fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// How many bytes `data` encodes.
fn base64_size(data: &str) -> usize {
    data.trim_end_matches('=').len() * 3 / 4
}

/// What a kept message counts against [`MAX_MESSAGES`].
fn cost(m: &Message) -> usize {
    let len = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    MESSAGE_COST + len(&m.text) + len(&m.event)
}

/// The URL of a certificate question, as the list of requests has it.
fn asked_url(question: &Value) -> String {
    let url = str_at(question, "/requestURL").unwrap_or_default();
    bounded(url.split('#').next().unwrap_or_default())
}

fn push_bounded<T>(list: &mut VecDeque<T>, item: T) {
    if list.len() == MAX_ENTRIES {
        list.pop_front();
    }
    list.push_back(item);
}

fn level(kind: &str) -> Level {
    match kind {
        "error" | "assert" => Level::Error,
        "warning" => Level::Warning,
        "debug" | "trace" => Level::Debug,
        _ => Level::Info,
    }
}

/// A console argument as a person reads it in devtools: strings bare,
/// other primitives as JSON, objects by their description.
fn arg_text(arg: &Value) -> Cow<'_, str> {
    match arg.get("value") {
        Some(Value::String(s)) => Cow::Borrowed(s),
        Some(v) => Cow::Owned(v.to_string()),
        None => Cow::Borrowed(
            str_at(arg, "/description")
                .or_else(|| str_at(arg, "/unserializableValue"))
                .or_else(|| str_at(arg, "/type"))
                .unwrap_or_default(),
        ),
    }
}

/// What was thrown. A string or a number has no description, and that of a
/// function is its source.
fn thrown_text(details: &Value) -> Cow<'_, str> {
    let text = str_at(details, "/text").unwrap_or("uncaught exception");
    if str_at(details, "/exception/type") == Some("function") {
        return format!("{text} function").into();
    }
    if let Some(text) = str_at(details, "/exception/description") {
        return text.into();
    }
    match details.get("exception") {
        Some(value) => format!("{text} {}", cut(&arg_text(value), MAX_TEXT)).into(),
        None => text.into(),
    }
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn question(event: i64, url: &str) -> Value {
        json!({"eventId": event, "errorType": "ERR_CERT_AUTHORITY_INVALID", "requestURL": url})
    }

    /// On a loaded machine the browser aborts a request before the answer to
    /// its question is ready.
    #[test]
    fn a_request_aborted_before_the_answer_still_names_its_certificate() {
        const URL: &str = "https://127.0.0.1:8443/";
        let mut log = Log::default();
        let sent = json!({"requestId": "1", "type": "Fetch", "request": {"url": URL}});
        log.record("Network.requestWillBeSent", &sent);
        log.record("Security.certificateError", &question(1, URL));
        let failed = json!({"requestId": "1", "errorText": "net::ERR_ABORTED"});
        log.record("Network.loadingFailed", &failed);
        log.refuse_certificate(&question(1, URL), "ERR_CERT_AUTHORITY_INVALID");
        let error = Some("net::ERR_CERT_AUTHORITY_INVALID");
        assert_eq!(log.latest_to(URL).unwrap().failure.as_deref(), error);
        assert_eq!(log.details("1").unwrap().failure.as_deref(), error);
    }

    /// Seen on a loaded machine: the page's own process says what it sent
    /// only after the browser asked, or even was answered.
    #[test]
    fn a_request_listed_after_the_question_still_names_its_certificate() {
        const URL: &str = "https://127.0.0.1:8443/";
        let now = || std::time::UNIX_EPOCH.elapsed().unwrap().as_secs_f64();
        let sent = |id: &str, at: f64| json!({"requestId": id, "type": "Fetch", "wallTime": at, "request": {"url": URL}});
        let failed = |id: &str| json!({"requestId": id, "errorText": "net::ERR_ABORTED"});
        let mut log = Log::default();
        let before = now();
        log.record("Security.certificateError", &question(1, URL));
        log.record("Network.requestWillBeSent", &sent("1", before));
        log.refuse_certificate(&question(1, URL), "ERR_CERT_AUTHORITY_INVALID");
        log.record("Network.requestWillBeSent", &sent("2", before));
        // Sent after the question: the page gives this one up.
        log.record("Network.requestWillBeSent", &sent("3", now() + 1.0));
        for id in ["1", "2", "3"] {
            log.record("Network.loadingFailed", &failed(id));
        }
        let failures = ["1", "2", "3"].map(|id| log.details(id).unwrap().failure);
        let error = Some("net::ERR_CERT_AUTHORITY_INVALID".to_owned());
        assert_eq!(failures, [error.clone(), error, Some(ABORTED.to_owned())]);
    }

    /// The abort and the word that the check was dropped come in any order.
    #[test]
    fn a_dropped_certificate_check_is_named() {
        const URL: &str = "https://localhost:8443/a";
        let failed = |id: &str| json!({"requestId": id, "errorText": "net::ERR_ABORTED"});
        let mut log = Log::default();
        let send = |log: &mut Log, id: &str, url: &str| {
            let sent = json!({"requestId": id, "type": "Fetch", "request": {"url": url}});
            log.record("Network.requestWillBeSent", &sent);
        };
        // The page gives up "0" before Chromium asks, and sends "4" after.
        send(&mut log, "0", URL);
        log.record("Network.loadingFailed", &failed("0"));
        send(&mut log, "1", URL);
        send(&mut log, "2", URL);
        send(&mut log, "3", "https://localhost/b");
        // On a connection that is open already: it is answered.
        send(&mut log, "5", URL);
        log.record("Security.certificateError", &question(1, URL));
        send(&mut log, "4", URL);
        log.record("Network.loadingFailed", &failed("1"));
        log.drop_certificate(&question(1, URL));
        let answer = json!({"requestId": "5", "response": {"status": 200}});
        log.record("Network.responseReceived", &answer);
        for id in ["2", "3", "4", "5"] {
            log.record("Network.loadingFailed", &failed(id));
        }
        for (id, failure) in [
            ("0", ABORTED),
            ("1", DROPPED),
            ("2", DROPPED),
            ("3", ABORTED),
            ("4", ABORTED),
            ("5", ABORTED),
        ] {
            let listed = log.requests.iter().find(|e| e.request.id == id).unwrap();
            assert_eq!(listed.request.failure.as_deref(), Some(failure), "{id}");
            assert_eq!(log.details(id).unwrap().failure.as_deref(), Some(failure));
        }
    }

    #[test]
    fn a_document_on_its_way_stays_listed_until_it_ends() {
        const URL: &str = "https://localhost:8443/";
        let mut log = Log::default();
        let start = log.now();
        let sent = |id: &str, kind: &str, url: &str| json!({"requestId": id, "type": kind, "frameId": "F", "request": {"url": url}});
        log.record("Network.requestWillBeSent", &sent("d", "Document", URL));
        let images = |log: &mut Log| {
            for n in 0..=MAX_ENTRIES {
                let image = sent(&format!("i{n}"), "Image", "https://localhost/i");
                log.record("Network.requestWillBeSent", &image);
            }
        };
        images(&mut log);
        log.record("Security.certificateError", &question(1, URL));
        log.refuse_certificate(&question(1, URL), "ERR_CERT_AUTHORITY_INVALID");
        assert!(log.refused_document("d", "F", start).is_some());
        let failed = json!({"requestId": "d", "errorText": "net::ERR_ABORTED"});
        log.record("Network.loadingFailed", &failed);
        images(&mut log);
        assert!(log.url_of("d").is_none(), "it makes room once it ended");
        assert_eq!(log.requests.len(), MAX_ENTRIES);
    }

    /// Chromium says only "aborted" for a certificate the engine refused.
    #[test]
    fn a_refused_certificate_is_told_from_an_abort() {
        const URL: &str = "https://localhost:8443/a";
        let mut log = Log::default();
        let start = log.now();
        for id in ["1", "2", "3"] {
            let url = if id == "3" {
                "https://localhost:8443/b"
            } else {
                URL
            };
            let sent = json!({"requestId": id, "type": "Document", "frameId": "F", "request": {"url": url}});
            log.record("Network.requestWillBeSent", &sent);
        }
        // The page gives this one up before.
        let given_up = json!({"requestId": "1", "errorText": "net::ERR_ABORTED"});
        log.record("Network.loadingFailed", &given_up);
        log.record(
            "Security.certificateError",
            &question(7, &format!("{URL}#top")),
        );
        log.refuse_certificate(
            &question(7, &format!("{URL}#top")),
            "ERR_CERT_AUTHORITY_INVALID",
        );
        for id in ["2", "3"] {
            let failed = json!({"requestId": id, "errorText": "net::ERR_ABORTED"});
            log.record("Network.loadingFailed", &failed);
        }
        let error = "net::ERR_CERT_AUTHORITY_INVALID";
        for (id, failure) in [
            ("1", "net::ERR_ABORTED"),
            ("2", error),
            ("3", "net::ERR_ABORTED"),
        ] {
            let listed = log.requests.iter().find(|e| e.request.id == id).unwrap();
            assert_eq!(listed.request.failure.as_deref(), Some(failure), "{id}");
            assert_eq!(log.details(id).unwrap().failure.as_deref(), Some(failure));
        }
        assert_eq!(
            log.refused_document("2", "F", start),
            Some((URL.into(), error.into()))
        );
        assert_eq!(log.refused_document("2", "G", start), None);
        assert_eq!(log.refused_document("3", "F", start), None);
        // A load that starts now does not end with an earlier one's refusal.
        assert_eq!(log.refused_document("2", "F", log.now()), None);
    }

    #[test]
    fn console_calls_and_exceptions_become_messages() {
        let mut log = Log::default();
        log.record(
            "Runtime.consoleAPICalled",
            &json!({
                "type": "error",
                "args": [{"type": "string", "value": "boom"}, {"type": "number", "value": 7},
                         {"type": "object", "description": "Object"}],
                "stackTrace": {"callFrames": [{"url": "http://a/x.js"}]}
            }),
        );
        log.record(
            "Runtime.exceptionThrown",
            &json!({"exceptionDetails": {"text": "Uncaught", "url": "",
                "exception": {"description": "Error: thrown\n    at x"}}}),
        );
        let c = log.console().entries;
        assert_eq!(c[0].level, Level::Error);
        assert_eq!(c[0].text, "boom 7 Object");
        assert_eq!(c[0].url.as_deref(), Some("http://a/x.js"));
        assert_eq!(c[1].text, "Error: thrown\n    at x");
        assert_eq!(c[1].url, None, "an empty url is no url");
    }

    #[test]
    fn requests_follow_redirects_responses_and_failures() {
        let mut log = Log::default();
        let sent = |id: &str, url: &str| json!({"requestId": id, "type": "Fetch", "request": {"method": "GET", "url": url}});
        log.record("Network.requestWillBeSent", &sent("1", "http://a/old"));
        let mut hop = sent("1", "http://a/new");
        hop["redirectResponse"] = json!({"status": 301});
        log.record("Network.requestWillBeSent", &hop);
        log.record(
            "Network.responseReceived",
            &json!({"requestId": "1", "response": {"status": 404, "mimeType": "text/html"}}),
        );
        log.record("Network.requestWillBeSent", &sent("2", "http://b/"));
        log.record(
            "Network.loadingFailed",
            &json!({"requestId": "2", "errorText": "net::ERR_CONNECTION_REFUSED"}),
        );
        let r = log.traffic(None).recorded.entries;
        assert_eq!(
            (r[0].url.as_str(), r[0].status),
            ("http://a/old", Some(301))
        );
        assert_eq!(
            (r[1].url.as_str(), r[1].status),
            ("http://a/new", Some(404))
        );
        assert_eq!(r[1].mime_type.as_deref(), Some("text/html"));
        assert_eq!(r[2].failure.as_deref(), Some("net::ERR_CONNECTION_REFUSED"));
        assert_eq!(log.url_of("1").as_deref(), Some("http://a/new"));
        assert_eq!(log.url_of("3"), None);
    }

    /// Chromium tells the page of a worker's script only by what was on the
    /// wire, its redirects included.
    #[test]
    fn a_workers_script_is_answered_by_its_headers_on_the_wire() {
        let mut log = Log::default();
        for (id, loader) in [("worker", ""), ("page", "loader")] {
            let request = json!({"url": "http://a/x/old.js", "headers": {}});
            let sent = json!({"requestId": id, "type": "Script", "loaderId": loader,
                "request": request});
            log.record("Network.requestWillBeSent", &sent);
            for (status, headers) in [
                (302, json!({"Location": "../new.js"})),
                (
                    304,
                    json!({"Content-Type": "text/javascript; charset=utf-8"}),
                ),
            ] {
                let wire = json!({"requestId": id, "statusCode": status, "headers": headers});
                log.record("Network.responseReceivedExtraInfo", &wire);
            }
        }
        let entries = log.traffic(None).recorded.entries;
        let listed: Vec<_> = entries.iter().map(|r| (r.url.as_str(), r.status)).collect();
        let expected = [
            ("http://a/x/old.js", Some(302)),
            ("http://a/new.js", Some(304)),
            ("http://a/x/old.js", None),
        ];
        assert_eq!(listed, expected, "others are answered by an event");
        assert_eq!(entries[1].mime_type.as_deref(), Some("text/javascript"));

        let mut log = Log::default();
        let sent = json!({"requestId": "1", "type": "Script", "loaderId": "",
            "request": {"url": "http://a/old.js", "headers": {}}});
        log.record("Network.requestWillBeSent", &sent);
        let away =
            json!({"requestId": "1", "statusCode": 302, "headers": {"location": "//b/x.js"}});
        log.record("Network.responseReceivedExtraInfo", &away);
        let entries = log.traffic(None).recorded.entries;
        assert_eq!((entries.len(), entries[0].status), (1, Some(302)));
    }

    /// What became of the worker counts only while there is no answer.
    #[test]
    fn a_workers_script_without_an_answer_goes_by_its_worker() {
        let mut log = Log::default();
        let worker = |id: &str| {
            json!({"requestId": id, "type": "Script", "loaderId": "",
                "request": {"url": "http://a/w.js", "headers": {}}})
        };
        for id in ["ran", "ended", "both", "late", "gone", "wire", "failed"] {
            log.record("Network.requestWillBeSent", &worker(id));
            log.worker_started(id);
        }
        for (id, url, started) in [
            ("blob", "blob:http://a/1", true),
            ("data", "data:,1", true),
            ("unseen", "blob:http://a/2", false),
        ] {
            let mut own = worker(id);
            own["request"]["url"] = url.into();
            log.record("Network.requestWillBeSent", &own);
            if started {
                log.worker_started(id);
            }
            log.worker_ended(id);
        }
        let wire = |id: &str| {
            json!({"requestId": id, "statusCode": 404,
                "headers": {"content-type": "text/plain"}})
        };
        log.record("Network.responseReceivedExtraInfo", &wire("wire"));
        for id in ["ran", "both", "late", "wire"] {
            log.worker_ran(id);
        }
        for id in ["ended", "both", "gone", "wire", "failed", "unknown"] {
            log.worker_ended(id);
        }
        let failed = json!({"requestId": "failed", "errorText": "net::ERR_FAILED"});
        log.record("Network.loadingFailed", &failed);
        for id in ["late", "gone", "failed"] {
            log.record("Network.responseReceivedExtraInfo", &wire(id));
        }
        let entries = log.traffic(None).recorded.entries;
        let listed = entries.iter();
        let listed: Vec<_> = listed.map(|r| (r.status, r.failure.as_deref())).collect();
        let expected = [
            (Some(200), None),
            (None, Some(WORKER_ENDED)),
            (Some(200), None),
            (Some(404), None),
            (Some(404), None),
            (Some(404), None),
            (Some(404), Some("net::ERR_FAILED")),
            (Some(200), None),
            (Some(200), None),
            (None, None),
        ];
        assert_eq!(listed, expected);
        for r in &entries {
            let details = log.details(&r.id).unwrap();
            assert_eq!(
                (details.steps[0].status, &details.failure),
                (r.status, &r.failure)
            );
        }
    }

    /// While the tab has rules, the worker's session tells of the answer too.
    #[test]
    fn a_workers_script_can_be_answered_twice() {
        let mut log = Log::default();
        let sent = json!({"requestId": "worker", "type": "Script", "loaderId": "",
            "request": {"url": "http://a/x/old.js", "headers": {}}});
        log.record("Network.requestWillBeSent", &sent);
        for (status, headers) in [
            (302, json!({"Location": "../new.js"})),
            (
                200,
                json!({"Content-Type": "text/javascript; charset=utf-8"}),
            ),
        ] {
            let wire = json!({"requestId": "worker", "statusCode": status, "headers": headers});
            log.record("Network.responseReceivedExtraInfo", &wire);
        }
        let kept = log.exchanges[0].size;
        let answer = json!({"requestId": "worker", "timestamp": 2.0, "response": {"status": 200,
            "headers": {"Content-Type": "text/javascript; charset=utf-8"}}});
        log.record("Network.responseReceived", &answer);
        assert_eq!(log.exchanges[0].size, kept);
        let details = log.details("worker").unwrap();
        let steps = details.steps.iter();
        let steps: Vec<_> = steps
            .map(|s| (s.url.as_str(), s.status, s.response_headers[0].0.as_str()))
            .collect();
        let expected = [
            ("http://a/x/old.js", Some(302), "Location"),
            ("http://a/new.js", Some(200), "Content-Type"),
        ];
        assert_eq!(steps, expected);
    }

    /// A new process can use the id of an exception from before again.
    #[test]
    fn a_rejection_handled_late_leaves_the_console() {
        let mut log = Log::default();
        let thrown = |id: i64| json!({"exceptionDetails": {"exceptionId": id, "text": "Uncaught"}});
        let revoked = json!({"exceptionId": 1});
        let count = |log: &Log| log.console().entries.len();
        log.record("Runtime.exceptionThrown", &thrown(1));
        log.record("Runtime.exceptionThrown", &thrown(2));
        log.record("Runtime.exceptionRevoked", &revoked);
        assert_eq!(count(&log), 1);
        log.record("Runtime.exceptionThrown", &thrown(1));
        log.record("Runtime.executionContextsCleared", &json!({}));
        log.record("Runtime.exceptionRevoked", &revoked);
        assert_eq!(count(&log), 2, "from before");
    }

    /// Wire headers come before or after the request they belong to, and a
    /// step served without the network has none.
    #[test]
    fn details_keep_every_redirect_step_with_its_own_headers_and_body() {
        let mut log = Log::default();
        let wire = |cookie: &str| json!({"requestId": "1", "headers": {"Cookie": cookie}});
        let body = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        log.record("Network.requestWillBeSentExtraInfo", &wire("a=1"));
        log.record(
            "Network.requestWillBeSent",
            &json!({"requestId": "1", "type": "Fetch", "timestamp": 10.0, "wallTime": 1000.5,
                "initiator": {"type": "script", "stack": {"callFrames": [
                    {"url": "", "functionName": "eval", "lineNumber": 0, "columnNumber": 0},
                    {"url": "http://a/app.js", "functionName": "save", "lineNumber": 4, "columnNumber": 1}]}},
                "request": {"method": "POST", "url": "http://a/one", "headers": {"X-A": "1"},
                    "hasPostData": true, "postDataEntries": [{"bytes": body("he")}, {"bytes": body("llo")}]}}),
        );
        for (url, on_wire) in [("http://a/two", true), ("http://a/three", false)] {
            log.record(
                "Network.requestWillBeSent",
                &json!({"requestId": "1", "type": "Fetch", "timestamp": 10.1, "initiator": {"type": "other"},
                    "redirectHasExtraInfo": on_wire,
                    "redirectResponse": {"status": 303, "headers": {"Location": url}},
                    "request": {"method": "GET", "url": url, "headers": {"X-B": "2"}}}),
            );
        }
        log.record("Network.requestWillBeSentExtraInfo", &wire("c=3"));
        log.record(
            "Network.responseReceived",
            &json!({"requestId": "1", "timestamp": 10.25, "hasExtraInfo": true,
                "response": {"status": 200, "mimeType": "text/plain", "headers": {}}}),
        );
        // Both answers on the wire come last, after the step without one.
        for cookies in ["hop=1", "x=1\ny=2"] {
            log.record(
                "Network.responseReceivedExtraInfo",
                &json!({"requestId": "1", "headers": {"Set-Cookie": cookies}}),
            );
        }
        log.record(
            "Network.loadingFinished",
            &json!({"requestId": "1", "timestamp": 10.5}),
        );

        let d = log.details("1").unwrap();
        let line = |s: &RequestStep| (s.method.clone(), s.url.clone(), s.status);
        assert_eq!(
            d.steps.iter().map(line).collect::<Vec<_>>(),
            [
                ("POST".to_owned(), "http://a/one".to_owned(), Some(303)),
                ("GET".to_owned(), "http://a/two".to_owned(), Some(303)),
                ("GET".to_owned(), "http://a/three".to_owned(), Some(200)),
            ]
        );
        let pair = |n: &str, v: &str| (n.to_owned(), v.to_owned());
        assert_eq!(d.steps[0].request_headers, [pair("Cookie", "a=1")]);
        assert_eq!(
            d.steps[1].request_headers,
            [pair("X-B", "2")],
            "not on the wire"
        );
        assert_eq!(d.steps[2].request_headers, [pair("Cookie", "c=3")]);
        let received = d.steps.iter().map(|s| s.response_headers.clone());
        assert_eq!(
            received.collect::<Vec<_>>(),
            [
                vec![pair("Set-Cookie", "hop=1")],
                vec![pair("Location", "http://a/three")],
                vec![pair("Set-Cookie", "x=1"), pair("Set-Cookie", "y=2")],
            ]
        );
        let sent = d.steps[0].body.as_ref().unwrap();
        assert_eq!(sent.bytes.as_deref(), Some(&b"hello"[..]));
        assert!(d.steps[1].body.is_none());
        let script = d.script.unwrap();
        assert_eq!((script.url.as_str(), script.line), ("http://a/app.js", 5));
        assert_eq!((d.response_ms, d.finished_ms), (Some(250.0), Some(500.0)));

        // The id again without a redirect is another request.
        log.record(
            "Network.requestWillBeSent",
            &json!({"requestId": "1", "request": {"method": "GET", "url": "http://a/new"}}),
        );
        assert_eq!(log.details("1").unwrap().steps.len(), 1);
        assert!(log.details("2").is_none());
    }

    /// The headers' own time counts, not the event's, which can come after
    /// the body. A cached response repeats the timing of an earlier one.
    #[test]
    fn the_response_time_is_between_the_start_and_the_end() {
        for (headers_at, event_at, expected) in [(10.0, 10.5, 100.0), (2.0, 10.15, 150.0)] {
            let mut log = Log::default();
            for (method, params) in [
                (
                    "Network.requestWillBeSent",
                    json!({"timestamp": 10.0, "request": {"url": "http://a/"}}),
                ),
                (
                    "Network.responseReceived",
                    json!({"timestamp": event_at, "response": {"status": 200,
                        "timing": {"requestTime": headers_at, "receiveHeadersEnd": 100.0}}}),
                ),
                ("Network.loadingFinished", json!({"timestamp": 10.2})),
            ] {
                let mut params = params;
                params["requestId"] = "1".into();
                log.record(method, &params);
            }
            let response_ms = log.details("1").unwrap().response_ms.unwrap();
            assert!((response_ms - expected).abs() < 0.01, "{response_ms}");
        }
    }

    #[test]
    fn site_brief_preserves_details_for_forty_large_posts() {
        let mut log = Log::default();
        let bytes = base64::engine::general_purpose::STANDARD.encode("x".repeat(300 << 10));
        for i in 0..40 {
            log.record(
                "Network.requestWillBeSent",
                &json!({"requestId": i.to_string(), "request": {"url": "http://a/",
                    "hasPostData": true, "postDataEntries": [{"bytes": bytes}]}}),
            );
        }
        for i in 0..40 {
            let body = log
                .details(&i.to_string())
                .unwrap()
                .steps
                .remove(0)
                .body
                .unwrap();
            assert_eq!(body.bytes.unwrap().len(), 64 << 10);
            assert!(body.truncated);
        }
    }

    #[test]
    fn bodies_are_cut_and_old_details_make_room() {
        let mut log = Log::default();
        let bytes =
            base64::engine::general_purpose::STANDARD.encode("x".repeat(KEPT_SENT_BODY + 1));
        for i in 0..=MAX_DETAILS / KEPT_SENT_BODY {
            log.record(
                "Network.requestWillBeSent",
                &json!({"requestId": i.to_string(), "request": {"url": "http://a/",
                    "hasPostData": true, "postDataEntries": [{"bytes": bytes}]}}),
            );
        }
        assert!(log.details("0").is_none() && log.url_of("0").is_some());
        let last = (MAX_DETAILS / KEPT_SENT_BODY).to_string();
        let body = log.details(&last).unwrap().steps.remove(0).body.unwrap();
        assert_eq!(body.bytes.unwrap().len(), KEPT_SENT_BODY);
        assert_eq!(body.size, Some(KEPT_SENT_BODY as u64 + 1));
        assert!(body.truncated);

        // A file or an oversized body has no bytes, only the header's size.
        log.record(
            "Network.requestWillBeSent",
            &json!({"requestId": "f", "request": {"url": "http://a/", "hasPostData": true,
                "headers": {"Content-Length": "369"}}}),
        );
        let body = log.details("f").unwrap().steps.remove(0).body.unwrap();
        assert!(body.bytes.is_none() && !body.truncated);
        assert_eq!(body.size, Some(369));
    }

    #[test]
    fn lists_keep_the_newest_entries_and_cut_long_text() {
        let mut log = Log::default();
        for i in 0..MAX_ENTRIES + 5 {
            log.push_console(Level::Info, &i.to_string(), None);
        }
        let c = log.console().entries;
        assert_eq!(c.len(), MAX_ENTRIES);
        assert_eq!(c[0].text, "5");

        let huge = "é".repeat(MAX_TEXT);
        log.push_console(Level::Info, &huge, Some(&huge));
        let last = log.console().entries.pop().unwrap();
        assert!(last.text.len() <= MAX_TEXT + " …".len() && last.text.ends_with(" …"));
        assert!(
            last.text.capacity() <= MAX_TEXT + " …".len(),
            "no oversized buffer kept"
        );
        assert_eq!(
            last.url.as_deref(),
            Some(last.text.as_str()),
            "URLs are cut too"
        );
    }

    fn request(log: &mut Log, id: &str) {
        log.record(
            "Network.requestWillBeSent",
            &json!({"requestId": id, "request": {"url": "http://a/"}}),
        );
    }

    fn socket(log: &mut Log, id: &str) {
        log.record(
            "Network.webSocketCreated",
            &json!({"requestId": id, "url": "ws://a/"}),
        );
    }

    fn message(log: &mut Log, id: &str, text: &str) {
        log.record(
            "Network.webSocketFrameReceived",
            &json!({"requestId": id, "response": {"opcode": 1, "payloadData": text}}),
        );
    }

    fn ids(traffic: &Traffic) -> Vec<&str> {
        let entries = traffic.recorded.entries.iter();
        entries.map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn a_point_lists_what_came_after_it_and_says_what_is_gone() {
        let mut log = Log::default();
        request(&mut log, "old");
        socket(&mut log, "ws");
        let point = log.now();
        assert_eq!(ids(&log.traffic(Some(point))), [""; 0]);
        request(&mut log, "new");
        assert_eq!(ids(&log.traffic(Some(point))), ["new"]);
        message(&mut log, "ws", "hi");
        let traffic = log.traffic(Some(point));
        assert_eq!(ids(&traffic), ["ws", "new"], "it had a message since");
        assert_eq!((traffic.dropped, traffic.navigated), (0, false));
        log.record("Page.frameNavigated", &json!({"frame": {"parentId": "f"}}));
        assert!(!log.traffic(Some(point)).navigated, "only a frame");

        // An open connection outlives the requests around it.
        for _ in 0..MAX_ENTRIES {
            request(&mut log, "more");
        }
        let traffic = log.traffic(Some(point));
        assert_eq!(ids(&traffic)[0], "ws");
        assert_eq!(traffic.dropped, 2, "new, and one of the others");
        assert_eq!(log.traffic(None).dropped, 3);
        let late = log.now();

        // Its document's end makes it go like any other; `late` has no
        // message after it, `point` has one that can no longer be listed.
        log.record("Page.frameNavigated", &json!({"frame": {"loaderId": "B"}}));
        request(&mut log, "next");
        let traffic = log.traffic(Some(late));
        assert_eq!(ids(&traffic), ["next"]);
        assert_eq!((traffic.dropped, traffic.navigated), (0, true));
        assert!(log.messages("ws", None).is_none());
        assert_eq!(log.message_bytes, 0);
        assert_ne!(Log::default().now().log, log.now().log);
    }

    /// An event stream's redirects are no open connections, which would
    /// stay listed before later requests.
    #[test]
    fn a_redirected_event_stream_is_one_connection() {
        let mut log = Log::default();
        let mut hop =
            json!({"requestId": "es", "type": "EventSource", "request": {"url": "http://a/old"}});
        log.record("Network.requestWillBeSent", &hop);
        hop["request"]["url"] = "http://a/new".into();
        hop["redirectResponse"] = json!({"status": 302});
        log.record("Network.requestWillBeSent", &hop);
        log.record(
            "Network.eventSourceMessageReceived",
            &json!({"requestId": "es", "eventName": "message", "data": "hi"}),
        );
        let listed = log.traffic(None).recorded.entries;
        let messages = listed.iter().map(|r| (r.url.as_str(), r.messages));
        assert_eq!(
            messages.collect::<Vec<_>>(),
            [("http://a/old", None), ("http://a/new", Some(1))]
        );
        for _ in 1..MAX_ENTRIES {
            request(&mut log, "more");
        }
        assert_eq!(log.url_of("es").as_deref(), Some("http://a/new"));
        let listed = log.traffic(None).recorded.entries;
        assert!(listed.iter().all(|r| r.url != "http://a/old"));
    }

    /// A connection from before the point can be gone with messages from
    /// after it, when no request from after it is.
    #[test]
    fn a_connection_that_is_gone_leaves_no_silent_gap() {
        let mut log = Log::default();
        socket(&mut log, "ws");
        for _ in 1..MAX_ENTRIES {
            request(&mut log, "old");
        }
        let point = log.now();
        message(&mut log, "ws", "hi");
        log.record("Network.webSocketClosed", &json!({"requestId": "ws"}));
        request(&mut log, "new");
        let traffic = log.traffic(Some(point));
        assert_eq!((ids(&traffic), traffic.dropped), (vec!["new"], 1));
    }

    #[test]
    fn messages_are_cut_and_the_oldest_make_room_and_are_counted() {
        let mut log = Log::default();
        socket(&mut log, "quiet");
        socket(&mut log, "busy");
        message(&mut log, "quiet", "first");
        let long = "x".repeat(KEPT_MESSAGE + 1);
        let fit = MAX_MESSAGES / (KEPT_MESSAGE + MESSAGE_COST);
        for _ in 0..fit + 2 {
            message(&mut log, "busy", &long);
        }
        let point = log.now();
        message(&mut log, "busy", "last");
        assert!(log.message_bytes <= MAX_MESSAGES);

        let quiet = log.messages("quiet", None).unwrap();
        assert_eq!((quiet.entries.len(), quiet.dropped), (0, 1));
        let busy = log.messages("busy", None).unwrap();
        assert_eq!(busy.entries.len() as u64 + busy.dropped, fit as u64 + 3);
        assert!(busy.dropped >= 2);
        let cut = &busy.entries[0];
        assert_eq!(cut.text.as_ref().unwrap().len(), KEPT_MESSAGE);
        assert_eq!(cut.size, KEPT_MESSAGE as u64 + 1);
        let since = log.messages("busy", Some(point)).unwrap();
        assert_eq!((since.entries.len(), since.dropped), (1, 0));
        let listed = log.traffic(None).recorded.entries;
        assert_eq!(listed[1].messages, Some(fit as u64 + 3), "all of them");

        // Empty messages cost memory too.
        for _ in 0..MAX_MESSAGES / MESSAGE_COST + 1 {
            message(&mut log, "busy", "");
        }
        assert!(log.message_bytes <= MAX_MESSAGES);
    }
}
