//! Takeover (#663): a person takes a tab from the agents and hands it back.
//! The connection that took a tab holds its lease; while it does, other
//! connections' mutations of the tab fail with
//! [`ErrorCode::UnderHumanControl`] and their reads still work.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use clast_browser_protocol::{ErrorBody, ErrorCode, Op};

/// Leases by the tab id clients use.
#[derive(Default)]
pub(crate) struct Leases {
    tabs: std::sync::Mutex<HashMap<String, Tab>>,
    /// The number of the last takeover, counted over all tabs. Changes with
    /// `tabs` locked.
    takeovers: AtomicU64,
}

#[derive(Default)]
struct Tab {
    /// The connection holding the tab, if any.
    holder: Option<u64>,
    /// The number of the tab's last takeover, and whose it was.
    taken: u64,
    last: u64,
    /// The number of the last one by a connection other than `last`.
    others: u64,
}

impl Tab {
    /// The number of the last takeover by a connection other than `conn`.
    fn taken_from(&self, conn: u64) -> u64 {
        if self.last == conn {
            self.others
        } else {
            self.taken
        }
    }
}

/// The number of the last takeover when a call started, for
/// [`Leases::check_since`].
#[derive(Clone, Copy)]
pub(crate) struct Mark(u64);

impl Leases {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Tab>> {
        self.tabs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fails when a connection other than `conn` holds `tab`.
    pub(crate) fn check(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        match self.holder(tab) {
            Some(holder) if holder != conn => Err(under_control(tab)),
            _ => Ok(()),
        }
    }

    pub(crate) fn mark(&self, tab: &str) -> Mark {
        Mark(self.map().get(tab).map_or(0, |t| t.taken))
    }

    /// The mark of the last takeover of any tab, for [`Leases::prune`].
    pub(crate) fn latest(&self) -> Mark {
        let _map = self.map();
        Mark(self.takeovers.load(Ordering::Relaxed))
    }

    /// The mark of a call of `conn` that arrives now. While another
    /// connection holds `tab`, it is from before that takeover, so
    /// [`Leases::check_since`] refuses the call also after the hand-back.
    pub(crate) fn arrive(&self, conn: u64, tab: &str) -> Mark {
        Mark(self.map().get(tab).map_or(0, |t| match t.holder {
            Some(holder) if holder != conn => t.taken - 1,
            _ => t.taken,
        }))
    }

    /// As [`Leases::check`], and also fails when another connection took
    /// the tab since `mark`, even if it has handed it back: the person may
    /// have changed the page a running call planned against.
    pub(crate) fn check_since(&self, conn: u64, tab: &str, mark: Mark) -> Result<(), ErrorBody> {
        match self.map().get(tab) {
            Some(t) if t.holder.is_some_and(|h| h != conn) => Err(under_control(tab)),
            Some(t) if t.taken_from(conn) > mark.0 => Err(was_under_control(tab)),
            _ => Ok(()),
        }
    }

    /// Gives `conn` the lease on `tab`, calling `taken` when it was free.
    /// Taking it again is a no-op. `taken` runs under the leases' lock, so
    /// events it sends keep the order of the lease changes.
    pub(crate) fn take(&self, conn: u64, tab: &str, taken: impl FnOnce()) -> Result<(), ErrorBody> {
        let mut map = self.map();
        let t = map.entry(tab.to_owned()).or_default();
        match t.holder {
            Some(holder) if holder != conn => Err(under_control(tab)),
            Some(_) => Ok(()),
            None => {
                t.holder = Some(conn);
                t.others = t.taken_from(conn);
                t.taken = self.takeovers.fetch_add(1, Ordering::Relaxed) + 1;
                t.last = conn;
                taken();
                Ok(())
            }
        }
    }

    pub(crate) fn holder(&self, tab: &str) -> Option<u64> {
        self.map().get(tab).and_then(|t| t.holder)
    }

    /// Ends the lease and calls `released` under the leases' lock, as for
    /// [`Leases::take`]; what the tab's takeovers were stays.
    pub(crate) fn release(&self, tab: &str, released: impl FnOnce()) {
        let mut map = self.map();
        if let Some(t) = map.get_mut(tab) {
            t.holder = None;
        }
        released();
    }

    /// [`Leases::release`] for the lease `conn` took with the takeover
    /// `held`: a later holder's lease stays. False when it did.
    pub(crate) fn release_held(
        &self,
        tab: &str,
        conn: u64,
        held: Mark,
        released: impl FnOnce(),
    ) -> bool {
        let mut map = self.map();
        let Some(t) = map.get_mut(tab) else {
            return false;
        };
        if t.holder != Some(conn) || t.taken != held.0 {
            return false;
        }
        t.holder = None;
        released();
        true
    }

    /// Forgets the tab: it is closed or its browser is gone.
    pub(crate) fn remove(&self, tab: &str) {
        self.map().remove(tab);
    }

    /// Drops the records nobody holds whose tab `keep` rejects. Held leases
    /// and takeovers after `listed` stay: they may be newer than the
    /// caller's view of the tabs.
    pub(crate) fn prune(&self, listed: Mark, keep: impl Fn(&str) -> bool) {
        self.map()
            .retain(|tab, t| t.holder.is_some() || t.taken > listed.0 || keep(tab));
    }

    /// Fails when a connection other than `conn` holds any tab `live`
    /// accepts: the person may be driving the tab the host shows. A lease
    /// on a tab that closed meanwhile does not count.
    pub(crate) fn check_none_held(
        &self,
        conn: u64,
        live: impl Fn(&str) -> bool,
    ) -> Result<(), ErrorBody> {
        let map = self.map();
        let held = map
            .iter()
            .filter(|(tab, t)| t.holder.is_some_and(|h| h != conn) && live(tab))
            .map(|(tab, _)| tab)
            .min();
        match held {
            Some(tab) => Err(under_control(tab)),
            None => Ok(()),
        }
    }

    /// Whether any connection holds a tab `live` accepts. A lease on a tab
    /// that closed meanwhile does not count.
    pub(crate) fn any_held(&self, live: impl Fn(&str) -> bool) -> bool {
        self.map()
            .iter()
            .any(|(tab, t)| t.holder.is_some() && live(tab))
    }

    /// The tabs `conn` holds, in id order.
    pub(crate) fn held_by(&self, conn: u64) -> Vec<String> {
        let mut tabs: Vec<String> = self
            .map()
            .iter()
            .filter(|(_, t)| t.holder == Some(conn))
            .map(|(tab, _)| tab.clone())
            .collect();
        tabs.sort();
        tabs
    }
}

/// The refusal while another connection holds `tab`.
pub(crate) fn under_control(tab: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::UnderHumanControl,
        message: format!(
            "tab {tab} is under human control; wait for handed_back, then take \
             a new snapshot and send again what did not run"
        ),
    }
}

/// The refusal after the hand-back, whose `handed_back` has already been sent.
fn was_under_control(tab: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::UnderHumanControl,
        message: format!(
            "a person had tab {tab} during this call and has handed it back; \
             take a new snapshot and send again what did not run"
        ),
    }
}

/// The refusal of a call that a takeover or a pick stopped. Neither is in
/// place yet, and a pick has no hand-back to wait for.
pub(crate) fn interrupted(tab: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::UnderHumanControl,
        message: format!(
            "a person's takeover or pick on tab {tab} stopped this call, which \
             may have run in part; take a new snapshot and check what it did \
             before you send it again"
        ),
    }
}

/// Operations a lease blocks for everyone but its holder. Workflows are
/// checked before each step instead, so the reply names the step.
pub(crate) fn mutates(op: &Op) -> bool {
    matches!(
        op,
        Op::CloseTab { .. }
            | Op::Navigate { .. }
            | Op::SetViewport { .. }
            | Op::EmulateMedia { .. }
            | Op::EmulateDevice { .. }
            | Op::EmulateNetwork { .. }
            | Op::AddTestSetup { .. }
            | Op::RemoveTestSetup { .. }
            | Op::AddRequestRule { .. }
            | Op::RemoveRequestRules { .. }
            | Op::Back { .. }
            | Op::Forward { .. }
            | Op::Reload { .. }
            | Op::Stop { .. }
            | Op::Click { .. }
            | Op::Type { .. }
            | Op::Press { .. }
            | Op::Fill { .. }
            | Op::FillLogin { .. }
            | Op::SelectOption { .. }
            | Op::Paste { .. }
            | Op::Upload { .. }
            | Op::Pointer { .. }
            | Op::AnswerDialog { .. }
            | Op::KeyDown { .. }
            | Op::KeyUp { .. }
            // A pick takes over the page's clicks, and ending one ends the
            // holder's.
            | Op::PickStart { .. }
            | Op::PickCancel { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_ends_only_the_lease_it_was_started_for() {
        let leases = Leases::default();
        leases.take(1, "t1", || ()).unwrap();
        let started = leases.mark("t1");
        // The holder lost the tab and another took it meanwhile.
        leases.release("t1", || ());
        leases.take(2, "t1", || ()).unwrap();
        let mut ended = false;
        assert!(!leases.release_held("t1", 1, started, || ended = true));
        assert!(!ended);
        assert_eq!(leases.holder("t1"), Some(2), "the newer lease stays");
        // The same connection taking it again is a newer lease too.
        leases.release("t1", || ());
        leases.take(1, "t1", || ()).unwrap();
        assert!(!leases.release_held("t1", 1, started, || ()));
        let now = leases.mark("t1");
        assert!(leases.release_held("t1", 1, now, || ()));
        assert_eq!(leases.holder("t1"), None);
    }

    #[test]
    fn a_lease_has_one_holder_until_released() {
        let leases = Leases::default();
        let taken = std::cell::Cell::new(0);
        let count = || taken.set(taken.get() + 1);
        leases.take(1, "t1", count).unwrap();
        leases.take(1, "t1", count).unwrap();
        assert_eq!(taken.get(), 1, "taking it again is a no-op");
        let refused = leases.take(2, "t1", count).unwrap_err();
        assert_eq!(refused.code, ErrorCode::UnderHumanControl);
        assert_eq!(taken.get(), 1);
        assert!(leases.check(1, "t1").is_ok());
        assert!(leases.check(2, "t1").is_err());
        assert!(leases.check(2, "t2").is_ok(), "other tabs are free");
        assert_eq!(leases.held_by(1), ["t1"]);
        leases.release("t1", || ());
        assert!(leases.check(2, "t1").is_ok());
        assert!(leases.held_by(1).is_empty());
    }

    #[test]
    fn pruning_drops_only_free_records_of_gone_tabs() {
        let leases = Leases::default();
        leases.take(1, "t1", || ()).unwrap();
        leases.take(1, "t2", || ()).unwrap();
        leases.release("t2", || ());
        leases.take(1, "t3", || ()).unwrap();
        leases.release("t3", || ());
        leases.prune(leases.latest(), |t| t == "t3");
        assert_eq!(leases.held_by(1), ["t1"], "a held lease stays");
        assert!(
            leases.map().contains_key("t3"),
            "an open tab's record stays"
        );
        assert!(!leases.map().contains_key("t2"));
    }

    /// A tab that opened while the tabs were listed is not in the list.
    #[test]
    fn pruning_keeps_a_takeover_newer_than_the_list() {
        let leases = Leases::default();
        let listed = leases.latest();
        let call = leases.arrive(2, "t1");
        leases.take(1, "t1", || ()).unwrap();
        leases.release("t1", || ());
        leases.prune(listed, |_| false);
        assert!(leases.check_since(2, "t1", call).is_err());
    }

    #[test]
    fn a_forgotten_tab_does_not_hide_its_next_takeover() {
        let leases = Leases::default();
        let take = || {
            leases.take(1, "t1", || ()).unwrap();
            leases.release("t1", || ());
        };
        take();
        let call = leases.arrive(2, "t1");
        leases.remove("t1");
        take();
        assert!(leases.check_since(2, "t1", call).is_err());
    }

    #[test]
    fn clicks_and_types_are_blocked_mutations() {
        let tab = || "t1".to_owned();
        let r = || "e1".to_owned();
        assert!(mutates(&Op::Click {
            tab: tab(),
            r#ref: r()
        }));
        assert!(mutates(&Op::Type {
            tab: tab(),
            r#ref: r(),
            text: "x".into()
        }));
        assert!(mutates(&Op::Press {
            tab: tab(),
            r#ref: None,
            key: "Enter".into()
        }));
        assert!(mutates(&Op::Fill {
            tab: tab(),
            r#ref: r(),
            text: "x".into()
        }));
        assert!(!mutates(&Op::Snapshot {
            tab: tab(),
            scope: Default::default()
        }));
    }

    #[test]
    fn a_call_hears_of_a_takeover_that_ended_while_it_ran() {
        let leases = Leases::default();
        let mark = leases.mark("t1");
        assert!(leases.check_since(2, "t1", mark).is_ok());
        leases.take(1, "t1", || ()).unwrap();
        leases.release("t1", || ());
        assert!(leases.check(2, "t1").is_ok(), "the tab is free again");
        assert!(leases.check_since(2, "t1", mark).is_err());
        assert!(
            leases.check_since(1, "t1", mark).is_ok(),
            "its own takeover"
        );
        assert!(leases.check_since(2, "t1", leases.mark("t1")).is_ok());
    }

    #[test]
    fn a_call_that_arrives_during_a_takeover_is_refused_after_it_too() {
        let leases = Leases::default();
        leases.take(1, "t1", || ()).unwrap();
        let (during, own) = (leases.arrive(2, "t1"), leases.arrive(1, "t1"));
        let refusal = |mark| leases.check_since(2, "t1", mark).unwrap_err().message;
        assert!(refusal(during).contains("wait for handed_back"));
        assert!(leases.check_since(1, "t1", own).is_ok(), "the holder's own");
        leases.release("t1", || ());
        assert!(!refusal(during).contains("handed_back"), "it has passed");
        let after = leases.arrive(2, "t1");
        assert!(leases.check_since(2, "t1", after).is_ok());
    }

    #[test]
    fn a_call_hears_of_a_takeover_before_its_own_connections() {
        let leases = Leases::default();
        let mark = leases.arrive(1, "t1");
        leases.take(2, "t1", || ()).unwrap();
        leases.release("t1", || ());
        for _ in 0..2 {
            leases.take(1, "t1", || ()).unwrap();
            assert!(leases.check_since(1, "t1", mark).is_err());
            assert!(leases.check_since(1, "t1", leases.arrive(1, "t1")).is_ok());
            leases.release("t1", || ());
        }
    }
}
