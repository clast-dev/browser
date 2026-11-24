//! Note claims (#823): the agent that takes a tab's notes. Claims belong to
//! one [`clast_browser_protocol::Op::NoteClaims`] connection, which hears
//! of each change, and end with an explicit release, the tab, the browser
//! or that connection.
//!
//! A close or a browser's exit ends claims as the workspace's stream records
//! it; the claims connection tells its agent when it reads that event, so
//! the end comes after the changes before it.

use std::collections::HashMap;

use clast_browser_protocol::{ErrorBody, ErrorCode};

/// Longest holder name a client may give.
pub(crate) const MAX_HOLDER: usize = 128;

#[derive(Default)]
pub(crate) struct Claims(std::sync::Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// The holder name of each claims connection.
    holders: HashMap<u64, String>,
    /// The connection holding each claimed tab, by the tab id clients use.
    tabs: HashMap<String, u64>,
    /// Claims that ended, per connection, until its agent is told.
    ended: HashMap<u64, Vec<Ended>>,
    /// Browser exits recorded so far, numbering them.
    exits: u64,
    /// Per connection, the exits it has told its agent of.
    told: HashMap<u64, u64>,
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
        let mut inner = self.inner();
        let exits = inner.exits;
        inner.told.insert(conn, exits);
        inner.holders.insert(conn, holder);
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

    /// Ends `conn`'s claim on `tab`; a free tab is a no-op.
    pub(crate) fn release(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        let mut inner = self.inner();
        if !inner.holders.contains_key(&conn) {
            return Err(not_a_claims_connection());
        }
        match inner.tabs.get(tab) {
            Some(&other) if other != conn => Err(claimed(tab, &inner.holders[&other])),
            Some(_) => {
                inner.tabs.remove(tab);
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

    /// The tab closed: ends its claim until [`Claims::take_closed`].
    pub(crate) fn close_tab(&self, tab: &str) {
        let mut inner = self.inner();
        if let Some(conn) = inner.tabs.remove(tab) {
            let tab = tab.to_owned();
            inner
                .ended
                .entry(conn)
                .or_default()
                .push(Ended { tab, exit: None });
        }
    }

    /// The workspace's browser ended, and every tab with it: ends every
    /// claim until [`Claims::take_exit`] for this exit.
    pub(crate) fn end_browser(&self) {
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

    /// The claims of `conn` the next browser exit it reads ended. An exit
    /// already told, read after a lag caught the count up, takes nothing
    /// and leaves the count, so later exits still line up.
    pub(crate) fn take_exit(&self, conn: u64) -> Vec<String> {
        let mut inner = self.inner();
        let exits = inner.exits;
        let told = inner.told.entry(conn).or_default();
        if *told >= exits {
            return Vec::new();
        }
        *told += 1;
        let exit = Some(*told);
        take(&mut inner, conn, |x| x.exit == exit)
    }

    /// Every claim of `conn` that ended unheard, after a lag that may have
    /// lost the events telling of them.
    pub(crate) fn take_all(&self, conn: u64) -> Vec<String> {
        let mut inner = self.inner();
        let exits = inner.exits;
        inner.told.insert(conn, exits);
        take(&mut inner, conn, |_| true)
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

    /// Forgets the closed connection `conn` and its claims.
    pub(crate) fn release_all(&self, conn: u64) {
        let mut inner = self.inner();
        inner.tabs.retain(|_, c| *c != conn);
        inner.holders.remove(&conn);
        inner.ended.remove(&conn);
        inner.told.remove(&conn);
    }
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
        assert_eq!(
            claims.release(2, "t1").unwrap_err().code,
            ErrorCode::Claimed
        );
        assert!(claims.holds(1, "t1") && !claims.holds(2, "t1"));
        claims.release(1, "t1").unwrap();
        claims.release(1, "t1").unwrap();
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
        claims.end_browser();
        claims.claim(1, "t1@1").unwrap();
        claims.end_browser();
        assert_eq!(claims.take_exit(1), ["t2"]);
        assert_eq!(claims.take_exit(1), ["t1@1"]);
        assert_eq!(claims.take_exit(1), Vec::<String>::new());
    }

    #[test]
    fn a_lag_tells_every_unheard_end_and_a_closed_connection_forgets_all() {
        let claims = Claims::default();
        claims.register(1, "a".into());
        claims.register(2, "b".into());
        claims.claim(1, "t1").unwrap();
        claims.claim(1, "t2").unwrap();
        claims.close_tab("t1");
        claims.end_browser();
        let mut all = claims.take_all(1);
        all.sort();
        assert_eq!(all, ["t1", "t2"]);
        claims.end_browser();
        assert_eq!(
            claims.take_exit(1),
            Vec::<String>::new(),
            "counted from the lag"
        );

        // A lag catches the count up while that exit's event is still in
        // the buffer; read late, it takes nothing, and the next exit still
        // tells the claim made after it (Codex on #828).
        claims.end_browser();
        assert_eq!(claims.take_all(1), Vec::<String>::new());
        assert_eq!(
            claims.take_exit(1),
            Vec::<String>::new(),
            "the retained exit"
        );
        claims.claim(1, "t5@4").unwrap();
        claims.end_browser();
        assert_eq!(claims.take_exit(1), ["t5@4"]);

        claims.claim(1, "t3").unwrap();
        claims.release_all(1);
        claims.claim(2, "t3").unwrap();
        assert_eq!(
            claims.claim(1, "t4").unwrap_err().code,
            ErrorCode::BadRequest
        );
    }
}
