//! Per-tab console and network log, filled from CDP events by one task per
//! tab. Both lists are bounded: the oldest entries go first, and every
//! page-controlled string is copied at most [`MAX_TEXT`] bytes long.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use clast_browser_engine::{ConsoleMessage, Level, NetworkRequest, Recorded};
use serde_json::Value;
use tokio::sync::broadcast::{self, error::RecvError};

use crate::cdp::Event;

/// Entries kept per list and tab.
const MAX_ENTRIES: usize = 1000;
/// Longest string kept (console text, URLs), in bytes; longer ones are cut.
const MAX_TEXT: usize = 8 << 10;

#[derive(Default)]
pub struct Log {
    console: VecDeque<ConsoleMessage>,
    requests: VecDeque<NetworkRequest>,
    /// The recorder fell behind the browser's event stream at least once,
    /// so some entries may be missing or never see their outcome.
    missed: bool,
}

impl Log {
    pub fn console(&self) -> Recorded<ConsoleMessage> {
        Recorded {
            entries: self.console.iter().cloned().collect(),
            missed_events: self.missed,
        }
    }

    pub fn requests(&self) -> Recorded<NetworkRequest> {
        Recorded {
            entries: self.requests.iter().cloned().collect(),
            missed_events: self.missed,
        }
    }

    /// URL of the latest request with this id, if this tab recorded it.
    pub fn url_of(&self, id: &str) -> Option<String> {
        self.requests
            .iter()
            .rev()
            .find(|r| r.id == id)
            .map(|r| r.url.clone())
    }

    pub fn record(&mut self, method: &str, p: &Value) {
        match method {
            "Runtime.consoleAPICalled" => {
                let kind = str_at(p, "/type").unwrap_or("log");
                let text = p
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| args.iter().map(arg_text).collect::<Vec<_>>().join(" "))
                    .unwrap_or_default();
                let url = str_at(p, "/stackTrace/callFrames/0/url");
                self.push_console(level(kind), &text, url);
            }
            "Runtime.exceptionThrown" => {
                let d = p.get("exceptionDetails").unwrap_or(&Value::Null);
                let text = str_at(d, "/exception/description")
                    .or_else(|| str_at(d, "/text"))
                    .unwrap_or("uncaught exception");
                self.push_console(Level::Error, text, str_at(d, "/url"));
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
                    prev.status = Some(status as u16);
                }
                push_bounded(
                    &mut self.requests,
                    NetworkRequest {
                        id: id.to_owned(),
                        method: bounded(str_at(p, "/request/method").unwrap_or("GET")),
                        url: bounded(str_at(p, "/request/url").unwrap_or_default()),
                        resource_type: bounded(str_at(p, "/type").unwrap_or("Other")),
                        status: None,
                        mime_type: None,
                        failure: None,
                    },
                );
            }
            "Network.responseReceived" => {
                let Some(r) = str_at(p, "/requestId").and_then(|id| self.latest(id)) else {
                    return;
                };
                r.status = p
                    .pointer("/response/status")
                    .and_then(Value::as_f64)
                    .map(|s| s as u16);
                r.mime_type = str_at(p, "/response/mimeType").map(bounded);
            }
            "Network.loadingFailed" => {
                let Some(r) = str_at(p, "/requestId").and_then(|id| self.latest(id)) else {
                    return;
                };
                let reason = str_at(p, "/blockedReason")
                    .or_else(|| str_at(p, "/errorText"))
                    .unwrap_or("failed");
                r.failure = Some(bounded(reason));
            }
            _ => {}
        }
    }

    fn latest(&mut self, id: &str) -> Option<&mut NetworkRequest> {
        self.requests.iter_mut().rev().find(|r| r.id == id)
    }

    fn push_console(&mut self, level: Level, text: &str, url: Option<&str>) {
        push_bounded(
            &mut self.console,
            ConsoleMessage {
                level,
                text: bounded(text),
                url: url.filter(|u| !u.is_empty()).map(bounded),
            },
        );
    }
}

/// Records `session`'s events into `log` until the browser exits. The
/// caller aborts it when the tab goes away.
pub async fn record(mut events: broadcast::Receiver<Event>, session: String, log: Arc<Mutex<Log>>) {
    loop {
        match events.recv().await {
            Ok(ev) if ev.session.as_deref() == Some(&session) => log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(&ev.method, &ev.params),
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => {
                log.lock().unwrap_or_else(|e| e.into_inner()).missed = true
            }
            Err(RecvError::Closed) => return,
        }
    }
}

/// A fresh copy of at most [`MAX_TEXT`] bytes, so a huge page string never
/// stays behind as an oversized allocation.
pub(crate) fn bounded(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_owned();
    }
    let mut cut = MAX_TEXT;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{} …", &s[..cut])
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
fn arg_text(arg: &Value) -> String {
    match arg.get("value") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => str_at(arg, "/description")
            .or_else(|| str_at(arg, "/unserializableValue"))
            .or_else(|| str_at(arg, "/type"))
            .unwrap_or_default()
            .to_owned(),
    }
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        let r = log.requests().entries;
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
        assert!(!log.console().missed_events);
    }

    #[tokio::test]
    async fn a_recorder_that_falls_behind_says_so() {
        let (tx, rx) = broadcast::channel(1);
        for text in ["one", "two", "three"] {
            tx.send(Event {
                session: Some("s".into()),
                method: "Runtime.consoleAPICalled".into(),
                params: json!({"type": "log", "args": [{"type": "string", "value": text}]}),
            })
            .unwrap();
        }
        drop(tx);
        let log = Arc::new(Mutex::new(Log::default()));
        record(rx, "s".into(), Arc::clone(&log)).await;
        let console = log.lock().unwrap().console();
        assert!(console.missed_events);
        assert_eq!(console.entries.len(), 1, "only the newest event survived");
    }
}
