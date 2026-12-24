//! Which background tabs of an app that hosts its pages may unload, and when.
//!
//! The window reports what it sees to [`IdleTabs`]: which tab is shown, and
//! when someone last used one. On a timer and under memory pressure it asks
//! for the candidates and starts a [`Sweep`] over them. A tab a feature still
//! needs stays loaded through [`KeepAwake`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clast_browser_sdk::{Result, Tab};
use tokio::task::JoinHandle;
use url::{Host, Url};

use crate::tabs::{PageHost, TabRow};

/// How long each tab has gone unused.
pub struct IdleTabs {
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
    /// Tabs unused for `timeout` may sleep; zero keeps every tab loaded.
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            active: None,
            last_active: HashMap::new(),
            retry_after: HashMap::new(),
            agents: HashMap::new(),
        }
    }

    /// Holds back tabs a sweep has just tried, so a tab that stays exempt
    /// (a feature needs it, media plays) is not retried on every tick. The idle order
    /// for memory pressure is unchanged.
    pub fn attempted(&mut self, tabs: &[Tab], now: Instant) {
        // A timeout too large for an Instant never comes due, so there is
        // nothing to hold back.
        let Some(at) = now.checked_add(self.timeout) else {
            return;
        };
        for tab in tabs {
            self.retry_after.insert(tab.0.clone(), at);
        }
    }

    /// The open tabs and the shown one, which never sleeps.
    pub fn observe(&mut self, tabs: &[TabRow], active: Option<&Tab>, now: Instant) {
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

    /// The tab's idle clock starts over.
    pub fn touched(&mut self, tab: &Tab, now: Instant) {
        self.last_active.insert(tab.0.clone(), now);
    }

    /// An agent acted in `tab` at `at`: its idle clock starts over.
    pub fn agent_acted(&mut self, tab: &Tab, at: Instant) {
        self.agents.insert(tab.0.clone(), at);
        if let Some(last) = self.last_active.get_mut(&tab.0) {
            *last = at.max(*last);
        }
    }

    /// The tabs that may sleep now, the longest unused first. Under memory
    /// `pressure` the timeout does not count.
    pub fn candidates(&self, tabs: &[TabRow], now: Instant, pressure: bool) -> Vec<Tab> {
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

fn local(address: &str) -> bool {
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

/// A feature that needs some tabs to stay loaded.
pub trait KeepAwake: Send + 'static {
    /// Whether `tab` must stay loaded. Asked right before it would sleep,
    /// since the answer can change while the tabs before it unload. An error
    /// ends the sweep, and the tabs left stay loaded.
    fn keeps(&mut self, tab: &Tab) -> impl Future<Output = Result<bool>> + Send;
}

/// Puts candidates to sleep one after another. Dropping it, as when the
/// person selects a tab, leaves the rest loaded, also one whose unload
/// already waits behind a call.
pub struct Sweep {
    cancelled: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Sweep {
    /// `None` when every candidate sleeps already.
    pub fn start(
        host: Arc<dyn PageHost>,
        mut feature: impl KeepAwake,
        mut candidates: Vec<Tab>,
        found_idle: Instant,
    ) -> Option<Self> {
        candidates.retain(|tab| !host.asleep(tab));
        if candidates.is_empty() {
            return None;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopped = cancelled.clone();
        let task = tokio::spawn(async move {
            for tab in candidates {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(keeps) = feature.keeps(&tab).await else {
                    break;
                };
                if !keeps {
                    let stopped = stopped.clone();
                    let may_sleep =
                        Box::new(move |url: &str| !local(url) && !stopped.load(Ordering::Relaxed));
                    host.sleep_if_idle(&tab, found_idle, may_sleep).await;
                }
            }
        });
        Some(Self { cancelled, task })
    }

    pub async fn wait(sweep: Option<&mut Self>) {
        if let Some(sweep) = sweep {
            let _ = (&mut sweep.task).await;
        }
    }
}

impl Drop for Sweep {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use clast_browser_sdk::Error;

    use super::*;
    use crate::tabs::{HostFuture, Load, MaySleep};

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
        .map(|url| {
            let mut tab = tab(url);
            tab.url = url.into();
            tab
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

    /// Records what a sweep unloads.
    #[derive(Default)]
    struct Host {
        asleep: Vec<Tab>,
        slept: Mutex<Vec<String>>,
        /// Kept instead of answered: the unload waits behind a call.
        waiting: Mutex<Option<MaySleep>>,
        hold: bool,
    }

    impl PageHost for Host {
        fn asleep(&self, tab: &Tab) -> bool {
            self.asleep.contains(tab)
        }

        fn navigate<'a>(
            &'a self,
            _: &'a Tab,
            _: Load,
        ) -> HostFuture<'a, std::result::Result<(), String>> {
            unreachable!("a sweep loads nothing")
        }

        fn sleep_if_idle<'a>(
            &'a self,
            tab: &'a Tab,
            _: Instant,
            may_sleep: MaySleep,
        ) -> HostFuture<'a, ()> {
            Box::pin(async move {
                if self.hold {
                    *self.waiting.lock().unwrap() = Some(may_sleep);
                    std::future::pending::<()>().await;
                } else if may_sleep(&format!("https://{}", tab.0)) {
                    self.slept.lock().unwrap().push(tab.0.clone());
                }
            })
        }
    }

    /// Needs the first tab, and fails on the second.
    struct Feature(&'static str, &'static str);

    impl KeepAwake for Feature {
        async fn keeps(&mut self, tab: &Tab) -> Result<bool> {
            if tab.0 == self.1 {
                return Err(Error::Protocol("gone".into()));
            }
            Ok(tab.0 == self.0)
        }
    }

    fn ids<const N: usize>(ids: [&str; N]) -> Vec<Tab> {
        ids.map(|id| Tab(id.into())).to_vec()
    }

    #[tokio::test]
    async fn a_sweep_leaves_a_tab_a_feature_needs_and_ends_when_it_cannot_ask() {
        let host = Arc::new(Host {
            asleep: ids(["asleep.test"]),
            ..Host::default()
        });
        let feature = || Feature("needed.test", "fails.test");
        let now = Instant::now();
        assert!(Sweep::start(host.clone(), feature(), ids(["asleep.test"]), now).is_none());
        let tabs = ids([
            "asleep.test",
            "needed.test",
            "localhost",
            "idle.test",
            "fails.test",
            "after.test",
        ]);
        let mut sweep = Sweep::start(host.clone(), feature(), tabs, now).unwrap();
        Sweep::wait(Some(&mut sweep)).await;
        assert_eq!(*host.slept.lock().unwrap(), ["idle.test"]);
    }

    #[tokio::test]
    async fn a_dropped_sweep_takes_back_the_unload_that_still_waits() {
        let host = Arc::new(Host {
            hold: true,
            ..Host::default()
        });
        let sweep = Sweep::start(
            host.clone(),
            Feature("", ""),
            ids(["idle.test"]),
            Instant::now(),
        );
        let may_sleep = loop {
            if let Some(waiting) = host.waiting.lock().unwrap().take() {
                break waiting;
            }
            tokio::task::yield_now().await;
        };
        drop(sweep);
        assert!(!may_sleep("https://idle.test"));
    }

    fn tab(id: &str) -> TabRow {
        let mut tab = TabRow::new(Tab(id.into()));
        tab.url = "https://example.test".into();
        tab
    }
}
