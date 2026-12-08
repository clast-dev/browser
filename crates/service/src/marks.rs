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

/// The grant that marks each tab, by the tab id clients use.
#[derive(Default)]
pub(crate) struct Marks(Mutex<HashMap<String, String>>);

impl Marks {
    /// `grant` opened `tab` or acts in it. `open` is asked under the lock: a
    /// tab open then has its close, and so its [`Marks::close`], still ahead.
    pub(crate) fn set(
        &self,
        tab: &str,
        grant: &str,
        pairing: &Pairing,
        open: impl FnOnce() -> bool,
        publish: impl FnOnce(Event),
    ) {
        let mut marks = lock(&self.0);
        if marks.get(tab).is_some_and(|marked| marked == grant) || !open() {
            return;
        }
        // Gone when the grant ended while its call ran.
        let Some(agent) = pairing.tab_agent(grant) else {
            return;
        };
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
