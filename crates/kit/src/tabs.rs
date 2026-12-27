//! The open tabs of one workspace, as a browser window shows them (#531).
//!
//! [`Tabs`] is the list: what is open, which tab is shown, what loads and
//! what the browser's end left behind. [`TabSession`] keeps one current
//! over a connection to the service and carries out what the person does
//! with a tab. A window that only reads can keep a [`Tabs`] itself, from
//! [`Tabs::replace`] and [`Tabs::apply`].
//!
//! [`TabControl`] is how a window controls tabs of any kind, those of a
//! service or its own.
//!
//! Two things connect from outside. An app that hosts pages in views of its
//! own hands the session a [`PageHost`]. A feature that keeps something per
//! tab, as notes do, reads the same events and the listings the session
//! returns.

mod control;
mod session;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use clast_browser_sdk::{Event, LoadState, Notice, Tab, TabAgent, TabSummary};

pub use control::{
    Abilities, Ability, ControlError, SessionTabs, Surface, TabChange, TabCommand, TabControl,
};
pub use session::{TabEvent, TabSession};

/// Where a person sends a tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load {
    Address(String),
    Back,
    Forward,
    Reload,
}

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Whether the page at this address may sleep.
pub type MaySleep = Box<dyn FnOnce(&str) -> bool + Send>;

/// An app that shows a workspace's pages in views of its own.
pub trait PageHost: Send + Sync + 'static {
    /// Whether the tab's page is unloaded, with a picture in its place.
    fn asleep(&self, tab: &Tab) -> bool;

    /// Loads a page in a tab the person holds. The session keeps its
    /// connection free for a stop meanwhile. The error is shown on the tab.
    ///
    /// The app also reports what the page does, like a click on a link, as
    /// the workspace's events: the tab's address, title and history come
    /// only from there. The session drops this future to give the load up,
    /// and a stop or close that follows must not wait behind it.
    fn navigate<'a>(&'a self, tab: &'a Tab, load: Load) -> HostFuture<'a, Result<(), String>>;

    /// Puts the tab to sleep if nobody has used it since `found_idle` and
    /// `may_sleep` accepts its address as the page would unload.
    fn sleep_if_idle<'a>(
        &'a self,
        tab: &'a Tab,
        found_idle: Instant,
        may_sleep: MaySleep,
    ) -> HostFuture<'a, ()>;
}

/// One open tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabRow {
    pub tab: Tab,
    pub url: String,
    pub title: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
    pub held_by_you: bool,
    /// The joined agent that opened this tab or last acted in it.
    pub agent: Option<TabAgent>,
    /// The agents that have this tab from a code, as last listed.
    pub shared_with: Vec<TabAgent>,
    pub navigation_error: Option<String>,
    /// `loading` as the browser reports it, without this window's own loads.
    browser_loading: bool,
}

impl TabRow {
    /// A tab that shows no page yet.
    pub fn new(tab: Tab) -> Self {
        Self {
            tab,
            url: "about:blank".into(),
            title: String::new(),
            can_go_back: false,
            can_go_forward: false,
            loading: false,
            held_by_you: false,
            agent: None,
            shared_with: Vec::new(),
            navigation_error: None,
            browser_loading: false,
        }
    }

    /// Those with a code for the tab, and the one that acted last.
    pub fn agents(&self) -> impl Iterator<Item = &TabAgent> {
        let shared = |agent: &&TabAgent| self.shared_with.iter().any(|a| a.grant == agent.grant);
        let other = self.agent.as_ref().filter(|agent| !shared(agent));
        self.shared_with.iter().chain(other)
    }

    fn set_browser_loading(&mut self, loading: bool) {
        self.browser_loading = loading;
        self.loading = loading;
    }
}

impl From<TabSummary> for TabRow {
    fn from(tab: TabSummary) -> Self {
        Self {
            url: tab.url,
            title: tab.title.text,
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
            agent: tab.agent,
            shared_with: tab.shared_with,
            ..Self::new(tab.tab)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tabs {
    tabs: Vec<TabRow>,
    active: Option<Tab>,
    browser_exit: Option<bool>,
    reloaded: Option<String>,
    /// Agents of tabs whose mark arrived before their `tab_opened`: the
    /// service sends a mark directly, but tab events through the engine's
    /// forwarder (Codex on #839).
    early_agents: HashMap<String, TabAgent>,
}

impl Tabs {
    pub fn tabs(&self) -> &[TabRow] {
        &self.tabs
    }

    pub fn tabs_mut(&mut self) -> &mut [TabRow] {
        &mut self.tabs
    }

    pub fn get(&self, tab: &Tab) -> Option<&TabRow> {
        self.tabs.iter().find(|open| open.tab == *tab)
    }

    pub fn tab_mut(&mut self, id: &str) -> Option<&mut TabRow> {
        self.tabs.iter_mut().find(|tab| tab.tab.0 == id)
    }

    /// The tab the window shows.
    pub fn active(&self) -> Option<&TabRow> {
        self.get(self.active.as_ref()?)
    }

    /// Shows `tab`. False, and nothing changes, when it is not open.
    pub fn select(&mut self, tab: &Tab) -> bool {
        if self.get(tab).is_none() {
            return false;
        }
        self.show(tab.clone());
        true
    }

    /// Shows a tab the service knows, even if its `tab_opened` is still on
    /// the way.
    fn show(&mut self, tab: Tab) {
        self.reloaded = None;
        self.active = Some(tab);
    }

    pub fn shows_new_tab(&self) -> bool {
        self.active()
            .is_some_and(|tab| tab.url == "about:blank" && !tab.loading)
    }

    /// Whether the browser reloaded the shown tab's page by itself, and the
    /// person has not moved on.
    pub fn active_reloaded(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|tab| Some(&tab.0) == self.reloaded.as_ref())
    }

    /// The browser ended and no tab opened since: whether it crashed.
    pub fn browser_exit(&self) -> Option<bool> {
        self.browser_exit
    }

    /// Adds a tab, and shows it if none is shown.
    pub fn opened(&mut self, tab: Tab) {
        self.browser_exit = None;
        if self.get(&tab).is_none() {
            self.tabs.push(TabRow {
                agent: self.early_agents.remove(&tab.0),
                ..TabRow::new(tab.clone())
            });
        }
        self.active.get_or_insert(tab);
    }

    fn closed(&mut self, id: &str) {
        self.early_agents.remove(id);
        if let Some(index) = self.tabs.iter().position(|tab| tab.tab.0 == id) {
            let removed = self.tabs.remove(index);
            if self.active.as_ref() == Some(&removed.tab) {
                self.active = self
                    .tabs
                    .get(index)
                    .or_else(|| self.tabs.last())
                    .map(|tab| tab.tab.clone());
            }
        }
    }

    /// Takes the service's list. What only this window knows of a tab, such
    /// as a load it started, stays.
    pub fn replace(&mut self, tabs: Vec<TabSummary>) {
        // The listing carries every agent.
        self.early_agents.clear();
        if !tabs.is_empty() {
            self.browser_exit = None;
        }
        let previous = std::mem::take(&mut self.tabs);
        self.tabs = tabs
            .into_iter()
            .map(|summary| {
                let mut tab = TabRow::from(summary);
                if let Some(old) = previous.iter().find(|old| old.tab == tab.tab) {
                    tab.loading = old.loading;
                    tab.held_by_you = old.held_by_you;
                    tab.browser_loading = old.browser_loading;
                    tab.navigation_error.clone_from(&old.navigation_error);
                }
                tab
            })
            .collect();
        if self.active().is_none() {
            self.active = self.tabs.first().map(|tab| tab.tab.clone());
        }
    }

    /// Takes only who has each tab from the service's list. The tabs that
    /// opened or closed since are left to their events.
    pub(crate) fn share(&mut self, listing: Vec<TabSummary>) {
        let mut listed: HashMap<_, _> = (listing.into_iter())
            .map(|tab| (tab.tab.0, tab.shared_with))
            .collect();
        for row in &mut self.tabs {
            row.shared_with = listed.remove(&row.tab.0).unwrap_or_default();
        }
    }

    /// Follows an event of the workspace. [`Event::Lagged`] changes nothing:
    /// it calls for [`Self::replace`].
    pub fn apply(&mut self, event: &Event) {
        match event {
            Event::TabOpened { tab, .. } => self.opened(Tab(tab.clone())),
            Event::TabClosed { tab } => self.closed(tab),
            Event::NavigationStarted { tab, .. } => {
                if self.reloaded.as_ref() == Some(tab) {
                    self.reloaded = None;
                }
                if let Some(tab) = self.tab_mut(tab) {
                    tab.set_browser_loading(true);
                }
            }
            Event::NavigationCommitted { tab, url } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.url.clone_from(url);
                    tab.navigation_error = None;
                }
            }
            Event::LoadState { tab, state } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.set_browser_loading(*state != LoadState::Complete);
                }
            }
            Event::NavigationFailed { tab, .. } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.set_browser_loading(false);
                }
            }
            Event::UrlChanged { tab, url } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.url.clone_from(url);
                }
            }
            Event::TitleChanged { tab, title, .. } => {
                if let Some(tab) = self.tab_mut(tab) {
                    tab.title.clone_from(&title.text);
                }
            }
            Event::TabAgent { tab: id, agent } => {
                if let Some(tab) = self.tab_mut(id) {
                    tab.agent.clone_from(agent);
                } else if let Some(agent) = agent {
                    self.early_agents.insert(id.clone(), agent.clone());
                } else {
                    self.early_agents.remove(id);
                }
            }
            Event::BrowserExited { crashed } => {
                self.early_agents.clear();
                self.tabs.clear();
                self.active = None;
                self.browser_exit = Some(*crashed);
            }
            Event::Notice {
                notice: Notice::Reloaded { tab, .. },
            } if self.active.as_ref().is_some_and(|active| active.0 == *tab) => {
                self.reloaded = Some(tab.clone());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_loading_events_update_only_their_tab() {
        let mut tabs = Tabs::default();
        let active = Tab("active".into());
        let background = Tab("background".into());
        tabs.opened(active);
        tabs.opened(background.clone());

        for (state, loading) in [
            (LoadState::Loading, true),
            (LoadState::Interactive, true),
            (LoadState::Complete, false),
        ] {
            tabs.apply(&Event::LoadState {
                tab: background.0.clone(),
                state,
            });
            assert_eq!(tabs.tabs()[1].loading, loading, "{state:?}");
            assert!(!tabs.active().unwrap().loading);
        }

        let url = "https://example.com/".to_owned();
        tabs.apply(&Event::NavigationStarted {
            tab: background.0.clone(),
            url: url.clone(),
        });
        assert!(tabs.tabs()[1].loading);
        tabs.apply(&Event::NavigationFailed {
            tab: background.0,
            url,
        });
        assert!(!tabs.tabs()[1].loading);
        assert!(tabs.tabs()[1].navigation_error.is_none());
    }

    #[test]
    fn a_joined_agents_mark_follows_its_tab() {
        let event = |tab: &str, grant: Option<&str>| Event::TabAgent {
            tab: tab.into(),
            agent: grant.map(|grant| TabAgent {
                grant: grant.into(),
                name: "Claude Code".into(),
                mark: clast_browser_sdk::AgentMark {
                    color: 1,
                    glyph: "CC".into(),
                },
            }),
        };
        let grant = |tabs: &Tabs, tab: usize| {
            let agent = tabs.tabs()[tab].agent.as_ref();
            agent.map(|agent| agent.grant.clone())
        };
        let opened = |tab: &str| Event::TabOpened {
            tab: tab.into(),
            identity: None,
        };
        let mut tabs = Tabs::default();
        tabs.apply(&opened("yours"));
        // The mark of a tab's opener can arrive before its `tab_opened`.
        tabs.apply(&event("agents", Some("g1")));
        assert_eq!(tabs.tabs().len(), 1, "a mark never opens a tab");
        tabs.apply(&opened("agents"));
        assert_eq!(grant(&tabs, 0), None);
        assert_eq!(grant(&tabs, 1).as_deref(), Some("g1"));
        tabs.apply(&event("agents", Some("g2")));
        assert_eq!(grant(&tabs, 1).as_deref(), Some("g2"));
        tabs.apply(&event("agents", None));
        assert_eq!(grant(&tabs, 1), None);
        // One whose grant ends, or whose tab closes, before the open.
        for end in [
            event("gone", None),
            Event::TabClosed { tab: "gone".into() },
            Event::BrowserExited { crashed: false },
        ] {
            tabs.apply(&event("gone", Some("g1")));
            tabs.apply(&end);
            tabs.apply(&opened("gone"));
            assert_eq!(tabs.tabs().last().unwrap().agent, None, "{end:?}");
            tabs.apply(&Event::TabClosed { tab: "gone".into() });
        }
    }

    #[test]
    fn navigation_commit_clears_only_its_tabs_error() {
        let mut tabs = Tabs::default();
        for id in ["active", "background"] {
            tabs.opened(Tab(id.into()));
            tabs.tab_mut(id).unwrap().navigation_error = Some("Earlier failure".into());
        }

        tabs.apply(&Event::NavigationCommitted {
            tab: "background".into(),
            url: "https://example.com/".into(),
        });

        assert_eq!(
            tabs.active().unwrap().navigation_error.as_deref(),
            Some("Earlier failure")
        );
        let background = tabs.tab_mut("background").unwrap();
        assert_eq!(background.url, "https://example.com/");
        assert!(background.navigation_error.is_none());
    }

    #[test]
    fn navigation_commit_does_not_imply_a_load_is_in_progress() {
        let mut tabs = Tabs::default();
        let tab = Tab("hosted".into());
        tabs.opened(tab.clone());
        let commit = Event::NavigationCommitted {
            tab: tab.0.clone(),
            url: "https://example.com/".into(),
        };

        tabs.apply(&commit);
        assert!(!tabs.active().unwrap().loading);
        tabs.apply(&Event::NavigationStarted {
            tab: tab.0,
            url: "https://example.com/next".into(),
        });
        tabs.apply(&commit);
        assert!(tabs.active().unwrap().loading);
    }

    #[test]
    fn a_browsers_exit_is_known_until_a_new_tab_opens() {
        for crashed in [false, true] {
            let mut tabs = Tabs::default();
            tabs.opened(Tab("old".into()));
            tabs.apply(&Event::BrowserExited { crashed });
            assert!(tabs.tabs().is_empty());
            assert!(tabs.active().is_none());
            assert_eq!(tabs.browser_exit(), Some(crashed));

            tabs.opened(Tab("new".into()));
            assert_eq!(tabs.active().unwrap().tab.0, "new");
            assert_eq!(tabs.browser_exit(), None);
        }
    }

    #[test]
    fn closing_the_shown_tab_shows_its_neighbour() {
        let mut tabs = Tabs::default();
        for id in ["a", "b", "c"] {
            tabs.opened(Tab(id.into()));
        }
        assert!(tabs.select(&Tab("b".into())));
        assert!(!tabs.select(&Tab("gone".into())), "not an open tab");
        for (closed, shown) in [("b", Some("c")), ("c", Some("a")), ("a", None)] {
            tabs.apply(&Event::TabClosed { tab: closed.into() });
            assert_eq!(tabs.active().map(|tab| tab.tab.0.as_str()), shown);
        }
    }

    #[test]
    fn a_reload_is_reported_only_on_the_shown_tab_until_the_person_moves_on() {
        let mut tabs = Tabs::default();
        for id in ["shown", "other"] {
            tabs.opened(Tab(id.into()));
        }
        let reloaded = Event::Notice {
            notice: Notice::Reloaded {
                tab: "shown".into(),
                url: "https://example.com/".into(),
            },
        };
        tabs.apply(&reloaded);
        assert!(tabs.active_reloaded());
        tabs.select(&Tab("other".into()));
        assert!(!tabs.active_reloaded());
        tabs.apply(&reloaded);
        assert!(!tabs.active_reloaded(), "a tab in the background");
    }
}
