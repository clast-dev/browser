//! What network the service workers of the tabs get (#1146). The tabs of a site
//! share one. Chromium keeps the conditions of every session attached to it and
//! follows the oldest, so here all of them get the same ones.
//!
//! It attaches a tab's session to a worker that runs already only once the tab
//! shows its site. So while a tab is not online, the browser's own session is
//! attached to every worker and holds its requests: the reader hears that a tab
//! is on its way before it hears what the worker asks for because of it.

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
    told: NetworkConditions,
    holds: bool,
}

#[derive(Default)]
pub(crate) struct ServiceWorkers {
    /// The browser's own session follows all of them.
    watched: bool,
    sessions: HashMap<String, Attached>,
}

/// Commands, each with the session it is for.
type Commands = Vec<(String, (&'static str, Value))>;

impl ServiceWorkers {
    /// `session` got attached to the worker that `target` describes. One of the
    /// browser's own that comes after the watch ended is about to go again.
    pub(crate) fn attached(&mut self, session: &str, target: &Value, page: Option<&str>) {
        if page.is_none() && !self.watched {
            return;
        }
        let text = |key: &str| target[key].as_str().unwrap_or_default();
        let attached = Attached {
            worker: text("targetId").to_owned(),
            context: text("browserContextId").to_owned(),
            site: site_data::origin(text("url")),
            page: page.map(str::to_owned),
            told: NetworkConditions::default(),
            holds: false,
        };
        self.sessions.insert(session.to_owned(), attached);
    }

    /// `session`, a worker's or a page's, ended.
    pub(crate) fn gone(&mut self, session: &str) {
        self.sessions
            .retain(|id, attached| id != session && attached.page.as_deref() != Some(session));
    }

    /// What tells each worker's sessions what `pages` make of its network, and
    /// whether the browser's own session then starts or stops to follow every
    /// worker, for it to be told next.
    pub(crate) fn settle(&mut self, pages: &[Page<'_>]) -> (Commands, Option<bool>) {
        let shows: HashSet<(String, String)> = self
            .sessions
            .values()
            .filter_map(|of| Some((of.page.clone()?, of.worker.clone())))
            .collect();
        let mut commands = Vec::new();
        for (session, of) in &mut self.sessions {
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
            if of.told != conditions {
                of.told = conditions;
                let told = [
                    request_rules::report(),
                    network_conditions::requests(conditions),
                ];
                commands.extend(told.map(|command| (session.clone(), command)));
            }
            let away = neighbours.clone().any(|page| !page.conditions.is_online());
            let holds = of.page.is_none() && away;
            if of.holds != holds {
                of.holds = holds;
                let command = match holds {
                    true => request_rules::hold_all(),
                    false => ("Fetch.disable", json!({})),
                };
                commands.push((session.clone(), command));
            }
        }
        let watch = pages.iter().any(|page| !page.conditions.is_online());
        let changed = std::mem::replace(&mut self.watched, watch) != watch;
        if changed && !watch {
            self.sessions.retain(|_, of| of.page.is_some());
        }
        (commands, changed.then_some(watch))
    }

    /// Whether what the worker of `session` asks for fails.
    pub(crate) fn offline(&self, session: &str) -> bool {
        let of = self.sessions.get(session);
        of.is_some_and(|of| of.told.state == NetworkState::Offline)
    }
}
