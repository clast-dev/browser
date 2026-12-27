//! Note claims (#823): the agent that takes a tab's notes. Claims belong to
//! one [`clast_browser_protocol::Op::NoteClaims`] connection, which hears
//! of each change, and end with an explicit release, the tab, the browser
//! or that connection.
//!
//! A close or a browser's exit ends claims as the workspace's stream records
//! it; the claims connection tells its agent when it reads that event, so
//! the end comes after the changes before it.

use std::collections::{HashMap, HashSet};

use clast_browser_protocol::{ErrorBody, ErrorCode, Event};

/// Longest holder name a client may give.
pub(crate) const MAX_HOLDER: usize = 128;

#[derive(Default)]
pub(crate) struct Claims(std::sync::Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// The holder name of each claims connection.
    holders: HashMap<u64, String>,
    /// Those that read every note of the workspace, not only what was sent to
    /// a shared tab's agent.
    joined: HashSet<u64>,
    /// The connection holding each claimed tab, by the tab id clients use.
    tabs: HashMap<String, u64>,
    /// Claims that ended, per connection, until its agent is told.
    ended: HashMap<u64, Vec<Ended>>,
    /// Browser exits recorded so far, numbering them.
    exits: u64,
}

struct Ended {
    tab: String,
    /// The exit that ended it, or `None` for its tab's close.
    exit: Option<u64>,
}

impl Claims {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes `conn` a claims connection under `holder`, subscribed to the
    /// workspace's events from now on.
    pub(crate) fn register(&self, conn: u64, holder: String) {
        self.inner().holders.insert(conn, holder);
    }

    /// `conn` reads every note of the workspace.
    pub(crate) fn reads_all(&self, conn: u64) {
        self.inner().joined.insert(conn);
    }

    /// Whether `tab`'s claim is that of such a connection.
    pub(crate) fn held_by_joined(&self, tab: &str) -> bool {
        let inner = self.inner();
        let conn = inner.tabs.get(tab);
        conn.is_some_and(|conn| inner.joined.contains(conn))
    }

    /// Gives `tab` to `conn`; whether it is a new claim (claiming again is
    /// a no-op).
    pub(crate) fn claim(&self, conn: u64, tab: &str) -> Result<bool, ErrorBody> {
        let mut inner = self.inner();
        if !inner.holders.contains_key(&conn) {
            return Err(not_a_claims_connection());
        }
        match inner.tabs.get(tab) {
            Some(&other) if other != conn => Err(claimed(tab, &inner.holders[&other])),
            Some(_) => Ok(false),
            None => {
                inner.tabs.insert(tab.to_owned(), conn);
                Ok(true)
            }
        }
    }

    /// The holder name of `tab`'s claim, if it has one.
    pub(crate) fn holder(&self, tab: &str) -> Option<String> {
        let inner = self.inner();
        inner.tabs.get(tab).map(|conn| inner.holders[conn].clone())
    }

    // Each change of a tab's holder is published under the lock, so the
    // workspace hears the changes in the order they happened (Codex on #839).

    /// Publishes `conn`'s claim on `tab` while it still holds it.
    pub(crate) fn announce(&self, conn: u64, tab: &str, publish: impl FnOnce(Event)) {
        let inner = self.inner();
        if inner.tabs.get(tab) == Some(&conn) {
            publish(claim_changed(
                tab.to_owned(),
                Some(inner.holders[&conn].clone()),
            ));
        }
    }

    /// Ends `conn`'s claim on `tab` and publishes that; a free tab is a
    /// no-op.
    pub(crate) fn release(
        &self,
        conn: u64,
        tab: &str,
        publish: impl FnOnce(Event),
    ) -> Result<(), ErrorBody> {
        let mut inner = self.inner();
        if !inner.holders.contains_key(&conn) {
            return Err(not_a_claims_connection());
        }
        match inner.tabs.get(tab) {
            Some(&other) if other != conn => Err(claimed(tab, &inner.holders[&other])),
            Some(_) => {
                inner.tabs.remove(tab);
                publish(claim_changed(tab.to_owned(), None));
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Whether `conn` holds `tab`, or held it until an end its agent has
    /// not heard of yet: changes from before that end are still its own.
    pub(crate) fn holds(&self, conn: u64, tab: &str) -> bool {
        let inner = self.inner();
        inner.tabs.get(tab) == Some(&conn)
            || inner
                .ended
                .get(&conn)
                .is_some_and(|e| e.iter().any(|x| x.tab == tab))
    }

    /// The claimed tabs.
    pub(crate) fn tabs(&self) -> Vec<String> {
        self.inner().tabs.keys().cloned().collect()
    }

    /// The tab closed: ends its claim until [`Claims::take_closed`];
    /// whether it was claimed.
    pub(crate) fn close_tab(&self, tab: &str) -> bool {
        let mut inner = self.inner();
        let Some(conn) = inner.tabs.remove(tab) else {
            return false;
        };
        let tab = tab.to_owned();
        inner
            .ended
            .entry(conn)
            .or_default()
            .push(Ended { tab, exit: None });
        true
    }

    /// The workspace's browser ended, and every tab with it: ends every
    /// claim until [`Claims::take_exit`] for this exit, whose number it
    /// returns.
    pub(crate) fn end_browser(&self) -> u64 {
        let mut inner = self.inner();
        inner.exits += 1;
        let exit = Some(inner.exits);
        for (tab, conn) in std::mem::take(&mut inner.tabs) {
            inner
                .ended
                .entry(conn)
                .or_default()
                .push(Ended { tab, exit });
        }
        inner.exits
    }

    /// Whether `tab`'s close ended `conn`'s claim and its agent has not
    /// heard yet; it hears now.
    pub(crate) fn take_closed(&self, conn: u64, tab: &str) -> bool {
        let mut inner = self.inner();
        let Some(ended) = inner.ended.get_mut(&conn) else {
            return false;
        };
        let before = ended.len();
        ended.retain(|x| !(x.exit.is_none() && x.tab == tab));
        before != ended.len()
    }

    /// The claims of `conn` that browser exit number `exit` ended and its
    /// agent has not heard of: none when a lag told them already.
    pub(crate) fn take_exit(&self, conn: u64, exit: u64) -> Vec<String> {
        take(&mut self.inner(), conn, |x| x.exit == Some(exit))
    }

    /// Every claim of `conn` that ended unheard, after a lag that may have
    /// lost the events telling of them.
    pub(crate) fn take_all(&self, conn: u64) -> Vec<String> {
        take(&mut self.inner(), conn, |_| true)
    }

    /// Undoes `conn`'s new claim on `tab`, ended or not, as if it was
    /// never made.
    pub(crate) fn forget(&self, conn: u64, tab: &str) {
        let mut inner = self.inner();
        if inner.tabs.get(tab) == Some(&conn) {
            inner.tabs.remove(tab);
        }
        take(&mut inner, conn, |x| x.tab == tab);
    }

    /// Forgets the closed connection `conn` and its claims, publishing the
    /// end of each claim it still held.
    pub(crate) fn release_all(&self, conn: u64, mut publish: impl FnMut(Event)) {
        let mut inner = self.inner();
        inner.tabs.retain(|tab, c| {
            let keep = *c != conn;
            if !keep {
                publish(claim_changed(tab.clone(), None));
            }
            keep
        });
        inner.holders.remove(&conn);
        inner.joined.remove(&conn);
        inner.ended.remove(&conn);
    }
}

fn claim_changed(tab: String, holder: Option<String>) -> Event {
    Event::NotesClaimed { tab, holder }
}

fn take(inner: &mut Inner, conn: u64, which: impl Fn(&Ended) -> bool) -> Vec<String> {
    let Some(ended) = inner.ended.get_mut(&conn) else {
        return Vec::new();
    };
    let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(ended).into_iter().partition(which);
    *ended = kept;
    taken.into_iter().map(|x| x.tab).collect()
}

fn claimed(tab: &str, holder: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::Claimed,
        message: format!("the notes of tab {tab} are claimed by {holder}"),
    }
}

fn not_a_claims_connection() -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BadRequest,
        message: "claim and release notes on a note_claims connection".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_connection_holds_a_tab() {
        let claims = Claims::default();
        let err = claims.claim(1, "t1").unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        claims.register(1, "agent one".into());
        claims.register(2, "agent two".into());
        assert!(claims.claim(1, "t1").unwrap());
        assert!(!claims.claim(1, "t1").unwrap(), "already held");
        let err = claims.claim(2, "t1").unwrap_err();
        assert_eq!(err.code, ErrorCode::Claimed);
        assert!(err.message.contains("agent one"), "{}", err.message);
        let published = std::cell::RefCell::new(Vec::new());
        let publish = |e| published.borrow_mut().push(e);
        assert_eq!(
            claims.release(2, "t1", publish).unwrap_err().code,
            ErrorCode::Claimed
        );
        assert!(claims.holds(1, "t1") && !claims.holds(2, "t1"));
        assert_eq!(claims.holder("t1").as_deref(), Some("agent one"));
        claims.announce(2, "t1", publish);
        claims.announce(1, "t1", publish);
        claims.release(1, "t1", publish).unwrap();
        claims.release(1, "t1", publish).unwrap();
        claims.announce(1, "t1", publish);
        assert_eq!(claims.holder("t1"), None);
        assert_eq!(
            published.into_inner(),
            [
                claim_changed("t1".into(), Some("agent one".into())),
                claim_changed("t1".into(), None),
            ],
            "only the holder's claim and its one release"
        );
        claims.claim(2, "t1").unwrap();
    }

    #[test]
    fn ends_are_told_by_the_event_that_caused_them() {
        let claims = Claims::default();
        claims.register(1, "a".into());
        claims.claim(1, "t1").unwrap();
        claims.claim(1, "t2").unwrap();
        claims.close_tab("t1");
        claims.close_tab("t9");
        assert!(
            claims.holds(1, "t1"),
            "changes before the close stay its own"
        );
        assert!(!claims.take_closed(1, "t2"));
        assert!(claims.take_closed(1, "t1"));
        assert!(!claims.holds(1, "t1"));

        // A first exit, then a claim in the next browser that a second
        // exit ends, all before the connection reads the first exit.
        let first = claims.end_browser();
        claims.claim(1, "t1@1").unwrap();
        let second = claims.end_browser();
        assert_eq!(claims.take_exit(1, first), ["t2"]);
        assert_eq!(claims.take_exit(1, first), Vec::<String>::new());
        assert_eq!(claims.take_exit(1, second), ["t1@1"]);
    }

    #[test]
    fn a_lag_tells_every_unheard_end_and_a_closed_connection_forgets_all() {
        let claims = Claims::default();
        claims.register(1, "a".into());
        claims.register(2, "b".into());
        claims.claim(1, "t1").unwrap();
        claims.claim(1, "t2").unwrap();
        assert!(claims.close_tab("t1"));
        assert!(!claims.close_tab("t1"), "ended already");
        let exit = claims.end_browser();
        let mut all = claims.take_all(1);
        all.sort();
        assert_eq!(all, ["t1", "t2"]);
        assert_eq!(claims.take_exit(1, exit), Vec::<String>::new());

        // #836: a lag catches the connection up while exit 2's event is
        // still in its buffer, it claims a tab in the next browser, and
        // exit 3 is recorded before it reads exit 2. Exit 2 takes nothing;
        // the claim stays its own until exit 3 is read.
        let retained = claims.end_browser();
        assert_eq!(claims.take_all(1), Vec::<String>::new());
        claims.claim(1, "t5@2").unwrap();
        let next = claims.end_browser();
        assert_eq!(claims.take_exit(1, retained), Vec::<String>::new());
        assert!(claims.holds(1, "t5@2"), "changes before exit 3 reach it");
        assert_eq!(claims.take_exit(1, next), ["t5@2"]);
        assert!(!claims.holds(1, "t5@2"));

        claims.claim(1, "t3").unwrap();
        let mut released = Vec::new();
        claims.release_all(1, |e| released.push(e));
        assert_eq!(released, [claim_changed("t3".into(), None)]);
        claims.claim(2, "t3").unwrap();
        assert_eq!(
            claims.claim(1, "t4").unwrap_err().code,
            ErrorCode::BadRequest
        );
    }
}
