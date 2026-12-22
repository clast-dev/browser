//! Which joined agent opened each tab or last acted in it (#193), for the
//! person's window. A mark lasts as long as its tab and its agent's grant.
//!
//! A call marks its tab once it ends, and only if it was not refused, so no
//! mark is ever taken back for a call that did nothing.
//!
//! Every change is published under the lock, so the window hears the
//! changes in the order they happened. The lock is taken before the
//! [`Pairing`] one, never after.

use std::collections::HashMap;
use std::sync::Mutex;

use clast_browser_protocol::{Event, TabAgent};

use crate::lock;
use crate::pairing::Pairing;

/// The grant that marks each tab, by the tab id clients use.
#[derive(Default)]
pub(crate) struct Marks(Mutex<HashMap<String, String>>);

/// How a grant used a tab.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Use {
    Acted,
    /// An open answers once its page loaded. An agent that acted there
    /// before that came later, so it keeps the tab.
    Opened,
}

impl Marks {
    /// `grant` used `tab`. `open` is asked under the lock: a tab open then
    /// has its close, and so its [`Marks::close`], still ahead. A close the
    /// engine's events lost is caught up with here.
    pub(crate) fn set(
        &self,
        tab: &str,
        (grant, how): (&str, Use),
        pairing: &Pairing,
        open: impl Fn(&str) -> bool,
        publish: impl FnOnce(Event),
    ) {
        let mut marks = lock(&self.0);
        let keeps = |marked: &String| how == Use::Opened || marked == grant;
        if marks.get(tab).is_some_and(keeps) || !open(tab) {
            return;
        }
        // Gone when the grant ended while its call ran.
        let Some(agent) = pairing.tab_agent(grant) else {
            return;
        };
        marks.retain(|tab, _| open(tab));
        marks.insert(tab.to_owned(), grant.to_owned());
        publish(changed(tab.to_owned(), Some(agent)));
    }

    pub(crate) fn of(&self, tab: &str, pairing: &Pairing) -> Option<TabAgent> {
        pairing.tab_agent(lock(&self.0).get(tab)?)
    }

    pub(crate) fn close(&self, tab: &str) {
        lock(&self.0).remove(tab);
    }

    pub(crate) fn clear(&self) {
        lock(&self.0).clear();
    }

    /// Takes the marks of grants that ended off their tabs.
    pub(crate) fn drop_ended(&self, pairing: &Pairing, publish: impl Fn(Event)) {
        lock(&self.0).retain(|tab, grant| {
            let live = pairing.tab_agent(grant).is_some();
            if !live {
                publish(changed(tab.clone(), None));
            }
            live
        });
    }
}

fn changed(tab: String, agent: Option<TabAgent>) -> Event {
    Event::TabAgent { tab, agent }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::{Approval, Requester};
    use crate::spaces::Admission;

    fn pairing(grants: &[&str]) -> Pairing {
        let pairing = Pairing::default();
        for grant in grants {
            let who = Requester {
                name: "Claude Code".into(),
                project: None,
                own_space: false,
                role: Default::default(),
            };
            let approval = Approval {
                grant: (*grant).into(),
                token: "t".into(),
                digest: [0; 32],
            };
            let issued = pairing.issue(who, Admission::Approved(None), approval);
            issued.unwrap().unwrap();
        }
        pairing
    }

    fn grant(marks: &Marks, pairing: &Pairing, tab: &str) -> Option<String> {
        marks.of(tab, pairing).map(|agent| agent.grant)
    }

    #[test]
    fn an_open_that_answers_late_leaves_the_tab_to_who_acted_since() {
        let (marks, pairing) = (Marks::default(), pairing(&["a", "b"]));
        marks.set("t1", ("b", Use::Acted), &pairing, |_| true, |_| ());
        let unchanged = |_| panic!("no change");
        marks.set("t1", ("a", Use::Opened), &pairing, |_| true, unchanged);
        assert_eq!(grant(&marks, &pairing, "t1").as_deref(), Some("b"));
        marks.set("t2", ("a", Use::Opened), &pairing, |_| true, |_| ());
        assert_eq!(grant(&marks, &pairing, "t2").as_deref(), Some("a"));
    }

    #[test]
    fn a_call_that_outlives_its_grant_leaves_no_mark() {
        let (marks, pairing) = (Marks::default(), pairing(&["a"]));
        marks.set("t1", ("a", Use::Acted), &pairing, |_| true, |_| ());
        pairing.revoke("a").unwrap();
        let cleared = std::cell::RefCell::new(Vec::new());
        // Its next call ends between the revoke and the cleanup.
        marks.set("t1", ("a", Use::Acted), &pairing, |_| true, |_| ());
        marks.drop_ended(&pairing, |e| cleared.borrow_mut().push(e));
        assert_eq!(cleared.into_inner(), [changed("t1".into(), None)]);
        marks.set("t1", ("a", Use::Acted), &pairing, |_| true, |_| ());
        assert!(lock(&marks.0).is_empty());
    }

    #[test]
    fn a_tab_whose_close_was_lost_goes_with_the_next_mark() {
        let (marks, pairing) = (Marks::default(), pairing(&["a"]));
        marks.set("t1", ("a", Use::Acted), &pairing, |_| true, |_| ());
        let open = |tab: &str| tab == "t2";
        for tab in ["t2", "t3"] {
            marks.set(tab, ("a", Use::Acted), &pairing, open, |_| ());
        }
        let left: Vec<_> = lock(&marks.0).keys().cloned().collect();
        assert_eq!(left, ["t2"]);
    }
}
