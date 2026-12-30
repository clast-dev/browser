//! Where the person's own tabs are on their way to.

use std::collections::HashMap;
use std::time::Duration;

use clast_browser_sdk::{Event, Tab};
use tokio::time::Instant;

use super::saved_tabs::BLANK;
use crate::{Frame, TabRow};

/// Chromium shows a page of its own for one that did not load.
pub(super) fn is_error_page(url: &str) -> bool {
    url.starts_with("chrome-error:")
}

/// How long the browser may take to set out for an address. A stuck page or an
/// open dialog can keep it from that for good, and the tab stays where it is.
const SETS_OUT_WITHIN: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Headings {
    /// Where each tab last set out for, by id.
    started: HashMap<String, String>,
    /// Where the person sent each tab, until its page came or did not.
    entered: HashMap<String, Entered>,
    /// The tabs with an error page, by id.
    failed: HashMap<String, Failure>,
    /// How many error pages there were.
    failures: u64,
}

struct Failure {
    number: u64,
    /// The address whose page did not load.
    url: String,
    /// Why, for the person, once that is known.
    why: Option<String>,
}

struct Entered {
    url: String,
    way: Way,
    since: Instant,
    /// What the person entered before it, for which the browser has yet to set
    /// out as well.
    before: Vec<String>,
}

#[derive(PartialEq)]
enum Way {
    /// The browser has yet to set out for it. What it says of the tab until
    /// then is of an earlier load.
    Ahead,
    SetOut,
    /// The page went somewhere else since.
    Elsewhere,
}

impl Entered {
    fn set_out(&mut self, url: &str) {
        if self.url == url {
            self.way = Way::SetOut;
            self.before.clear();
        } else if self.way == Way::Ahead
            && let Some(at) = self.before.iter().position(|before| before == url)
        {
            self.before.drain(..=at);
        } else {
            self.way = Way::Elsewhere;
        }
    }
}

impl Headings {
    /// The person sends `tab` to `url`, or without one stops it or moves
    /// through its history.
    pub fn enter(&mut self, tab: Tab, url: Option<String>) {
        match url.filter(|url| url != BLANK) {
            Some(url) => {
                let last = self.entered.remove(&tab.0);
                let last = last.filter(|last| last.way == Way::Ahead);
                let before = last.map_or_else(Vec::new, |mut last| {
                    last.before.push(last.url);
                    last.before
                });
                let way = Way::Ahead;
                let since = Instant::now();
                let entered = Entered {
                    url,
                    way,
                    since,
                    before,
                };
                self.entered.insert(tab.0, entered);
            }
            None => drop(self.entered.remove(&tab.0)),
        }
    }

    pub fn follow(&mut self, event: &Event) {
        match event {
            Event::NavigationStarted { tab, url } if !is_error_page(url) => {
                if let Some(entered) = self.entered.get_mut(tab) {
                    entered.set_out(url);
                }
                self.started.insert(tab.clone(), url.clone());
            }
            Event::NavigationCommitted { tab, .. } | Event::NavigationFailed { tab, .. } => {
                if let Event::NavigationCommitted { url, .. } = event {
                    self.commit(tab, url);
                }
                let ahead = |entered: &Entered| entered.way == Way::Ahead;
                if !self.entered.get(tab).is_some_and(ahead) {
                    self.entered.remove(tab);
                }
            }
            // A move within the page is no load.
            Event::UrlChanged { tab, url } => {
                let there = |entered: &Entered| entered.way == Way::Ahead && entered.url == *url;
                if self.entered.get(tab).is_some_and(there) {
                    self.entered.remove(tab);
                }
            }
            Event::TabClosed { tab } => {
                self.started.remove(tab);
                self.entered.remove(tab);
                self.failed.remove(tab);
            }
            _ => {}
        }
    }

    fn commit(&mut self, tab: &str, url: &str) {
        if !is_error_page(url) {
            self.failed.remove(tab);
            return;
        }
        self.failures += 1;
        let failure = Failure {
            number: self.failures,
            url: self.started.get(tab).cloned().unwrap_or_default(),
            why: None,
        };
        self.failed.insert(tab.to_owned(), failure);
    }

    /// The error page of `tab`: its number for [`Self::explain`], and the
    /// address it stands for.
    pub fn failure(&self, tab: &Tab) -> Option<(u64, &str)> {
        let failure = self.failed.get(&tab.0)?;
        Some((failure.number, &failure.url))
    }

    /// The tab can have another page by now.
    pub fn explain(&mut self, tab: &Tab, number: u64, why: String) {
        let failure = self.failed.get_mut(&tab.0);
        if let Some(failure) = failure.filter(|failure| failure.number == number) {
            failure.why = Some(why);
        }
    }

    pub fn why_failed(&self, tab: &Tab) -> Option<&str> {
        self.failed.get(&tab.0)?.why.as_deref()
    }

    /// When [`Self::give_up`] has something to do.
    pub fn due(&self) -> Option<Instant> {
        let ahead = self.entered.values().filter(|to| to.way == Way::Ahead);
        ahead.map(|to| to.since + SETS_OUT_WITHIN).min()
    }

    /// Forgets the addresses that the browser did not set out for by `now`.
    pub fn give_up(&mut self, now: Instant) {
        self.entered
            .retain(|_, to| to.way != Way::Ahead || to.since + SETS_OUT_WITHIN > now);
    }

    pub fn started(&self, tab: &Tab) -> Option<&str> {
        self.started.get(&tab.0).map(String::as_str)
    }

    /// Where the person sent `tab`, while its page has yet to come.
    pub fn entered(&self, tab: &Tab) -> Option<&str> {
        let entered = self.entered.get(&tab.0)?;
        (entered.way != Way::Elsewhere).then_some(&entered.url)
    }

    /// The address of the page that `row` will have, as far as known.
    pub fn next(&self, row: &TabRow) -> Option<&str> {
        let started = || self.started(&row.tab);
        let first = row.loading && row.url == BLANK;
        self.entered(&row.tab)
            .or_else(|| started().filter(|_| first))
    }
}

/// `frame` as the window shows it: a tab that loads what the person entered
/// has that address, and no longer the one of the page it still shows.
pub(super) fn heading(mut frame: Frame, headings: &Headings) -> Frame {
    for row in frame.tabs.tabs_mut() {
        if row.loading
            && row.url != BLANK
            && let Some(url) = headings.entered(&row.tab)
        {
            row.url = url.to_owned();
        }
    }
    frame
}

#[cfg(test)]
impl Headings {
    pub fn of(started: &[(&str, &str)]) -> Self {
        let mut headings = Self::default();
        for (tab, url) in started {
            headings.follow(&Event::NavigationStarted {
                tab: (*tab).into(),
                url: (*url).into(),
            });
        }
        headings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "https://one.test/";
    const TWO: &str = "https://two.test/";

    #[test]
    fn a_reason_counts_for_its_own_error_page_alone() {
        let tab = Tab("t1".into());
        let mut headings = Headings::of(&[("t1", ONE)]);
        let commit = |headings: &mut Headings, url: &str| {
            let (id, url) = (tab.0.clone(), url.to_owned());
            headings.follow(&Event::NavigationCommitted { tab: id, url });
        };
        let error = "chrome-error://chromewebdata/";
        commit(&mut headings, error);
        let (first, url) = headings.failure(&tab).unwrap();
        assert_eq!(url, ONE);
        // The same address again.
        commit(&mut headings, error);
        let (second, _) = headings.failure(&tab).unwrap();
        headings.explain(&tab, second, "refused".into());
        headings.explain(&tab, first, "reset".into());
        assert_eq!(headings.why_failed(&tab), Some("refused"));
        // An answer without a page leaves the error page there.
        for url in [TWO, "https://two.test/next"] {
            let (id, url) = (tab.0.clone(), url.to_owned());
            let (tab, to) = (id.clone(), url.clone());
            headings.follow(&Event::NavigationStarted { tab: id, url });
            headings.follow(&Event::NavigationFailed { tab, url: to });
        }
        assert_eq!(headings.why_failed(&tab), Some("refused"));
        assert_eq!(headings.failure(&tab), Some((second, ONE)));
        commit(&mut headings, TWO);
        assert_eq!(headings.failure(&tab), None);
    }

    #[test]
    fn an_address_that_no_load_starts_for_counts_for_a_while() {
        let tab = |id: &str| Tab(id.into());
        let mut headings = Headings::default();
        for id in ["t1", "t2"] {
            headings.enter(tab(id), Some(ONE.into()));
        }
        let (id, url) = ("t2".to_owned(), ONE.to_owned());
        headings.follow(&Event::NavigationStarted { tab: id, url });
        let due = headings.due().unwrap();
        headings.give_up(due - Duration::from_millis(1));
        assert_eq!(headings.entered(&tab("t1")), Some(ONE));
        headings.give_up(due);
        assert_eq!(headings.entered(&tab("t1")), None);
        assert_eq!(headings.entered(&tab("t2")), Some(ONE), "a slow server");
        assert_eq!(headings.due(), None);
    }

    #[test]
    fn an_address_counts_until_its_own_page_came_or_did_not() {
        let tab = Tab("t1".into());
        let id = || "t1".to_owned();
        let started = |url: &str| Event::NavigationStarted {
            tab: id(),
            url: url.into(),
        };
        let committed = |url: &str| Event::NavigationCommitted {
            tab: id(),
            url: url.into(),
        };
        let failed = |url: &str| Event::NavigationFailed {
            tab: id(),
            url: url.into(),
        };
        let left = |events: &[Event]| {
            let mut headings = Headings::of(&[("t1", ONE)]);
            headings.enter(tab.clone(), Some(TWO.into()));
            events.iter().for_each(|event| headings.follow(event));
            headings.entered(&tab).is_some()
        };
        assert!(left(&[]));
        // The load before it ends.
        assert!(left(&[committed(ONE)]));
        assert!(left(&[failed(ONE)]));
        assert!(left(&[committed(ONE), started(TWO)]));
        // A server can send it on.
        assert!(!left(&[started(TWO), committed("https://two.test/home")]));
        assert!(!left(&[started(TWO), failed(TWO)]));
        assert!(!left(&[
            started(TWO),
            committed("chrome-error://chromewebdata/")
        ]));
        assert!(!left(&[started(ONE)]), "the page went elsewhere");
        assert!(!left(&[Event::TabClosed { tab: id() }]));

        // The page moves to a fragment, which is no load.
        let moved = |url: &str| Event::UrlChanged {
            tab: id(),
            url: url.into(),
        };
        assert!(!left(&[moved(TWO)]));
        assert!(left(&[moved("https://two.test/#a")]), "the one before");
        assert!(left(&[started(TWO), moved(TWO)]));

        // The browser says only now that it set out for the one before.
        let mut headings = Headings::default();
        for url in [ONE, TWO] {
            headings.enter(tab.clone(), Some(url.into()));
        }
        for event in [started(ONE), committed(ONE), started(TWO)] {
            headings.follow(&event);
            assert_eq!(headings.entered(&tab), Some(TWO));
        }
        headings.follow(&started(ONE));
        assert_eq!(headings.entered(&tab), None);

        let mut headings = Headings::default();
        for url in [None, Some(BLANK.to_owned())] {
            headings.enter(tab.clone(), Some(ONE.into()));
            headings.enter(tab.clone(), url);
            assert_eq!(headings.entered(&tab), None);
        }
    }
}
