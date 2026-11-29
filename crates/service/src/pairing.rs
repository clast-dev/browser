//! Joining a workspace by approval (#814). A client with no token asks to
//! join a workspace that the person's host app made joinable; the host app
//! approves or denies it, and an approval becomes a revocable grant.
//!
//! Only host-token connections advertise, answer and revoke, so an agent
//! never approves its own request. A request lives only while its asking
//! connection waits, at most [`JOIN_TIMEOUT`] by default.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use clast_browser_protocol::settings::{Key, Parsed, Setting};
use clast_browser_protocol::{ErrorBody, ErrorCode, Event, GrantEntry, JoinEnd};
use tokio::sync::{oneshot, watch};

/// How long a person has to answer a join request.
pub(crate) const JOIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Join requests a workspace holds at once; more answer `busy`.
const MAX_PENDING: usize = 8;

/// Grants a workspace holds before an unprompted join answers `busy`.
const MAX_AUTO_GRANTS: usize = 64;

/// Longest join name or window title, in characters.
const MAX_LABEL: usize = 100;

#[derive(Default)]
pub(crate) struct Pairing {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The connection that made the workspace joinable, and the title it
    /// gave.
    advert: Option<(u64, String)>,
    focused_unix_ms: Option<u64>,
    next_request: u64,
    /// Each waiting request's name and the channel its answer goes to.
    pending: HashMap<u64, (String, oneshot::Sender<Answer>)>,
    grants: HashMap<String, Issued>,
    /// Host connections subscribed to the workspace's events: the only
    /// ones that see a request.
    host_subscribers: usize,
}

struct Issued {
    name: String,
    digest: [u8; 32],
    revoked: watch::Sender<bool>,
}

pub(crate) enum Answer {
    /// Approved: the grant is recorded and its token already works.
    Allow {
        grant: String,
        token: String,
    },
    Deny,
    HostGone,
}

/// The grant an approval issues, minted by the caller so it can make the
/// token valid in the same step.
pub(crate) struct Approval {
    pub(crate) grant: String,
    pub(crate) token: String,
    pub(crate) digest: [u8; 32],
}

/// A request the asking connection waits on. Whoever answers, expires or
/// ends a request takes it out of `pending` and announces it, so one still
/// there when this drops lost its requester.
pub(crate) struct Waiting<'a> {
    pairing: &'a Pairing,
    send: &'a (dyn Fn(Event) + Sync),
    pub(crate) request: u64,
    pub(crate) answer: oneshot::Receiver<Answer>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut st = self.pairing.state();
        if st.pending.remove(&self.request).is_some() {
            drop(st);
            (self.send)(Event::JoinEnded {
                request: self.request,
                reason: JoinEnd::RequesterGone,
            });
        } else if let Ok(Answer::Allow { grant, .. }) = self.answer.try_recv() {
            // Approved, but the requester left before taking the token:
            // nobody holds it, so the grant ends. Its token can no longer
            // connect ([`Pairing::watch`] finds nothing).
            st.grants.remove(&grant);
        }
    }
}

impl Pairing {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The title and last focus time, while the workspace is joinable.
    pub(crate) fn advert(&self) -> Option<(String, Option<u64>)> {
        let st = self.state();
        let (_, title) = st.advert.as_ref()?;
        Some((title.clone(), st.focused_unix_ms))
    }

    /// Makes the workspace joinable through connection `conn`, or stops
    /// that with `None`. Stopping ends pending requests.
    pub(crate) fn set_advert(&self, conn: u64, title: Option<String>, send: &dyn Fn(Event)) {
        let mut st = self.state();
        match title {
            Some(title) => st.advert = Some((conn, title)),
            None => {
                st.advert = None;
                end_all(&mut st, send);
            }
        }
    }

    pub(crate) fn focus(&self, unix_ms: u64) {
        self.state().focused_unix_ms = Some(unix_ms);
    }

    /// Connection `conn` closed: an advert it made ends, and with it every
    /// pending request.
    pub(crate) fn closed(&self, conn: u64, send: &dyn Fn(Event)) {
        let mut st = self.state();
        if st.advert.as_ref().is_some_and(|(c, _)| *c == conn) {
            st.advert = None;
            end_all(&mut st, send);
        }
    }

    /// A host connection subscribed; drop the guard when it ends.
    pub(crate) fn host_subscribed<'a>(&'a self, send: &'a (dyn Fn(Event) + Sync)) -> HostWatch<'a> {
        self.state().host_subscribers += 1;
        HostWatch {
            pairing: self,
            send,
        }
    }

    /// Asks the host. Fails at once when the workspace is not joinable or
    /// no host connection would see the request.
    pub(crate) fn ask<'a>(
        &'a self,
        name: String,
        send: &'a (dyn Fn(Event) + Sync),
    ) -> Result<Waiting<'a>, ErrorBody> {
        check_label("a join name", &name)?;
        let mut st = self.state();
        if st.advert.is_none() {
            return Err(not_joinable());
        }
        if st.host_subscribers == 0 {
            return Err(body(
                ErrorCode::HostGone,
                "no host is listening for requests",
            ));
        }
        if st.pending.len() >= MAX_PENDING {
            return Err(body(ErrorCode::Busy, "too many join requests are waiting"));
        }
        st.next_request += 1;
        let request = st.next_request;
        let (answer, waiting) = oneshot::channel();
        st.pending.insert(request, (name.clone(), answer));
        send(Event::JoinRequested { request, name });
        Ok(Waiting {
            pairing: self,
            send,
            request,
            answer: waiting,
        })
    }

    /// Grants a join with no prompt (`sessions.auto_allow_join`), under the
    /// same conditions as [`Pairing::ask`], and tells the host who joined.
    pub(crate) fn admit(
        &self,
        name: String,
        approval: Approval,
        send: &dyn Fn(Event),
    ) -> Result<(), ErrorBody> {
        check_label("a join name", &name)?;
        let mut st = self.state();
        if st.advert.is_none() {
            return Err(not_joinable());
        }
        if st.host_subscribers == 0 {
            return Err(body(
                ErrorCode::HostGone,
                "no host is listening for requests",
            ));
        }
        // Nobody approves these one by one, so a looping client could
        // otherwise grow the grant list without bound.
        if st.grants.len() >= MAX_AUTO_GRANTS {
            let e = "too many agents have joined; revoke some in Manage Approved Agents";
            return Err(body(ErrorCode::Busy, e));
        }
        let issued = Issued {
            name: name.clone(),
            digest: approval.digest,
            revoked: watch::channel(false).0,
        };
        st.grants.insert(approval.grant.clone(), issued);
        drop(st);
        send(Event::Joined {
            grant: approval.grant,
            name,
        });
        Ok(())
    }

    /// Ends a request that ran out of time. False when an answer won the
    /// race: it is already in the request's channel.
    pub(crate) fn expire(&self, request: u64, send: &dyn Fn(Event)) -> bool {
        let expired = self.state().pending.remove(&request).is_some();
        if expired {
            send(Event::JoinEnded {
                request,
                reason: JoinEnd::Timeout,
            });
        }
        expired
    }

    /// The host's answer: an approval carries the grant to record and hand
    /// to the requester, `None` denies. On approval, true when the grant
    /// was recorded, false when the requester had already left.
    pub(crate) fn answer(
        &self,
        request: u64,
        approval: Option<Approval>,
        send: &dyn Fn(Event),
    ) -> Result<bool, ErrorBody> {
        let mut st = self.state();
        let Some((name, pending)) = st.pending.remove(&request) else {
            return Err(body(
                ErrorCode::UnknownJoin,
                "no pending join request has that id",
            ));
        };
        let Some(Approval {
            grant,
            token,
            digest,
        }) = approval
        else {
            // Sent under the lock, as every answer is, so `expire` that
            // finds the entry gone knows an answer is waiting.
            // A requester that left after this took its entry announced
            // nothing, so announce the end it would have.
            let reason = match pending.send(Answer::Deny) {
                Ok(()) => JoinEnd::Denied,
                Err(_) => JoinEnd::RequesterGone,
            };
            drop(st);
            send(Event::JoinEnded { request, reason });
            return Ok(false);
        };
        let revoked = watch::channel(false).0;
        let issued = Issued {
            name,
            digest,
            revoked,
        };
        let answer = Answer::Allow {
            grant: grant.clone(),
            token,
        };
        let recorded = pending.send(answer).is_ok();
        if recorded {
            st.grants.insert(grant, issued);
        }
        drop(st);
        let reason = if recorded {
            JoinEnd::Allowed
        } else {
            JoinEnd::RequesterGone
        };
        send(Event::JoinEnded { request, reason });
        Ok(recorded)
    }

    /// A receiver that turns true when grant `id` is revoked; `None` once
    /// it is.
    pub(crate) fn watch(&self, id: &str) -> Option<watch::Receiver<bool>> {
        self.state().grants.get(id).map(|g| g.revoked.subscribe())
    }

    pub(crate) fn name(&self, id: &str) -> Option<String> {
        self.state().grants.get(id).map(|g| g.name.clone())
    }

    pub(crate) fn grants(&self) -> Vec<GrantEntry> {
        let st = self.state();
        let mut grants: Vec<GrantEntry> = st
            .grants
            .iter()
            .map(|(id, g)| GrantEntry {
                grant: id.clone(),
                name: g.name.clone(),
            })
            .collect();
        grants.sort_by(|a, b| a.grant.cmp(&b.grant));
        grants
    }

    /// Ends grant `id`: returns its token's digest for the caller to
    /// forget, and closes its connections.
    pub(crate) fn revoke(&self, id: &str) -> Result<[u8; 32], ErrorBody> {
        let issued = self.state().grants.remove(id);
        let Some(issued) = issued else {
            return Err(body(ErrorCode::UnknownJoin, "no grant has that id"));
        };
        issued.revoked.send_replace(true);
        Ok(issued.digest)
    }
}

/// Counts a host subscriber for as long as it lives. When the last one
/// goes, pending requests end `host_gone`: nobody would see them.
pub(crate) struct HostWatch<'a> {
    pairing: &'a Pairing,
    send: &'a (dyn Fn(Event) + Sync),
}

impl Drop for HostWatch<'_> {
    fn drop(&mut self) {
        let mut st = self.pairing.state();
        st.host_subscribers -= 1;
        if st.host_subscribers == 0 {
            end_all(&mut st, self.send);
        }
    }
}

fn end_all(st: &mut State, send: &dyn Fn(Event)) {
    for (request, (_, pending)) in st.pending.drain() {
        let _ = pending.send(Answer::HostGone);
        send(Event::JoinEnded {
            request,
            reason: JoinEnd::HostGone,
        });
    }
}

/// The effective `sessions.auto_allow_join`, on unless set otherwise.
pub(crate) fn auto_allow_join(settings: &[Setting]) -> bool {
    let key = Key::AutoAllowJoin;
    let text = settings.iter().find(|s| s.key == key.name());
    let text = text.map_or(key.default_text(), |s| s.value.as_str());
    key.parse(text) != Ok(Parsed::Switch(false))
}

/// `what` (a join name, a window title) is shown to the person as written.
pub(crate) fn check_label(what: &str, text: &str) -> Result<(), ErrorBody> {
    let count = text.chars().count();
    if count == 0 || count > MAX_LABEL || text.chars().any(char::is_control) {
        let e = format!("{what} has 1 to {MAX_LABEL} characters and no control characters");
        return Err(body(ErrorCode::BadRequest, e));
    }
    Ok(())
}

pub(crate) fn not_joinable() -> ErrorBody {
    body(
        ErrorCode::NotJoinable,
        "the workspace is not open to join requests; the person must allow joining in the browser window",
    )
}

fn body(code: ErrorCode, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_protocol::settings::Source;

    #[test]
    fn auto_allow_join_is_on_unless_set_off() {
        let set = |value: &str| Setting {
            key: Key::AutoAllowJoin.name().into(),
            value: value.into(),
            source: Source::File,
        };
        assert!(auto_allow_join(&[]));
        assert!(auto_allow_join(&[set("on")]));
        assert!(!auto_allow_join(&[set("off")]));
    }

    #[test]
    fn unprompted_joins_stop_at_the_grant_cap() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), &send);
        let _host = pairing.host_subscribed(&send);
        let approval = |n: usize| Approval {
            grant: format!("g{n}"),
            token: String::new(),
            digest: [0; 32],
        };
        for n in 0..MAX_AUTO_GRANTS {
            pairing.admit("agent".into(), approval(n), &send).unwrap();
        }
        let full = pairing.admit("agent".into(), approval(MAX_AUTO_GRANTS), &send);
        assert_eq!(full.unwrap_err().code, ErrorCode::Busy);
        pairing.revoke("g0").unwrap();
        pairing.admit("agent".into(), approval(0), &send).unwrap();
    }

    /// An approval that lands as the requester's time runs out stands: the
    /// requester finds it instead of reporting a timeout.
    #[test]
    fn an_answer_that_beats_expiry_is_kept() {
        let pairing = Pairing::default();
        let events = Mutex::new(Vec::new());
        let send = |e| events.lock().unwrap().push(e);
        pairing.set_advert(1, Some("w".into()), &send);
        let _host = pairing.host_subscribed(&send);
        let mut waiting = pairing.ask("agent".into(), &send).unwrap();
        let approval = Approval {
            grant: "g1".into(),
            token: "t".into(),
            digest: [0; 32],
        };
        assert!(
            pairing
                .answer(waiting.request, Some(approval), &send)
                .unwrap()
        );
        assert!(!pairing.expire(waiting.request, &send));
        let kept = waiting.answer.try_recv();
        assert!(matches!(kept, Ok(Answer::Allow { ref grant, .. }) if grant == "g1"));
        assert_eq!(pairing.grants().len(), 1);
    }

    /// A requester that leaves between approval and taking its token
    /// leaves no grant behind.
    #[test]
    fn an_approval_nobody_took_is_withdrawn() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), &send);
        let _host = pairing.host_subscribed(&send);
        let waiting = pairing.ask("agent".into(), &send).unwrap();
        let approval = Approval {
            grant: "g1".into(),
            token: "t".into(),
            digest: [0; 32],
        };
        assert!(
            pairing
                .answer(waiting.request, Some(approval), &send)
                .unwrap()
        );
        drop(waiting);
        assert!(pairing.grants().is_empty());
        assert!(pairing.watch("g1").is_none());
    }
}
