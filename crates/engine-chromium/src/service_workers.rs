//! What network the service workers of the tabs get (#1146). The tabs of a site
//! share one, and Chromium attaches a tab's session to a worker that runs
//! already only once the tab shows its site.
//!
//! So while a tab is not online, the browser's own session is attached to every
//! worker, tells it what its tabs leave it, and holds its requests: the reader
//! hears that a tab is on its way before it hears what the worker asks for
//! because of it. The sessions of the pages only say who uses a worker, as
//! Chromium follows the session that set conditions first.
//!
//! A worker that starts waits until it is let go, which the browser's own session
//! does once it was told. That of a page would hold up the script of a new one,
//! or start one that is installed too soon. So it leaves a worker that waits,
//! and comes back when that runs.
//!
//! A worker that stops keeps its sessions and what it was told. Chromium takes
//! no new conditions for it then, although it answers, so it gets them as soon
//! as it runs again, and is held until then.

use std::collections::{HashMap, HashSet};

use clast_browser_engine::{NetworkConditions, NetworkState};
use serde_json::{Value, json};

use crate::{network_conditions, request_rules, site_data};

/// A page, as far as it matters here.
pub(crate) struct Page<'a> {
    pub(crate) session: &'a str,
    pub(crate) context: &'a str,
    pub(crate) conditions: NetworkConditions,
    /// The sites that it or one of its frames is on its way to.
    pub(crate) bound: HashSet<&'a str>,
}

/// A session attached to a service worker.
struct Attached {
    worker: String,
    context: String,
    site: Option<String>,
    /// The page whose session brought it; `None` for the browser's own.
    page: Option<String>,
    /// What the pages leave it, and what Chromium has it under.
    due: NetworkConditions,
    told: NetworkConditions,
    holds: bool,
    stopped: bool,
}

#[derive(Default)]
pub(crate) struct ServiceWorkers {
    /// The browser's own session follows every worker: a page is not online.
    watched: bool,
    sessions: HashMap<String, Attached>,
    /// The pages whose session left a worker that waits, each with that.
    left: HashSet<(String, String)>,
}

/// Commands, each with the session it is for; `None` for the browser's own.
pub(crate) type Commands = Vec<(Option<String>, (&'static str, Value))>;

impl ServiceWorkers {
    /// Whether any page is not online: else none leaves a worker less.
    pub(crate) fn watched(&self) -> bool {
        self.watched
    }

    /// Whether `session` is one attached to a worker.
    pub(crate) fn has(&self, session: &str) -> bool {
        self.sessions.contains_key(session)
    }

    /// `session` got attached to the worker that `target` describes, by `page`'s
    /// or the browser's own, and that `waits` or not. What is to be sent for that,
    /// before what `settle` makes of it.
    pub(crate) fn attached(
        &mut self,
        session: &str,
        target: &Value,
        page: Option<&str>,
        waits: bool,
    ) -> Commands {
        let page = page.map(str::to_owned);
        // The watch may have ended while it was on its way.
        if !self.watched || (page.is_some() && waits) {
            if let (true, Some(page)) = (self.watched, &page) {
                let worker = target["targetId"].as_str().unwrap_or_default();
                self.left.insert((page.clone(), worker.to_owned()));
            }
            return vec![(page, detach(session))];
        }
        let text = |key: &str| target[key].as_str().unwrap_or_default();
        let attached = Attached {
            worker: text("targetId").to_owned(),
            context: text("browserContextId").to_owned(),
            site: site_data::origin(text("url")),
            page,
            due: NetworkConditions::default(),
            told: NetworkConditions::default(),
            holds: false,
            stopped: false,
        };
        self.sessions.insert(session.to_owned(), attached);
        Vec::new()
    }

    /// The worker of `session` is connected: it takes what it is told, and may
    /// start.
    pub(crate) fn connected(&mut self, session: &str) -> Commands {
        let Some(of) = self.sessions.get_mut(session) else {
            return Vec::new();
        };
        let mut told = Vec::new();
        if of.page.is_none() {
            of.stopped = false;
            of.told = of.due;
            told.extend([
                request_rules::report(),
                network_conditions::requests(of.told),
            ]);
            told.extend(of.holds.then(request_rules::hold_all));
        }
        told.push(go());
        let to_it = |command| (Some(session.to_owned()), command);
        told.into_iter().map(to_it).collect()
    }

    /// The pages that are to come back to the worker of `session`, each with that.
    pub(crate) fn left(&self, session: &str) -> Vec<(String, String)> {
        let worker = self.sessions.get(session).map(|of| &of.worker);
        let left = self.left.iter().filter(|(_, left)| Some(left) == worker);
        left.cloned().collect()
    }

    /// A page came back to a worker, if it still uses that.
    pub(crate) fn back(&mut self, left: &(String, String)) {
        self.left.remove(left);
    }

    /// The worker of `session` stopped.
    pub(crate) fn stopped(&mut self, session: &str) {
        if let Some(of) = self.sessions.get_mut(session) {
            of.stopped = true;
        }
    }

    /// `session`, a worker's or a page's, ended.
    pub(crate) fn gone(&mut self, session: &str) {
        self.sessions
            .retain(|id, attached| id != session && attached.page.as_deref() != Some(session));
        self.left.retain(|(page, _)| page != session);
    }

    /// What tells the workers what `pages` make of their network, and whether
    /// the browser's own session then starts or stops to follow every worker,
    /// for it to be told next.
    pub(crate) fn settle(&mut self, pages: &[Page<'_>]) -> (Commands, Option<bool>) {
        let shows: HashSet<(String, String)> = self
            .sessions
            .values()
            .filter_map(|of| Some((of.page.clone()?, of.worker.clone())))
            .chain(self.left.iter().cloned())
            .collect();
        let mut commands = Vec::new();
        for (session, of) in &mut self.sessions {
            if of.page.is_some() {
                continue;
            }
            let neighbours = pages.iter().filter(|page| page.context == of.context);
            let uses = |page: &&Page<'_>| {
                let site = of.site.as_deref();
                site.is_some_and(|site| page.bound.contains(site))
                    || shows.contains(&(page.session.to_owned(), of.worker.clone()))
            };
            let users = neighbours.clone().filter(uses);
            let conditions = users
                .map(|page| page.conditions)
                .fold(NetworkConditions::default(), network_conditions::strictest);
            of.due = conditions;
            if of.told != conditions && !of.stopped {
                of.told = conditions;
                let told = [
                    request_rules::report(),
                    network_conditions::requests(conditions),
                ];
                commands.extend(told.map(|command| (Some(session.clone()), command)));
            }
            let away = neighbours.clone().any(|page| !page.conditions.is_online());
            let holds = away || of.told != of.due;
            if of.holds != holds {
                of.holds = holds;
                let command = match holds {
                    true => request_rules::hold_all(),
                    false => ("Fetch.disable", json!({})),
                };
                commands.push((Some(session.clone()), command));
            }
        }
        let watch = pages.iter().any(|page| !page.conditions.is_online());
        let changed = std::mem::replace(&mut self.watched, watch) != watch;
        if !watch {
            self.left.clear();
            // The browser would stay attached, and not say so the next time. It
            // leaves a worker that stopped by itself, and what that was told goes
            // with it. One that starts again already keeps it, so its session
            // stays until it is told the last.
            self.sessions.retain(|session, of| {
                let late = of.told != of.due;
                if !late {
                    commands.push((of.page.clone(), detach(session)));
                }
                late
            });
        }
        (commands, changed.then_some(watch))
    }

    /// Whether what the worker of `session` asks for fails.
    pub(crate) fn offline(&self, session: &str) -> bool {
        let of = self.sessions.get(session);
        of.is_some_and(|of| of.due.state == NetworkState::Offline)
    }
}

/// Lets a worker that waits start, and does nothing to another one.
fn go() -> (&'static str, Value) {
    ("Runtime.runIfWaitingForDebugger", json!({}))
}

fn detach(session: &str) -> (&'static str, Value) {
    ("Target.detachFromTarget", json!({ "sessionId": session }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "Runtime.runIfWaitingForDebugger";

    fn on(state: NetworkState) -> NetworkConditions {
        NetworkConditions {
            state,
            ..Default::default()
        }
    }

    /// The page `P`, which shows whatever its session is attached to.
    fn page(state: NetworkState) -> [Page<'static>; 1] {
        [Page {
            session: "P",
            context: "C",
            conditions: on(state),
            bound: HashSet::new(),
        }]
    }

    fn worker() -> Value {
        json!({ "targetId": "W", "browserContextId": "C", "url": "http://a.test/w.js" })
    }

    /// Each command as its session and method, with whether it takes the network.
    fn sent(commands: &Commands) -> Vec<(&str, &str, bool)> {
        let named = |(session, (method, params)): &'_ (Option<String>, (&'static str, Value))| {
            let offline = params["matchedNetworkConditions"][0]["offline"] == true;
            (session.clone().unwrap_or_default(), *method, offline)
        };
        let all = commands.iter().map(named).collect::<Vec<_>>();
        let kept = [network_conditions::REQUESTS, RUN, "Target.detachFromTarget"];
        let all = all
            .into_iter()
            .filter(|(_, method, _)| kept.contains(method));
        all.map(|(session, method, offline)| (&*session.leak(), method, offline))
            .collect()
    }

    #[test]
    fn a_page_leaves_a_worker_that_waits_and_uses_it_all_the_same() {
        let mut workers = ServiceWorkers::default();
        workers.settle(&page(NetworkState::Offline));
        let told = workers.attached("of-page", &worker(), Some("P"), true);
        assert_eq!(sent(&told), [("P", "Target.detachFromTarget", false)]);
        workers.gone("of-page");
        assert!(workers.attached("own", &worker(), None, true).is_empty());
        workers.settle(&page(NetworkState::Offline));
        let told = workers.connected("own");
        let expected = [
            ("own", network_conditions::REQUESTS, true),
            ("own", RUN, false),
        ];
        assert_eq!(sent(&told), expected);
        let left = workers.left("own");
        assert_eq!(left, [("P".to_owned(), "W".to_owned())]);
        // It went to another site meanwhile, so no session of it came back.
        workers.back(&left[0]);
        let (told, _) = workers.settle(&page(NetworkState::Offline));
        assert_eq!(sent(&told), [("own", network_conditions::REQUESTS, false)]);
    }

    /// Chromium answers what a stopped worker is told, and drops it.
    #[test]
    fn a_stopped_worker_is_told_what_changed_once_it_runs() {
        let mut workers = ServiceWorkers::default();
        workers.settle(&page(NetworkState::Offline));
        workers.attached("own", &worker(), None, false);
        workers.attached("of-page", &worker(), Some("P"), false);
        workers.settle(&page(NetworkState::Offline));
        workers.connected("own");
        workers.stopped("own");
        let (told, watch) = workers.settle(&page(NetworkState::Slow));
        assert_eq!((sent(&told), watch), (vec![], None));
        assert!(!workers.offline("own"));
        let told = workers.connected("own");
        assert_eq!(sent(&told)[0], ("own", network_conditions::REQUESTS, false));

        let (told, watch) = workers.settle(&page(NetworkState::Online));
        let mut told = sent(&told);
        told.sort_unstable();
        let expected = [
            ("", "Target.detachFromTarget", false),
            ("P", "Target.detachFromTarget", false),
            ("own", network_conditions::REQUESTS, false),
        ];
        assert_eq!((told, watch), (expected.to_vec(), Some(false)));
        assert!(!workers.has("own") && !workers.has("of-page"));
    }

    /// It may be on its way back with what it was told, and hears nothing yet.
    #[test]
    fn a_worker_that_starts_as_the_last_tab_goes_online_is_told_before_it_is_left() {
        let mut workers = ServiceWorkers::default();
        workers.settle(&page(NetworkState::Offline));
        workers.attached("own", &worker(), None, false);
        workers.attached("of-page", &worker(), Some("P"), false);
        workers.settle(&page(NetworkState::Offline));
        workers.connected("own");
        workers.stopped("own");
        let (told, watch) = workers.settle(&page(NetworkState::Online));
        assert_eq!(sent(&told), [("P", "Target.detachFromTarget", false)]);
        assert_eq!(watch, Some(false));
        let told = workers.connected("own");
        assert_eq!(sent(&told)[0], ("own", network_conditions::REQUESTS, false));
        let (told, _) = workers.settle(&page(NetworkState::Online));
        assert_eq!(sent(&told), [("", "Target.detachFromTarget", false)]);
        assert!(!workers.has("own"));
    }

    #[test]
    fn a_session_that_comes_after_the_watch_ended_is_let_go() {
        let mut workers = ServiceWorkers::default();
        let told = workers.attached("of-page", &worker(), Some("P"), true);
        assert_eq!(sent(&told), [("P", "Target.detachFromTarget", false)]);
        let told = workers.attached("own", &worker(), None, true);
        assert_eq!(sent(&told), [("", "Target.detachFromTarget", false)]);
        assert!(!workers.has("own") && workers.left.is_empty());
    }
}
