//! What network the service workers of the tabs get (#1146). The tabs of a site
//! share one, and Chromium attaches a tab's session to a worker that runs
//! already only once the tab shows its site.
//!
//! So while a tab is not online, the browser's own session is attached to every
//! worker, tells it what its tabs leave it, and holds its requests: the reader
//! hears that a tab is on its way before it hears what the worker asks for
//! because of it. The sessions of the pages only say who uses a worker, as
//! Chromium follows the session that set conditions first. A worker that starts
//! waits until each session lets it go, which none does before it was told.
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
    /// The browser's own session let it go.
    started: bool,
}

#[derive(Default)]
pub(crate) struct ServiceWorkers {
    /// The browser's own session follows all of them.
    watched: bool,
    sessions: HashMap<String, Attached>,
}

/// Commands, each with the session it is for; `None` for the browser's own.
pub(crate) type Commands = Vec<(Option<String>, (&'static str, Value))>;

impl ServiceWorkers {
    /// Whether any page is not online, or a worker does not know yet that none
    /// is: else no page leaves a worker less.
    pub(crate) fn watched(&self) -> bool {
        self.watched
    }

    /// Whether `session` is one attached to a worker.
    pub(crate) fn has(&self, session: &str) -> bool {
        self.sessions.contains_key(session)
    }

    /// `session` got attached to the worker that `target` describes, by `page`'s
    /// or the browser's own. What is to be sent for that, before what `settle`
    /// makes of it.
    pub(crate) fn attached(
        &mut self,
        session: &str,
        target: &Value,
        page: Option<&str>,
    ) -> Commands {
        let text = |key: &str| target[key].as_str().unwrap_or_default();
        let worker = text("targetId");
        if page.is_none() && !self.watched {
            // The watch ended while it was on its way.
            let mut commands = self.let_go(worker);
            commands.push((None, detach(session)));
            return commands;
        }
        let mut commands = Vec::new();
        let started = |of: &Attached| of.worker == worker && of.started;
        if page.is_some() && (!self.watched || self.sessions.values().any(started)) {
            commands.push((Some(session.to_owned()), go()));
        }
        let attached = Attached {
            worker: worker.to_owned(),
            context: text("browserContextId").to_owned(),
            site: site_data::origin(text("url")),
            page: page.map(str::to_owned),
            due: NetworkConditions::default(),
            told: NetworkConditions::default(),
            holds: false,
            stopped: false,
            started: false,
        };
        self.sessions.insert(session.to_owned(), attached);
        commands
    }

    /// The worker of `session` is connected: it takes what it is told, and may
    /// start.
    pub(crate) fn connected(&mut self, session: &str) -> Commands {
        let own = match self.sessions.get_mut(session) {
            None => return Vec::new(),
            Some(of) if of.page.is_some() => {
                of.stopped = false;
                // The browser's own session follows it as well then.
                return match self.watched {
                    true => Vec::new(),
                    false => vec![(Some(session.to_owned()), go())],
                };
            }
            Some(of) => of,
        };
        own.stopped = false;
        own.started = true;
        own.told = own.due;
        let mut told = vec![
            request_rules::report(),
            network_conditions::requests(own.told),
        ];
        told.extend(own.holds.then(request_rules::hold_all));
        told.push(go());
        let mut commands: Commands = told
            .into_iter()
            .map(|command| (Some(session.to_owned()), command))
            .collect();
        let worker = own.worker.clone();
        commands.extend(self.let_go(&worker));
        commands
    }

    /// The worker of `session` stopped.
    pub(crate) fn stopped(&mut self, session: &str) {
        if let Some(of) = self.sessions.get_mut(session) {
            of.stopped = true;
            of.started = false;
        }
    }

    /// Has the sessions of the pages let `worker` go.
    fn let_go(&self, worker: &str) -> Commands {
        let of_pages = |of: &Attached| of.page.is_some() && of.worker == worker;
        let sessions = self.sessions.iter().filter(|(_, of)| of_pages(of));
        sessions
            .map(|(session, _)| (Some(session.clone()), go()))
            .collect()
    }

    /// `session`, a worker's or a page's, ended.
    pub(crate) fn gone(&mut self, session: &str) {
        self.sessions
            .retain(|id, attached| id != session && attached.page.as_deref() != Some(session));
    }

    /// What tells the workers what `pages` make of their network, and whether
    /// the browser's own session then starts or stops to follow every worker,
    /// for it to be told next.
    pub(crate) fn settle(&mut self, pages: &[Page<'_>]) -> (Commands, Option<bool>) {
        let shows: HashSet<(String, String)> = self
            .sessions
            .values()
            .filter_map(|of| Some((of.page.clone()?, of.worker.clone())))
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
        let late = self.sessions.values().any(|of| of.told != of.due);
        let watch = late || pages.iter().any(|page| !page.conditions.is_online());
        let changed = std::mem::replace(&mut self.watched, watch) != watch;
        if changed && !watch {
            // The browser would stay attached, and not say so the next time.
            self.sessions.retain(|session, of| {
                match of.page {
                    // Nobody else does now.
                    Some(_) => commands.push((Some(session.clone()), go())),
                    None => commands.push((None, detach(session))),
                }
                of.page.is_some()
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

    /// Both sessions have it wait, and neither lets it go before it was told.
    #[test]
    fn a_worker_that_starts_is_let_go_by_every_session_once_it_was_told() {
        let mut workers = ServiceWorkers::default();
        workers.settle(&page(NetworkState::Offline));
        assert!(workers.attached("of-page", &worker(), Some("P")).is_empty());
        assert!(workers.attached("own", &worker(), None).is_empty());
        workers.settle(&page(NetworkState::Offline));
        let told = workers.connected("own");
        let expected = [
            ("own", network_conditions::REQUESTS, true),
            ("own", RUN, false),
            ("of-page", RUN, false),
        ];
        assert_eq!(sent(&told), expected);
        // One that comes later has nothing to wait for.
        let later = workers.attached("other", &worker(), Some("Q"));
        assert_eq!(sent(&later), [("other", RUN, false)]);
    }

    /// Chromium answers what a stopped worker is told, and drops it.
    #[test]
    fn a_stopped_worker_is_told_once_it_runs_and_watched_until_then() {
        let mut workers = ServiceWorkers::default();
        workers.settle(&page(NetworkState::Offline));
        workers.attached("own", &worker(), None);
        workers.attached("of-page", &worker(), Some("P"));
        workers.settle(&page(NetworkState::Offline));
        workers.connected("own");
        workers.stopped("own");
        let (told, watch) = workers.settle(&page(NetworkState::Online));
        assert_eq!((sent(&told), watch), (vec![], None));
        assert!(workers.watched() && !workers.offline("own"));

        let told = workers.connected("own");
        assert_eq!(sent(&told)[0], ("own", network_conditions::REQUESTS, false));
        let (told, watch) = workers.settle(&page(NetworkState::Online));
        let expected = [
            ("", "Target.detachFromTarget", false),
            ("of-page", RUN, false),
        ];
        let mut told = sent(&told);
        told.sort_unstable();
        assert_eq!((told, watch), (expected.to_vec(), Some(false)));
    }

    #[test]
    fn a_session_that_comes_after_the_watch_ended_is_let_go() {
        let mut workers = ServiceWorkers::default();
        workers.attached("of-page", &worker(), Some("P"));
        let told = workers.attached("own", &worker(), None);
        let expected = [
            ("of-page", RUN, false),
            ("", "Target.detachFromTarget", false),
        ];
        assert_eq!(sent(&told), expected);
        assert!(!workers.has("own"));
    }
}
