//! A load that Chromium loses with the service worker it asked (#1161).
//!
//! A worker counts as running until the browser hears that its process died. A
//! load that is handed to it just before is lost: the worker stops, no request
//! goes out, and nothing starts either again. Asked anew, Chromium starts the
//! worker and loads the page.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use crate::cdp::{Cdp, Event};
use crate::{Shared, Tab};

/// How long nothing happens before a load is looked at, and again before it
/// counts as lost: Chromium takes a moment to go on without a worker that
/// stopped.
const QUIET: Duration = Duration::from_secs(1);

/// What a tab's events say about its load and the worker that it goes to.
#[derive(Default)]
struct Watched {
    /// The page's request and its address, while nothing says that the network
    /// took it or that it ended.
    open: Option<(String, String)>,
    /// The requests that the network took before the page told of them:
    /// Chromium reports the two in any order.
    early: HashSet<String>,
    /// Each registration's id and scope.
    scopes: Vec<(Value, String)>,
    /// The registrations whose active worker is stopped.
    stopped: Vec<Value>,
}

impl Watched {
    /// Takes an event of the tab whose main frame is `main`. Whether it says
    /// something new, after which the load gets its time again.
    fn on(&mut self, method: &str, p: &Value, main: &str) -> bool {
        match method {
            "Network.requestWillBeSent" if p["type"] == "Document" && p["frameId"] == main => {
                let text = |value: &Value| Some(value.as_str()?.to_owned());
                let open = text(&p["requestId"]).zip(text(&p["request"]["url"]));
                self.open = open.filter(|(request, _)| !self.early.remove(request));
            }
            "Network.requestWillBeSentExtraInfo"
            | "Network.responseReceived"
            | "Network.loadingFailed" => {
                let Some(request) = p["requestId"].as_str() else {
                    return false;
                };
                if self.open.as_ref().is_none_or(|(open, _)| open != request) {
                    if method == "Network.requestWillBeSentExtraInfo" {
                        self.early.insert(request.to_owned());
                    }
                    return false;
                }
                self.open = None;
            }
            "ServiceWorker.workerRegistrationUpdated" => {
                for of in p["registrations"].as_array().into_iter().flatten() {
                    let id = &of["registrationId"];
                    self.scopes.retain(|(known, _)| known != id);
                    if let (false, Some(scope)) = (of["isDeleted"] == true, of["scopeURL"].as_str())
                    {
                        self.scopes.push((id.clone(), scope.to_owned()));
                    }
                }
            }
            "ServiceWorker.workerVersionUpdated" => {
                for of in p["versions"].as_array().into_iter().flatten() {
                    if of["status"] != "activated" {
                        continue;
                    }
                    let id = &of["registrationId"];
                    self.stopped.retain(|known| known != id);
                    if of["runningStatus"] == "stopped" {
                        self.stopped.push(id.clone());
                    }
                }
            }
            _ => return false,
        }
        true
    }

    /// Whether the load went to a worker that is stopped.
    fn lost(&self) -> bool {
        let Some((_, url)) = &self.open else {
            return false;
        };
        let covers = self.scopes.iter().filter(|(_, of)| url.starts_with(of));
        let worker = covers.max_by_key(|(_, scope)| scope.len());
        worker.is_some_and(|(id, _)| self.stopped.contains(id))
    }
}

/// Has a tab tell of the service workers until dropped.
struct Asked<'a>(&'a Cdp, &'a str);

impl<'a> Asked<'a> {
    fn new(cdp: &'a Cdp, session: &'a str) -> Self {
        cdp.send_and_forget(Some(session), "ServiceWorker.enable", json!({}));
        Self(cdp, session)
    }
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        let Self(cdp, session) = self;
        cdp.send_and_forget(Some(session), "ServiceWorker.disable", json!({}));
    }
}

impl Shared {
    /// Ends once the tab's load is lost, and else never. `events` from before
    /// the load.
    pub(super) async fn load_lost(&self, tab: &Tab, mut events: Receiver<Event>) {
        let mut watched = Watched::default();
        let mut asked = None;
        let mut quiet = Instant::now() + QUIET;
        loop {
            // With rules the requests of a page pass its worker by.
            let waits = watched.open.is_some()
                && tab.revision.rules().is_empty()
                && (asked.is_none() || watched.lost());
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Ok(event) if event.session.as_deref() == Some(&tab.session) => {
                        if watched.on(&event.method, &event.params, &tab.target) {
                            quiet = Instant::now() + QUIET;
                        }
                    }
                    Ok(_) => {}
                    // The lost events can include the answer.
                    Err(RecvError::Lagged(_)) => watched.open = None,
                    Err(RecvError::Closed) => return std::future::pending().await,
                },
                () = tokio::time::sleep_until(quiet), if waits => {
                    if asked.is_some() {
                        return;
                    }
                    asked = Some(Asked::new(&self.cdp, &tab.session));
                    quiet = Instant::now() + QUIET;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(url: &str) -> (&'static str, Value) {
        let params = json!({
            "requestId": "L", "type": "Document", "frameId": "T", "request": { "url": url }
        });
        ("Network.requestWillBeSent", params)
    }

    fn scope(id: &str, url: &str) -> (&'static str, Value) {
        let of = json!({ "registrationId": id, "scopeURL": url, "isDeleted": false });
        let params = json!({ "registrations": [of] });
        ("ServiceWorker.workerRegistrationUpdated", params)
    }

    fn worker(id: &str, status: &str, running: &str) -> (&'static str, Value) {
        let of = json!({ "registrationId": id, "status": status, "runningStatus": running });
        (
            "ServiceWorker.workerVersionUpdated",
            json!({ "versions": [of] }),
        )
    }

    fn lost(events: &[(&str, Value)]) -> bool {
        let mut watched = Watched::default();
        for (method, params) in events {
            watched.on(method, params, "T");
        }
        watched.lost()
    }

    #[test]
    fn a_load_is_lost_only_with_the_worker_that_it_went_to() {
        let (url, all) = ("http://a.test/app/page", "http://a.test/");
        let stopped = || [scope("1", all), worker("1", "activated", "stopped")];
        let with = |more: &[(&'static str, Value)]| {
            let mut events = vec![sent(url)];
            events.extend(stopped());
            events.extend_from_slice(more);
            lost(&events)
        };
        assert!(with(&[]));
        // It started again, or a version that is not in use yet did.
        assert!(!with(&[worker("1", "activated", "starting")]));
        assert!(with(&[worker("1", "installing", "running")]));
        // A closer scope has a worker of its own, which runs.
        let own = scope("2", "http://a.test/app/");
        assert!(!with(&[own.clone(), worker("2", "activated", "running")]));
        assert!(!with(std::slice::from_ref(&own)));
        // Another site's.
        assert!(!lost(&[&[sent("http://b.test/")][..], &stopped()].concat()));
        // Without a load.
        assert!(!lost(&stopped()));
    }

    #[test]
    fn a_load_that_went_out_or_ended_is_not_lost() {
        let site = [
            scope("1", "http://a.test/"),
            worker("1", "activated", "stopped"),
        ];
        for method in [
            "Network.requestWillBeSentExtraInfo",
            "Network.responseReceived",
            "Network.loadingFailed",
        ] {
            let after = |request: &str| {
                let took = (method, json!({ "requestId": request }));
                lost(&[&site[..], &[sent("http://a.test/"), took]].concat())
            };
            assert!(!after("L"), "{method}");
            assert!(after("other"), "{method}");
        }
        // The network can take it before the page tells of it.
        let wire = |request: &str| {
            let took = json!({ "requestId": request });
            ("Network.requestWillBeSentExtraInfo", took)
        };
        let sent = || sent("http://a.test/");
        let early = |more: &[(&'static str, Value)]| lost(&[&site[..], more].concat());
        assert!(!early(&[wire("L"), sent()]));
        assert!(early(&[wire("other"), sent()]));
        // Once for each step of a redirect.
        assert!(early(&[wire("L"), sent(), sent()]));
        assert!(!early(&[sent(), wire("L"), wire("L"), sent()]));
    }
}
