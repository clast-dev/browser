use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use clast_browser_engine::{CloseReason as EngineReason, Context, TabLifecycleEvent};
use clast_browser_protocol::CloseReason;

use crate::{client_tab, lock};

const CLOSED_TABS_KEPT: usize = 64;

#[derive(Default)]
pub(crate) struct Tabs {
    generation: Option<u64>,
    open: Vec<String>,
    closed: VecDeque<(String, CloseReason)>,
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
            let tab = client_tab(tab.0.clone(), epoch);
            match event {
                TabLifecycleEvent::Opened => state.open.push(tab),
                TabLifecycleEvent::Closed(reason) => {
                    state.open.retain(|id| *id != tab);
                    let reason = match reason {
                        EngineReason::Client => CloseReason::Client,
                        EngineReason::Page => CloseReason::Page,
                        EngineReason::Person => CloseReason::Person,
                        EngineReason::Unknown => CloseReason::Unknown,
                    };
                    state.remember(tab, reason);
                }
            }
        }));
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
        if self.closed.len() == CLOSED_TABS_KEPT {
            self.closed.pop_front();
        }
        self.closed.push_back((tab, reason));
    }

    /// The engine saw a client's close; the service knows that client was
    /// the person, through the shell holding the host token.
    pub(crate) fn closed_by_person(&mut self, tab: &str) {
        self.open.retain(|id| id != tab);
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
