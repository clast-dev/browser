use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use clast_browser_sdk::{Note, NoteStatus, Tab};
use url::{Host, Url};

use crate::FrameTab;

pub(crate) struct IdleTabs {
    timeout: Duration,
    active: Option<Tab>,
    last_active: HashMap<String, Instant>,
    retry_after: HashMap<String, Instant>,
    /// When an agent last acted in a tab, shown or not.
    agents: HashMap<String, Instant>,
}

/// How long after an agent's action memory pressure leaves a tab loaded.
const AGENT_AT_WORK: Duration = Duration::from_secs(60);

impl IdleTabs {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            active: None,
            last_active: HashMap::new(),
            retry_after: HashMap::new(),
            agents: HashMap::new(),
        }
    }

    /// Holds back tabs a sweep has just tried, so a tab that stays exempt
    /// (open notes, media) is not retried on every tick. The idle order
    /// for memory pressure is unchanged.
    pub(crate) fn attempted(&mut self, tabs: &[Tab], now: Instant) {
        // A timeout too large for an Instant never comes due, so there is
        // nothing to hold back.
        let Some(at) = now.checked_add(self.timeout) else {
            return;
        };
        for tab in tabs {
            self.retry_after.insert(tab.0.clone(), at);
        }
    }

    pub(crate) fn observe(&mut self, tabs: &[FrameTab], active: Option<&Tab>, now: Instant) {
        if self.active.as_ref() != active {
            if let Some(previous) = self.active.take() {
                self.touched(&previous, now);
            }
            self.active = active.cloned();
        }
        for tab in tabs {
            self.last_active.entry(tab.tab.0.clone()).or_insert(now);
        }
        if self.last_active.len() > tabs.len() {
            let live: HashSet<_> = tabs.iter().map(|tab| tab.tab.0.as_str()).collect();
            self.last_active.retain(|id, _| live.contains(id.as_str()));
            self.retry_after.retain(|id, _| live.contains(id.as_str()));
            self.agents.retain(|id, _| live.contains(id.as_str()));
        }
    }

    pub(crate) fn touched(&mut self, tab: &Tab, now: Instant) {
        self.last_active.insert(tab.0.clone(), now);
    }

    /// An agent acted in `tab` at `at`: its idle clock starts over.
    pub(crate) fn agent_acted(&mut self, tab: &Tab, at: Instant) {
        self.agents.insert(tab.0.clone(), at);
        if let Some(last) = self.last_active.get_mut(&tab.0) {
            *last = at.max(*last);
        }
    }

    pub(crate) fn candidates(&self, tabs: &[FrameTab], now: Instant, pressure: bool) -> Vec<Tab> {
        if self.timeout.is_zero() {
            return Vec::new();
        }
        let mut candidates: Vec<_> = tabs
            .iter()
            .filter(|tab| {
                Some(&tab.tab) != self.active.as_ref() && !tab.loading && !local(&tab.url)
            })
            .filter_map(|tab| self.last_active.get(&tab.tab.0).map(|last| (last, tab)))
            .filter(|(last, tab)| {
                let at_work = self
                    .agents
                    .get(&tab.tab.0)
                    .is_some_and(|at| now.duration_since(*at) < AGENT_AT_WORK);
                (pressure && !at_work)
                    || (now.duration_since(**last) >= self.timeout
                        && self.retry_after.get(&tab.tab.0).is_none_or(|at| now >= *at))
            })
            .collect();
        candidates.sort_by_key(|(last, _)| *last);
        candidates
            .into_iter()
            .map(|(_, tab)| tab.tab.clone())
            .collect()
    }
}

pub(crate) fn local(address: &str) -> bool {
    let Ok(url) = Url::parse(address) else {
        return false;
    };
    match url.host() {
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.');
            domain == "localhost" || domain.ends_with(".localhost")
        }
        Some(Host::Ipv4(address)) => address.is_loopback() || address.is_unspecified(),
        // IPv4-mapped loopback stays sleepable: the native tests reach their
        // loopback fixture through it as a non-exempt address.
        Some(Host::Ipv6(address)) => address.is_loopback() || address.is_unspecified(),
        None => false,
    }
}

pub(crate) fn has_open_note(notes: &[Note], tab: &Tab) -> bool {
    notes
        .iter()
        .any(|note| note.tab == tab.0 && note.status != NoteStatus::Resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_starts_when_a_tab_leaves_the_foreground() {
        let start = Instant::now();
        let mut idle = IdleTabs::new(Duration::from_secs(10));
        let tabs = [tab("a"), tab("b")];
        idle.observe(&tabs, Some(&tabs[0].tab), start);
        let switched = start + Duration::from_secs(30);
        idle.observe(&tabs, Some(&tabs[1].tab), switched);
        assert!(idle.candidates(&tabs, switched, false).is_empty());
        assert_eq!(
            idle.candidates(&tabs, switched + Duration::from_secs(10), false),
            [Tab("a".into())]
        );
    }

    #[test]
    fn a_background_tab_an_agent_works_in_is_not_idle() {
        let start = Instant::now();
        let mut idle = IdleTabs::new(Duration::from_secs(660));
        let tabs = [tab("a"), tab("b")];
        idle.observe(&tabs, Some(&tabs[0].tab), start);
        let acted = start + Duration::from_secs(600);
        idle.agent_acted(&tabs[1].tab, acted);
        let b = [Tab("b".into())];
        let after = |seconds| acted + Duration::from_secs(seconds);
        assert!(idle.candidates(&tabs, after(659), false).is_empty());
        assert_eq!(idle.candidates(&tabs, after(660), false), b);
        assert!(idle.candidates(&tabs, after(59), true).is_empty());
        assert_eq!(idle.candidates(&tabs, after(60), true), b);
    }

    #[test]
    fn simulated_memory_pressure_sleeps_oldest_idle_first_and_protects_active() {
        let start = Instant::now();
        let mut idle = IdleTabs::new(Duration::from_secs(660));
        let tabs = [tab("a"), tab("b"), tab("c")];
        idle.observe(&tabs, Some(&tabs[1].tab), start);
        idle.observe(&tabs, Some(&tabs[0].tab), start + Duration::from_secs(1));
        let now = start + Duration::from_secs(2);
        assert!(idle.candidates(&tabs, now, false).is_empty());
        assert_eq!(
            idle.candidates(&tabs, now, true),
            [tabs[2].tab.clone(), tabs[1].tab.clone()]
        );
    }

    #[test]
    fn an_attempted_tab_waits_a_full_timeout_before_the_next_try() {
        let start = Instant::now();
        let timeout = Duration::from_secs(10);
        let mut idle = IdleTabs::new(timeout);
        let tabs = [tab("exempt"), tab("other")];
        idle.observe(&tabs, Some(&tabs[1].tab), start);
        let due = start + timeout;
        let candidates = idle.candidates(&tabs, due, false);
        assert_eq!(candidates, [tabs[0].tab.clone()]);
        idle.attempted(&candidates, due);
        let next_tick = due + Duration::from_secs(5);
        assert!(idle.candidates(&tabs, next_tick, false).is_empty());
        assert_eq!(
            idle.candidates(&tabs, next_tick, true),
            [tabs[0].tab.clone()]
        );
        assert_eq!(
            idle.candidates(&tabs, due + timeout, false),
            [tabs[0].tab.clone()]
        );
    }

    #[test]
    fn zero_disables_timeout_and_memory_pressure_sleep() {
        let now = Instant::now();
        let mut idle = IdleTabs::new(Duration::ZERO);
        let tabs = [tab("idle")];
        idle.observe(&tabs, None, now);
        assert!(idle.candidates(&tabs, now, false).is_empty());
        assert!(idle.candidates(&tabs, now, true).is_empty());
    }

    #[test]
    fn localhost_and_loopback_are_exempt_even_under_pressure() {
        let now = Instant::now();
        let mut idle = IdleTabs::new(Duration::from_secs(1));
        let tabs = [
            "http://localhost:5000",
            "http://sub.localhost.",
            "http://127.0.0.1",
            "http://[::1]:9000",
            "http://0.0.0.0:3000",
            "http://[::]:8080",
            "https://localhost.example.com",
        ]
        .map(|url| FrameTab {
            url: url.into(),
            ..tab(url)
        });
        idle.observe(&tabs, None, now);
        assert_eq!(idle.candidates(&tabs, now, true), [tabs[6].tab.clone()]);
    }

    #[test]
    fn a_never_due_timeout_does_not_overflow() {
        let now = Instant::now();
        let mut idle = IdleTabs::new(Duration::from_secs(u64::MAX));
        let tabs = [tab("a")];
        idle.observe(&tabs, None, now);
        idle.attempted(&[tabs[0].tab.clone()], now);
        assert!(idle.candidates(&tabs, now, false).is_empty());
    }

    #[test]
    fn unresolved_notes_protect_only_their_own_tab() {
        let tab = Tab("a".into());
        let mut note = Note {
            note: "n1".into(),
            tab: tab.0.clone(),
            url: "https://example.test".into(),
            revision: 1,
            r#ref: "e1".into(),
            element: clast_browser_sdk::Untrusted {
                origin: "https://example.test".into(),
                nonce: "fixture".into(),
                text: "button".into(),
            },
            text: "Check this".into(),
            request_revision: Some(1),
            round: Some(1),
            history: Vec::new(),
            linked_to: None,
            legacy_locked: false,
            status: NoteStatus::Draft,
            screenshot: false,
            answer: None,
        };
        for status in [
            NoteStatus::Draft,
            NoteStatus::Open,
            NoteStatus::Acknowledged,
            NoteStatus::Answered,
        ] {
            note.status = status;
            assert!(has_open_note(std::slice::from_ref(&note), &tab));
            assert!(!has_open_note(
                std::slice::from_ref(&note),
                &Tab("b".into())
            ));
        }
        note.status = NoteStatus::Resolved;
        assert!(!has_open_note(&[note], &tab));
    }

    fn tab(id: &str) -> FrameTab {
        FrameTab {
            tab: Tab(id.into()),
            url: "https://example.test".into(),
            title: String::new(),
            can_go_back: false,
            can_go_forward: false,
            loading: false,
            held_by_you: false,
            notes_holder: None,
            agent: None,
            browser_loading: false,
            navigation_error: None,
        }
    }
}
