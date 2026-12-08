//! Which joined agent opened each tab or last acted in it (#193), for the
//! person's window. A mark lasts as long as its tab and its agent's grant.
//!
//! Every change is published under the lock, so the window hears the
//! changes in the order they happened. The lock is taken before the
//! [`Pairing`] one, never after.

use std::collections::HashMap;
use std::sync::Mutex;

use clast_browser_protocol::{Event, TabAgent};

use crate::lock;
use crate::pairing::Pairing;

#[derive(Default)]
pub(crate) struct Marks(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// By the tab id clients use.
    tabs: HashMap<String, Mark>,
    /// Numbers the calls.
    calls: u64,
}

struct Mark {
    grant: String,
    /// The call that set it.
    call: u64,
}

/// A call that marked its tab, for [`Marks::undo`].
pub(crate) struct Acting {
    tab: String,
    call: u64,
    before: Option<Mark>,
}

impl Inner {
    fn act(
        &mut self,
        tab: &str,
        grant: &str,
        pairing: &Pairing,
        open: impl Fn(&str) -> bool,
        publish: impl FnOnce(Event),
    ) -> Option<Acting> {
        if !open(tab) {
            return None;
        }
        // Gone when the grant ended as its call started.
        let agent = pairing.tab_agent(grant)?;
        self.calls += 1;
        let call = self.calls;
        let mark = Mark {
            grant: grant.to_owned(),
            call,
        };
        let before = self.tabs.insert(tab.to_owned(), mark);
        if before.as_ref().is_none_or(|before| before.grant != grant) {
            self.tabs.retain(|tab, _| open(tab));
            publish(changed(tab.to_owned(), Some(agent)));
        }
        Some(Acting {
            tab: tab.to_owned(),
            call,
            before,
        })
    }
}

impl Marks {
    /// `grant` acts in `tab`. `open` is asked under the lock: a tab open
    /// then has its close, and so its [`Marks::close`], still ahead. A close
    /// the engine's events lost is caught up with here.
    pub(crate) fn act(
        &self,
        tab: &str,
        grant: &str,
        pairing: &Pairing,
        open: impl Fn(&str) -> bool,
        publish: impl FnOnce(Event),
    ) -> Option<Acting> {
        lock(&self.0).act(tab, grant, pairing, open, publish)
    }

    /// `grant` opened `tab`. An agent that acted there before the open
    /// answered came later, so it keeps the tab.
    pub(crate) fn opened(
        &self,
        tab: &str,
        grant: &str,
        pairing: &Pairing,
        open: impl Fn(&str) -> bool,
        publish: impl FnOnce(Event),
    ) {
        let mut inner = lock(&self.0);
        if !inner.tabs.contains_key(tab) {
            inner.act(tab, grant, pairing, open, publish);
        }
    }

    /// The call was refused and did nothing: its tab shows what it did
    /// before, unless another call marked it since.
    pub(crate) fn undo(&self, acting: Acting, pairing: &Pairing, publish: impl FnOnce(Event)) {
        let mut inner = lock(&self.0);
        let Acting { tab, call, before } = acting;
        let Some(now) = inner.tabs.get(&tab).filter(|mark| mark.call == call) else {
            return;
        };
        let same = before.as_ref().is_some_and(|b| b.grant == now.grant);
        let agent = before.as_ref().and_then(|b| pairing.tab_agent(&b.grant));
        match before.filter(|_| agent.is_some()) {
            Some(before) => inner.tabs.insert(tab.clone(), before),
            None => inner.tabs.remove(&tab),
        };
        if !same {
            publish(changed(tab, agent));
        }
    }

    pub(crate) fn of(&self, tab: &str, pairing: &Pairing) -> Option<TabAgent> {
        pairing.tab_agent(&lock(&self.0).tabs.get(tab)?.grant)
    }

    pub(crate) fn close(&self, tab: &str) {
        lock(&self.0).tabs.remove(tab);
    }

    pub(crate) fn clear(&self) {
        lock(&self.0).tabs.clear();
    }

    /// Takes the marks of grants that ended off their tabs.
    pub(crate) fn drop_ended(&self, pairing: &Pairing, publish: impl Fn(Event)) {
        lock(&self.0).tabs.retain(|tab, mark| {
            let live = pairing.tab_agent(&mark.grant).is_some();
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
        marks.act("t1", "b", &pairing, |_| true, |_| ());
        marks.opened("t1", "a", &pairing, |_| true, |_| panic!("no change"));
        assert_eq!(grant(&marks, &pairing, "t1").as_deref(), Some("b"));
        marks.opened("t2", "a", &pairing, |_| true, |_| ());
        assert_eq!(grant(&marks, &pairing, "t2").as_deref(), Some("a"));
    }

    #[test]
    fn a_refused_call_gives_the_tab_back_unless_another_call_took_it() {
        let (marks, pairing) = (Marks::default(), pairing(&["a", "b"]));
        let act = |grant| {
            let acting = marks.act("t1", grant, &pairing, |_| true, |_| ());
            acting.unwrap()
        };
        let shown = || grant(&marks, &pairing, "t1");
        let refused = act("a");
        marks.undo(refused, &pairing, |_| ());
        assert_eq!(shown(), None);

        act("a");
        let refused = act("b");
        marks.undo(refused, &pairing, |_| ());
        assert_eq!(shown().as_deref(), Some("a"));

        // The same agent's later call keeps it, whatever the first came to.
        let refused = act("b");
        act("b");
        marks.undo(refused, &pairing, |_| panic!("no change"));
        assert_eq!(shown().as_deref(), Some("b"));

        // Not back to an agent whose grant ended meanwhile.
        act("a");
        let refused = act("b");
        pairing.revoke("a").unwrap();
        marks.undo(refused, &pairing, |_| ());
        assert_eq!(shown(), None);
    }

    #[test]
    fn a_tab_whose_close_was_lost_goes_with_the_next_mark() {
        let (marks, pairing) = (Marks::default(), pairing(&["a"]));
        marks.act("t1", "a", &pairing, |_| true, |_| ());
        marks.act("t2", "a", &pairing, |tab| tab == "t2", |_| ());
        assert_eq!(grant(&marks, &pairing, "t1"), None);
        let closed = marks.act("t3", "a", &pairing, |tab| tab == "t2", |_| ());
        assert!(closed.is_none());
        assert_eq!(grant(&marks, &pairing, "t3"), None);
    }
}
