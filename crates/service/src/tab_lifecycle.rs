use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use clast_browser_engine::{CloseReason as EngineReason, Context, TabLifecycleEvent};
use clast_browser_protocol::CloseReason;

use crate::{client_tab, lock};

const CLOSED_TABS_KEPT: usize = 64;

type Observer = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, PartialEq)]
pub(crate) struct SharedTab {
    pub(crate) root: String,
    opened_after: u64,
    /// What the person sent before the claim ([`crate::notes::Notes::hand_over`])
    /// stays out of the grant's reach.
    pub(crate) notes_after: u64,
}

#[derive(Default)]
pub(crate) struct Tabs {
    generation: Option<u64>,
    open: Vec<String>,
    closed: VecDeque<(String, CloseReason)>,
    opening_sequence: u64,
    /// Each ancestor and the opening sequence of the next tab on the path.
    ancestors: HashMap<String, Vec<(String, u64)>>,
    on_open: Option<Observer>,
    on_close: Option<Observer>,
}

impl Tabs {
    pub(crate) fn observe(
        tabs: &Arc<Mutex<Self>>,
        context: &impl Context,
        generation: u64,
        epoch: u32,
    ) {
        {
            let mut state = lock(tabs);
            if let Some(old) = state.generation {
                state.end(old);
            }
            state.generation = Some(generation);
        }
        let tabs = tabs.clone();
        context.observe_tabs(Box::new(move |tab, event| {
            let mut state = lock(&tabs);
            if state.generation != Some(generation) {
                return;
            }
            state.record(client_tab(tab.0.clone(), epoch), event);
        }));
    }

    pub(crate) fn record(&mut self, tab: String, event: TabLifecycleEvent) {
        match event {
            TabLifecycleEvent::Opened => {
                // One that slept is open already.
                if !self.is_open(&tab)
                    && let Some(open) = &self.on_open
                {
                    open(&tab);
                }
                self.ancestors.remove(&tab);
                // An app lends a tab again under the name it had.
                self.closed.retain(|(closed, _)| *closed != tab);
                self.open.push(tab);
            }
            TabLifecycleEvent::Closed(reason) => {
                self.open.retain(|id| *id != tab);
                let reason = match reason {
                    EngineReason::Client => CloseReason::Client,
                    EngineReason::Page => CloseReason::Page,
                    EngineReason::Person => CloseReason::Person,
                    EngineReason::Unknown => CloseReason::Unknown,
                };
                self.remember(tab, reason);
            }
        }
    }

    pub(crate) fn end(&mut self, generation: u64) {
        if self.generation == Some(generation) {
            self.generation = None;
            for tab in std::mem::take(&mut self.open) {
                self.remember(tab, CloseReason::BrowserExit);
            }
        }
    }

    /// The browser of `generation` sleeps: its tabs stay open, unloaded,
    /// and the next browser's context is observed on top of them.
    pub(crate) fn sleep(&mut self, generation: u64) {
        if self.generation == Some(generation) {
            self.generation = None;
        }
    }

    fn remember(&mut self, tab: String, reason: CloseReason) {
        if let Some(close) = &self.on_close {
            close(&tab);
        }
        if self.closed.len() == CLOSED_TABS_KEPT
            && let Some((old, _)) = self.closed.pop_front()
            && !self.is_open(&old)
        {
            self.ancestors.remove(&old);
        }
        self.closed.push_back((tab, reason));
    }

    /// `open` runs before the tab counts as open, so what an earlier tab of
    /// that name left can go.
    pub(crate) fn on_open(&mut self, open: Observer) {
        self.on_open = Some(open);
    }

    pub(crate) fn on_close(&mut self, close: Observer) {
        self.on_close = Some(close);
    }

    /// Copies the opener's lineage while both tabs are live, so closing an
    /// intermediate tab does not orphan its descendants.
    pub(crate) fn opened_from(&mut self, tab: &str, opener: &str) {
        if tab != opener && self.is_open(tab) && self.is_open(opener) {
            let mut ancestors = self.ancestors.get(opener).cloned().unwrap_or_default();
            self.opening_sequence += 1;
            ancestors.push((opener.to_owned(), self.opening_sequence));
            self.ancestors.insert(tab.to_owned(), ancestors);
        }
    }

    pub(crate) fn share_scope(&self, root: &str) -> SharedTab {
        SharedTab {
            root: root.to_owned(),
            opened_after: self.opening_sequence,
            notes_after: 0,
        }
    }

    pub(crate) fn within(&self, share: &SharedTab, tab: &str) -> bool {
        tab == share.root
            || self.ancestors.get(tab).is_some_and(|path| {
                path.iter()
                    .any(|(opener, opened)| opener == &share.root && *opened > share.opened_after)
            })
    }

    /// The engine saw a client's close; the service knows that client was
    /// the person, through the shell holding the host token. One open now
    /// was lent again since: engines report a close before they answer it.
    pub(crate) fn closed_by_person(&mut self, tab: &str) {
        if self.is_open(tab) {
            return;
        }
        match self.closed.iter_mut().find(|(id, _)| id == tab) {
            Some((_, reason)) => *reason = CloseReason::Person,
            None => self.remember(tab.to_owned(), CloseReason::Person),
        }
    }

    pub(crate) fn reason(&self, tab: &str) -> Option<CloseReason> {
        self.closed
            .iter()
            .find_map(|(id, reason)| (id == tab).then_some(*reason))
    }

    pub(crate) fn count(&self) -> usize {
        self.open.len()
    }

    /// The open tabs' addresses, in the order they opened.
    pub(crate) fn open(&self) -> &[String] {
        &self.open
    }

    pub(crate) fn is_open(&self, tab: &str) -> bool {
        self.open.iter().any(|id| id == tab)
    }

    pub(crate) fn contains(&self, tab: &str) -> bool {
        self.open.iter().any(|id| id == tab) || self.reason(tab).is_some()
    }
}
