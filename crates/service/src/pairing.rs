//! Joining a workspace by approval (#814). A client with no token asks to
//! join a workspace that the person's host app made joinable; the host app
//! approves or denies it, and an approval becomes a revocable grant.
//!
//! Only host-token connections advertise, answer and revoke, so an agent
//! never approves its own request. A request lives only while its asking
//! connection waits, at most [`JOIN_TIMEOUT`] by default.
//!
//! A grant in a window on the person's profile (#105) has a [`JoinScope`],
//! also one `sessions.auto_allow_join` let in: "this time" ends once no
//! connection has held the grant for a while or after a day; "always for
//! this project" lets a later request reporting the same project join with
//! no prompt.
//!
//! No event is sent under the lock, for the order `Stream::send_marked`
//! names: what a change ends is collected under it and announced after.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clast_browser_protocol::settings::{self, Key, Parsed, Setting, Source};
use clast_browser_protocol::{
    AgentMark, ErrorBody, ErrorCode, Event, GrantEntry, JoinEnd, JoinRole, JoinScope, JournalAgent,
    TabAgent,
};
use tokio::sync::{oneshot, watch};

use crate::identity;
use crate::notes::Handover;
use crate::spaces::Admission;
use crate::tab_lifecycle::SharedTab;

/// How long a person has to answer a join request.
pub(crate) const JOIN_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const SHARE_CODE_TTL: Duration = Duration::from_secs(10 * 60);

/// How long a "this time" grant lasts with no connection holding it.
pub(crate) const THIS_TIME_IDLE: Duration = Duration::from_secs(2 * 60);

/// The longest a "this time" grant lasts.
pub(crate) const THIS_TIME_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// Join requests a workspace holds at once; more answer `busy`.
const MAX_PENDING: usize = 8;

/// Grants a workspace holds before an unprompted join answers `busy`.
const MAX_AUTO_GRANTS: usize = 64;

/// Longest join name or window title, in characters.
const MAX_LABEL: usize = 100;

/// Longest project path, in characters.
const MAX_PROJECT: usize = 1024;

#[derive(Default)]
pub(crate) struct Pairing {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The connection that made the workspace joinable, and the title it
    /// gave.
    advert: Option<(u64, String)>,
    /// A window on the person's profile; once set, it stays.
    profile: bool,
    focused_unix_ms: Option<u64>,
    next_request: u64,
    pending: HashMap<u64, Pending>,
    /// Requests [`Pairing::ask`] is announcing. One that ends meanwhile
    /// leaves its end here, for `ask` to announce after the request.
    announcing: HashMap<u64, Option<JoinEnd>>,
    grants: HashMap<String, Issued>,
    share_host: Option<u64>,
    shares: HashMap<[u8; 32], Share>,
    /// Host connections subscribed to the workspace's events: the only
    /// ones that see a request.
    host_subscribers: usize,
}

impl State {
    /// The event that says `request` ended, for the caller to send once it
    /// released the lock. `None` when [`Pairing::ask`] sends it.
    fn ended(&mut self, request: u64, reason: JoinEnd) -> Option<Event> {
        if let Some(end) = self.announcing.get_mut(&request) {
            *end = Some(reason);
            return None;
        }
        Some(Event::JoinEnded { request, reason })
    }

    /// Ends every pending request with `host_gone` and returns the events
    /// that say so, as [`State::ended`] does.
    fn end_all(&mut self) -> Vec<Event> {
        let pending = std::mem::take(&mut self.pending);
        let ended = pending.into_iter().filter_map(|(request, pending)| {
            let _ = pending.answer.send(Answer::HostGone);
            self.ended(request, JoinEnd::HostGone)
        });
        ended.collect()
    }
}

struct Share {
    scope: SharedTab,
    notes: Handover,
    deadline: Instant,
    expires: SystemTime,
}

impl Share {
    fn live(&self) -> bool {
        Instant::now() < self.deadline && SystemTime::now() < self.expires
    }
}

/// A waiting request: who asks, and the channel its answer goes to.
struct Pending {
    who: Requester,
    answer: oneshot::Sender<Answer>,
}

/// Who asks to join, and for what.
#[derive(Clone)]
pub(crate) struct Requester {
    pub(crate) name: String,
    pub(crate) project: Option<String>,
    /// For its project's own space instead of the window.
    pub(crate) own_space: bool,
    pub(crate) role: JoinRole,
}

struct Issued {
    /// The request it answered. An "always for this project" approval
    /// covers later requests for the same thing only: one for the
    /// project's own space never opens the window, nor the reverse.
    who: Requester,
    mark: AgentMark,
    /// `None`: until revoked.
    scope: Option<JoinScope>,
    /// Issued under the profile rule: in a window already on the profile.
    profile: bool,
    digest: [u8; 32],
    tab: Option<SharedTab>,
    revoked: watch::Sender<bool>,
    /// Wall-clock times: a Mac's monotonic clock stops while it sleeps,
    /// and "this time" counts the hours the person lived through.
    issued_at: SystemTime,
    /// Connections holding the grant now.
    held: usize,
    /// When the last one let go; also set at issue.
    idle_since: Option<SystemTime>,
    /// Ticks whenever `held` changes, for the "this time" timer.
    changed: watch::Sender<()>,
}

impl Issued {
    /// `others`: the workspace's grants, whose marks it differs from.
    fn new(
        others: &HashMap<String, Issued>,
        who: Requester,
        scope: Option<JoinScope>,
        profile: bool,
        digest: [u8; 32],
    ) -> Self {
        let now = SystemTime::now();
        Self {
            mark: identity::mark(others.values().map(|g| &g.mark), &who.name),
            who,
            scope,
            profile,
            digest,
            tab: None,
            revoked: watch::channel(false).0,
            issued_at: now,
            held: 0,
            idle_since: Some(now),
            changed: watch::channel(()).0,
        }
    }

    /// How a tab shows this grant's agent.
    fn tab_agent(&self, id: &str) -> TabAgent {
        TabAgent {
            grant: id.to_owned(),
            name: self.who.name.clone(),
            mark: self.mark.clone(),
        }
    }

    /// The tab its code was for, of a tab grant.
    fn root(&self) -> Option<&str> {
        self.tab.as_ref().map(|share| share.root.as_str())
    }

    /// Whether it is an "always" approval that covers `who`'s request.
    fn always(&self, who: &Requester) -> bool {
        self.scope == Some(JoinScope::Project)
            && who.role.is_agent()
            && who.project.is_some()
            && self.who.project == who.project
            && self.who.own_space == who.own_space
    }
}

pub(crate) enum Answer {
    /// Approved: the grant is recorded and its token already works.
    Allow {
        grant: String,
        token: String,
    },
    /// Approved for the project's own space, for `scope`: the requester's
    /// side opens the space and issues the grant there
    /// ([`Pairing::issue`]).
    OwnSpace {
        scope: Option<JoinScope>,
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
            // connect ([`Pairing::hold`] finds nothing).
            st.grants.remove(&grant);
        }
    }
}

/// A connection holding a grant; dropping it lets go.
pub(crate) struct Held<'a> {
    pairing: &'a Pairing,
    /// Who the journal says acts on the connection, also as its grant ends.
    pub(crate) agent: JournalAgent,
    pub(crate) revoked: watch::Receiver<bool>,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut st = self.pairing.state();
        if let Some(issued) = st.grants.get_mut(&self.agent.grant) {
            issued.held -= 1;
            if issued.held == 0 {
                issued.idle_since = Some(SystemTime::now());
            }
            issued.changed.send_replace(());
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
    /// that with `None`. Stopping ends pending requests. Marking it a
    /// `profile` window ends every grant not issued under the profile rule
    /// and returns their digests for the caller to forget.
    pub(crate) fn set_advert(
        &self,
        conn: u64,
        title: Option<String>,
        profile: bool,
        send: &dyn Fn(Event),
    ) -> Vec<[u8; 32]> {
        let mut st = self.state();
        let mut unanswered = Vec::new();
        match title {
            Some(title) => st.advert = Some((conn, title)),
            None => {
                st.advert = None;
                unanswered = st.end_all();
            }
        }
        let ended = match profile {
            true => Self::end_before_profile(&mut st),
            false => Vec::new(),
        };
        drop(st);
        unanswered.into_iter().for_each(send);
        ended
    }

    /// Marks the window as one on the person's profile and ends the grants
    /// not issued under that rule.
    fn end_before_profile(st: &mut State) -> Vec<[u8; 32]> {
        st.profile = true;
        let ended: Vec<String> = st
            .grants
            .iter()
            .filter(|(_, g)| !g.profile && g.tab.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        ended
            .iter()
            .filter_map(|id| st.grants.remove(id))
            .map(|g| {
                g.revoked.send_replace(true);
                g.digest
            })
            .collect()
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
            let ended = st.end_all();
            drop(st);
            ended.into_iter().for_each(send);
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
        who: Requester,
        send: &'a (dyn Fn(Event) + Sync),
    ) -> Result<Waiting<'a>, ErrorBody> {
        check_request(&who)?;
        let mut st = self.state();
        check_listening(&st)?;
        if st.pending.len() >= MAX_PENDING {
            return Err(body(ErrorCode::Busy, "too many join requests are waiting"));
        }
        st.next_request += 1;
        let request = st.next_request;
        let (answer, waiting) = oneshot::channel();
        let entry = Pending {
            who: who.clone(),
            answer,
        };
        st.pending.insert(request, entry);
        st.announcing.insert(request, None);
        drop(st);
        send(Event::JoinRequested {
            request,
            name: who.name,
            project: who.project,
            own_space: who.own_space,
            role: who.role,
        });
        let ended = self.state().announcing.remove(&request).flatten();
        if let Some(reason) = ended {
            send(Event::JoinEnded { request, reason });
        }
        Ok(Waiting {
            pairing: self,
            send,
            request,
            answer: waiting,
        })
    }

    /// Whether `who`'s request could reach the person here now.
    pub(crate) fn check(&self, who: &Requester) -> Result<(), ErrorBody> {
        check_request(who)?;
        check_listening(&self.state())
    }

    /// Grants an agent's join with no prompt when nobody needs to be asked:
    /// a project the person approved "always" here, or `auto_allow`
    /// (`sessions.auto_allow_join`), which lasts "this time" in a profile
    /// window. Checks the same conditions as [`Pairing::ask`] and tells the
    /// host who joined.
    /// `None` when the person must be asked. Admitted under a project, it
    /// replaces that project's grants no connection holds, so one project
    /// joining again and again keeps one entry, and returns their digests
    /// for the caller to forget.
    pub(crate) fn admit(
        &self,
        who: Requester,
        auto_allow: bool,
        approval: Approval,
        send: &dyn Fn(Event),
    ) -> Result<Option<Vec<[u8; 32]>>, ErrorBody> {
        check_request(&who)?;
        let mut st = self.state();
        check_listening(&st)?;
        if !who.role.is_agent() {
            return Ok(None);
        }
        let profile = st.profile;
        let always = st
            .grants
            .values()
            .any(|g| g.always(&who) && g.profile == profile);
        let scope = match always {
            true => Some(JoinScope::Project),
            false if auto_allow => profile.then_some(JoinScope::ThisTime),
            false => return Ok(None),
        };
        let grant = approval.grant.clone();
        let replaced = issue_unprompted(&mut st, who.clone(), scope, approval)?;
        drop(st);
        send(Event::Joined {
            grant,
            name: who.name,
            project: who.project,
            own_space: false,
        });
        Ok(Some(replaced))
    }

    /// For a project's own space: whether an "always" approval covers
    /// `who`'s request.
    pub(crate) fn always(&self, who: &Requester) -> bool {
        self.state().grants.values().any(|g| g.always(who))
    }

    /// For a project's own space: records the grant of a request a window
    /// let in. One nobody was asked for replaces unheld ones and is capped
    /// as [`Pairing::admit`] does; the digests it replaced are the caller's
    /// to forget. `None` when the "always" approval it rests on is gone,
    /// checked under the lock that revokes it.
    pub(crate) fn issue(
        &self,
        who: Requester,
        how: Admission,
        approval: Approval,
    ) -> Result<Option<Vec<[u8; 32]>>, ErrorBody> {
        let mut st = self.state();
        let scope = match how {
            Admission::Approved(scope) => {
                let issued = Issued::new(&st.grants, who, scope, false, approval.digest);
                st.grants.insert(approval.grant, issued);
                return Ok(Some(Vec::new()));
            }
            Admission::Always if !st.grants.values().any(|g| g.always(&who)) => return Ok(None),
            Admission::Always => Some(JoinScope::Project),
            Admission::Auto => Some(JoinScope::ThisTime),
        };
        issue_unprompted(&mut st, who, scope, approval).map(Some)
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
    /// was recorded, false when the requester had already left. `scope`
    /// absent means until revoked, or "this time" in a profile window.
    /// `own_space` absent means what the agent asked for; an approval for
    /// the project's own space records nothing here and is false.
    pub(crate) fn answer(
        &self,
        request: u64,
        approval: Option<Approval>,
        scope: Option<JoinScope>,
        own_space: Option<bool>,
        send: &dyn Fn(Event),
    ) -> Result<bool, ErrorBody> {
        let mut st = self.state();
        let Some(asked) = st.pending.get(&request) else {
            return Err(body(
                ErrorCode::UnknownJoin,
                "no pending join request has that id",
            ));
        };
        // Checked before the request is taken, so it stays answerable. A
        // denial ignores the scope.
        match scope.filter(|_| approval.is_some()) {
            Some(JoinScope::Unknown) => {
                return Err(body(ErrorCode::BadRequest, "unknown join scope"));
            }
            Some(JoinScope::Project) if asked.who.project.is_none() => {
                let e = "the request reported no project; allow it this time instead";
                return Err(body(ErrorCode::BadRequest, e));
            }
            _ => {}
        }
        let own_space = own_space.unwrap_or(asked.who.own_space);
        if approval.is_some() && own_space && asked.who.project.is_none() {
            return Err(no_project());
        }
        if approval.is_some() && !asked.who.role.is_agent() {
            if own_space {
                return Err(body(ErrorCode::BadRequest, FEATURE_NO_SPACE));
            }
            if scope == Some(JoinScope::Project) {
                let e =
                    "a feature is approved each time it asks; allow it this time or until revoked";
                return Err(body(ErrorCode::BadRequest, e));
            }
        }
        let Some(Pending {
            who,
            answer: pending,
        }) = st.pending.remove(&request)
        else {
            unreachable!("found above under the same lock");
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
            let ended = st.ended(request, reason);
            drop(st);
            ended.into_iter().for_each(send);
            return Ok(false);
        };
        let profile = st.profile;
        let scope = scope.or(profile.then_some(JoinScope::ThisTime));
        let answer = if own_space {
            Answer::OwnSpace { scope }
        } else {
            Answer::Allow {
                grant: grant.clone(),
                token,
            }
        };
        let taken = pending.send(answer).is_ok();
        let recorded = taken && !own_space;
        if recorded {
            let issued = Issued::new(&st.grants, who, scope, profile, digest);
            st.grants.insert(grant, issued);
        }
        let reason = if taken {
            JoinEnd::Allowed
        } else {
            JoinEnd::RequesterGone
        };
        let ended = st.ended(request, reason);
        drop(st);
        ended.into_iter().for_each(send);
        Ok(recorded)
    }

    pub(crate) fn tab_share_host(&self, host: u64) -> Vec<[u8; 32]> {
        let mut st = self.state();
        st.share_host = Some(host);
        end_tab_shares(&mut st, None)
    }

    pub(crate) fn tab_share_host_gone(&self, host: u64) -> Vec<[u8; 32]> {
        let mut st = self.state();
        if st.share_host != Some(host) {
            return Vec::new();
        }
        st.share_host = None;
        end_tab_shares(&mut st, None)
    }

    pub(crate) fn share_tab(
        &self,
        scope: SharedTab,
        notes: Handover,
        digest: [u8; 32],
        ttl: Duration,
    ) -> Result<u64, ErrorBody> {
        let mut st = self.state();
        if st.share_host.is_none() {
            return Err(body(
                ErrorCode::Forbidden,
                "tab sharing requires a live app host",
            ));
        }
        let tab = scope.root.as_str();
        if st.grants.values().any(|g| g.root() == Some(tab)) {
            return Err(body(ErrorCode::Busy, "this tab is already shared"));
        }
        st.shares
            .retain(|_, share| share.scope.root != tab && share.live());
        let expires = SystemTime::now() + ttl;
        let expires_at = expires
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        st.shares.insert(
            digest,
            Share {
                scope,
                notes,
                deadline: Instant::now() + ttl,
                expires,
            },
        );
        Ok(expires_at)
    }

    pub(crate) fn has_live_share(&self, digest: &[u8; 32]) -> bool {
        self.state().shares.get(digest).is_some_and(Share::live)
    }

    /// Consumes the approval and records the grant under the same lock as
    /// a replacement, stop, tab close, or host disconnect. `hand_over` sends the
    /// code's notes and tells what the grant has none of
    /// ([`SharedTab::notes_after`]), before anyone can see the grant.
    pub(crate) fn claim_tab(
        &self,
        digest: &[u8; 32],
        mint: impl FnOnce() -> Approval,
        hand_over: impl FnOnce(&Handover) -> u64,
    ) -> Option<(SharedTab, Approval)> {
        let mut st = self.state();
        let mut share = st.shares.remove(digest)?;
        if !share.live() {
            return None;
        }
        share.scope.notes_after = hand_over(&share.notes);
        let approval = mint();
        let who = Requester {
            name: "Shared tab agent".into(),
            project: None,
            own_space: false,
            role: JoinRole::Tab,
        };
        let mut issued = Issued::new(&st.grants, who, None, false, approval.digest);
        issued.tab = Some(share.scope.clone());
        st.grants.insert(approval.grant.clone(), issued);
        Some((share.scope, approval))
    }

    /// Whether grant `id` is that of a shared tab's agent.
    pub(crate) fn is_tab_grant(&self, id: &str) -> bool {
        let st = self.state();
        st.grants.get(id).is_some_and(|g| g.tab.is_some())
    }

    /// The agents that claimed a tab, first to last, and what each has.
    pub(crate) fn shared_tabs(&self) -> Vec<(TabAgent, SharedTab)> {
        let st = self.state();
        let mut claimed: Vec<_> = (st.grants.iter())
            .filter_map(|(id, g)| Some((g.issued_at, g.tab_agent(id), g.tab.clone()?)))
            .collect();
        claimed.sort_by_key(|(at, ..)| *at);
        let claimed = claimed.into_iter();
        claimed.map(|(_, agent, share)| (agent, share)).collect()
    }

    pub(crate) fn stop_sharing(&self, tab: &str) -> Vec<[u8; 32]> {
        end_tab_shares(&mut self.state(), Some(tab))
    }

    /// A connection holding grant `id`, with a receiver that turns true
    /// when the grant ends; `None` once it has.
    /// A "this time" grant past its end counts as ended even before its
    /// timer removes it, given its limits `idle` and `max`.
    pub(crate) fn hold(&self, id: &str, idle: Duration, max: Duration) -> Option<Held<'_>> {
        let mut st = self.state();
        let issued = st.grants.get_mut(id)?;
        if this_time_end(issued, idle, max).is_some_and(|end| end <= SystemTime::now()) {
            return None;
        }
        issued.held += 1;
        issued.idle_since = None;
        issued.changed.send_replace(());
        Some(Held {
            pairing: self,
            agent: JournalAgent {
                grant: id.to_owned(),
                name: issued.who.name.clone(),
                role: matches!(issued.who.role, JoinRole::App | JoinRole::Tab)
                    .then_some(issued.who.role),
            },
            revoked: issued.revoked.subscribe(),
        })
    }

    /// For a "this time" grant: when it ends unless held again, given how
    /// long it may sit unheld (`idle`) and last (`max`), and a receiver
    /// that ticks when that may change. `None` for any other grant, or
    /// once it has ended.
    pub(crate) fn this_time(
        &self,
        id: &str,
        idle: Duration,
        max: Duration,
    ) -> Option<(SystemTime, watch::Receiver<()>)> {
        let st = self.state();
        let issued = st.grants.get(id)?;
        let end = this_time_end(issued, idle, max)?;
        Some((end, issued.changed.subscribe()))
    }

    /// Whether the workspace is a window on the person's profile.
    pub(crate) fn is_profile(&self) -> bool {
        self.state().profile
    }

    /// The name and reported project of grant `id`, while it exists.
    pub(crate) fn agent(&self, id: &str) -> Option<(String, Option<String>)> {
        let st = self.state();
        let g = st.grants.get(id)?;
        Some((g.who.name.clone(), g.who.project.clone()))
    }

    /// Whether grant `id` exists and is not past its "this time" end,
    /// given the limits `idle` and `max`, even before its timer removes it.
    pub(crate) fn live(&self, id: &str, idle: Duration, max: Duration) -> bool {
        let st = self.state();
        st.grants
            .get(id)
            .is_some_and(|g| this_time_end(g, idle, max).is_none_or(|end| end > SystemTime::now()))
    }

    /// The role pending request `request` asked for, while it waits.
    pub(crate) fn asked_role(&self, request: u64) -> Option<JoinRole> {
        self.state().pending.get(&request).map(|p| p.who.role)
    }

    /// Who grant `id` was issued to, while it exists.
    pub(crate) fn role(&self, id: &str) -> Option<JoinRole> {
        self.state().grants.get(id).map(|g| g.who.role)
    }

    pub(crate) fn name(&self, id: &str) -> Option<String> {
        self.state().grants.get(id).map(|g| g.who.name.clone())
    }

    /// How a tab shows the agent of grant `id`, while it exists.
    pub(crate) fn tab_agent(&self, id: &str) -> Option<TabAgent> {
        self.state().grants.get(id).map(|g| g.tab_agent(id))
    }

    pub(crate) fn grants(&self) -> Vec<GrantEntry> {
        let st = self.state();
        let mut grants: Vec<GrantEntry> = st
            .grants
            .iter()
            .map(|(id, g)| GrantEntry {
                grant: id.clone(),
                name: g.who.name.clone(),
                scope: g.scope,
                project: g.who.project.clone(),
                own_space: false,
                mark: Some(g.mark.clone()),
                role: g.who.role,
                tab: g.root().map(str::to_owned),
                connected: g.held > 0,
            })
            .collect();
        grants.sort_by(|a, b| a.grant.cmp(&b.grant));
        grants
    }

    /// Ends "this time" grant `id` if its end has passed, checked under the
    /// same lock as [`Pairing::hold`], so a connection that took it just
    /// before keeps it. Its digest when it ended.
    pub(crate) fn end_if_due(&self, id: &str, idle: Duration, max: Duration) -> Option<[u8; 32]> {
        let mut st = self.state();
        let end = this_time_end(st.grants.get(id)?, idle, max)?;
        if end > SystemTime::now() {
            return None;
        }
        let issued = st.grants.remove(id)?;
        issued.revoked.send_replace(true);
        Some(issued.digest)
    }

    /// Ends grant `id`, and with an "always for this project" grant every
    /// other one of that project: returns their tokens' digests for the
    /// caller to forget, and closes their connections.
    pub(crate) fn revoke(&self, id: &str) -> Result<Vec<[u8; 32]>, ErrorBody> {
        let mut st = self.state();
        let Some(issued) = st.grants.remove(id) else {
            return Err(body(ErrorCode::UnknownJoin, "no grant has that id"));
        };
        let mut ended = vec![issued];
        if ended[0].scope == Some(JoinScope::Project) {
            let project = ended[0].who.project.clone();
            let same: Vec<String> = st
                .grants
                .iter()
                .filter(|(_, g)| g.scope == Some(JoinScope::Project) && g.who.project == project)
                .map(|(id, _)| id.clone())
                .collect();
            ended.extend(same.iter().filter_map(|id| st.grants.remove(id)));
        }
        drop(st);
        Ok(ended
            .into_iter()
            .map(|g| {
                g.revoked.send_replace(true);
                g.digest
            })
            .collect())
    }
}

fn end_tab_shares(st: &mut State, tab: Option<&str>) -> Vec<[u8; 32]> {
    let matches = |root: &str| tab.is_none_or(|tab| tab == root);
    st.shares.retain(|_, share| !matches(&share.scope.root));
    let mut ended = Vec::new();
    st.grants.retain(|_, grant| {
        if grant.root().is_some_and(matches) {
            grant.revoked.send_replace(true);
            ended.push(grant.digest);
            false
        } else {
            true
        }
    });
    ended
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
            let ended = st.end_all();
            drop(st);
            ended.into_iter().for_each(self.send);
        }
    }
}

/// When a "this time" grant ends unless held again; `None` for another scope.
fn this_time_end(issued: &Issued, idle: Duration, max: Duration) -> Option<SystemTime> {
    if issued.scope != Some(JoinScope::ThisTime) {
        return None;
    }
    let end = issued.issued_at + max;
    Some(issued.idle_since.map_or(end, |since| end.min(since + idle)))
}

/// Whether a request could reach the person now.
fn check_listening(st: &State) -> Result<(), ErrorBody> {
    if st.advert.is_none() {
        return Err(not_joinable());
    }
    if st.host_subscribers == 0 {
        return Err(body(
            ErrorCode::HostGone,
            "no host is listening for requests",
        ));
    }
    Ok(())
}

/// Records a grant nobody was asked for. With "always", it replaces the
/// grants of the same approval no connection holds.
fn issue_unprompted(
    st: &mut State,
    who: Requester,
    scope: Option<JoinScope>,
    approval: Approval,
) -> Result<Vec<[u8; 32]>, ErrorBody> {
    let unheld: Vec<String> = st
        .grants
        .iter()
        .filter(|(_, g)| scope == g.scope && g.always(&who) && g.held == 0)
        .map(|(id, _)| id.clone())
        .collect();
    // Nobody approves these one by one, so a looping client could
    // otherwise grow the grant list without bound. Checked before any
    // grant is replaced, so a refusal keeps the project's approval.
    if st.grants.len() - unheld.len() >= MAX_AUTO_GRANTS {
        let e = "too many agents have joined; revoke some in Manage Approved Agents";
        return Err(body(ErrorCode::Busy, e));
    }
    let replaced = unheld
        .iter()
        .filter_map(|id| st.grants.remove(id))
        .map(|g| {
            g.revoked.send_replace(true);
            g.digest
        })
        .collect();
    let issued = Issued::new(&st.grants, who, scope, st.profile, approval.digest);
    st.grants.insert(approval.grant, issued);
    Ok(replaced)
}

fn no_project() -> ErrorBody {
    let e = "a space of its own belongs to a project, and the request reported none";
    body(ErrorCode::BadRequest, e)
}

/// A feature works with the agent's tabs, so it never gets a space of its own.
const FEATURE_NO_SPACE: &str =
    "a feature joins the window it asked through, never a space of its own";

fn check_request(who: &Requester) -> Result<(), ErrorBody> {
    check_label("a join name", &who.name)?;
    match who.role {
        JoinRole::Agent => {}
        JoinRole::Feature if who.own_space => {
            return Err(body(ErrorCode::BadRequest, FEATURE_NO_SPACE));
        }
        JoinRole::Feature => {}
        JoinRole::App => {
            return Err(body(
                ErrorCode::BadRequest,
                "only the owner issues app grants",
            ));
        }
        JoinRole::Tab => return Err(body(ErrorCode::BadRequest, "claim a code to join a tab")),
        JoinRole::Unknown => return Err(body(ErrorCode::BadRequest, "unknown join role")),
    }
    let Some(project) = &who.project else {
        return if who.own_space {
            Err(no_project())
        } else {
            Ok(())
        };
    };
    let count = project.chars().count();
    if count == 0 || count > MAX_PROJECT || project.chars().any(char::is_control) {
        let e = format!("a project has 1 to {MAX_PROJECT} characters and no control characters");
        return Err(body(ErrorCode::BadRequest, e));
    }
    Ok(())
}

/// `sessions.auto_allow_join` as a flag or variable fixed it at start;
/// `None` when the file decides.
pub(crate) fn fixed_auto_allow_join(settings: &[Setting]) -> Option<bool> {
    let key = Key::AutoAllowJoin;
    let set = settings.iter().find(|s| s.key == key.name())?;
    matches!(set.source, Source::Flag | Source::Env)
        .then(|| key.parse(&set.value) == Ok(Parsed::Switch(true)))
}

/// `sessions.auto_allow_join` in `state_dir`'s file now, on by default. A
/// file that cannot be read asks the person.
pub(crate) fn auto_allow_join(state_dir: &Path) -> bool {
    settings::File::read(state_dir)
        .is_ok_and(|file| file.get(Key::AutoAllowJoin).is_none_or(|v| v == "on"))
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

    fn approval(grant: &str) -> Approval {
        Approval {
            grant: grant.into(),
            token: "t".into(),
            digest: [0; 32],
        }
    }

    fn who(name: &str, project: Option<&str>, own_space: bool) -> Requester {
        Requester {
            name: name.into(),
            project: project.map(str::to_owned),
            own_space,
            role: JoinRole::Agent,
        }
    }

    fn agent() -> Requester {
        who("agent", None, false)
    }

    fn feature(project: Option<&str>) -> Requester {
        Requester {
            role: JoinRole::Feature,
            ..who("reporter", project, false)
        }
    }

    /// "Always" covers the request it answered: one for the window never
    /// opens the project's space, nor the reverse.
    #[test]
    fn an_always_approval_covers_only_what_was_asked_for() {
        let pairing = Pairing::default();
        let always = Some(JoinScope::Project);
        let window = who("a", Some("/p"), false);
        let space = who("a", Some("/p"), true);
        pairing
            .issue(space.clone(), Admission::Approved(always), approval("g1"))
            .unwrap();
        assert!(pairing.always(&space));
        assert!(!pairing.always(&window));
        assert!(!pairing.always(&who("a", Some("/q"), true)));
        // A second agent of the project replaces the unheld grant.
        let again = |grant| {
            let issued = pairing.issue(space.clone(), Admission::Always, approval(grant));
            issued.unwrap()
        };
        assert_eq!(again("g2").unwrap().len(), 1);
        assert_eq!(pairing.grants().len(), 1);
        // Revoked while a third was on its way in: it must ask.
        pairing.revoke("g2").unwrap();
        assert!(again("g3").is_none());
        assert!(pairing.grants().is_empty());
    }

    /// The person may put any request that names a project in its own
    /// space; nothing is then recorded for the window.
    #[test]
    fn the_person_chooses_between_the_window_and_the_space() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), true, &send);
        let _host = pairing.host_subscribed(&send);

        let plain = pairing.ask(agent(), &send).unwrap();
        let ok = Some(approval("g1"));
        let refused = pairing.answer(plain.request, ok, None, Some(true), &send);
        assert_eq!(refused.unwrap_err().code, ErrorCode::BadRequest);

        let mut moved = pairing.ask(who("a", Some("/p"), false), &send).unwrap();
        let ok = Some(approval("g2"));
        let recorded = pairing.answer(moved.request, ok, None, Some(true), &send);
        assert!(!recorded.unwrap());
        let this_time = Some(JoinScope::ThisTime);
        let answer = moved.answer.try_recv().unwrap();
        assert!(matches!(answer, Answer::OwnSpace { scope } if scope == this_time));
        assert!(pairing.grants().is_empty());

        let mut kept = pairing.ask(who("a", Some("/p"), true), &send).unwrap();
        let ok = Some(approval("g3"));
        let recorded = pairing.answer(kept.request, ok, None, Some(false), &send);
        assert!(recorded.unwrap());
        assert!(matches!(
            kept.answer.try_recv().unwrap(),
            Answer::Allow { .. }
        ));
    }

    /// #528: a feature always asks the person, never gets an "always"
    /// approval or a space, and an agent's "always" never admits it.
    #[test]
    fn a_feature_is_always_asked() {
        let pairing = Pairing::default();
        let events = Mutex::new(Vec::new());
        let send = |e| events.lock().unwrap().push(e);
        pairing.set_advert(1, Some("w".into()), false, &send);
        let _host = pairing.host_subscribed(&send);
        let always = Some(JoinScope::Project);
        let project = who("a", Some("/p"), false);
        let waiting = pairing.ask(project.clone(), &send).unwrap();
        assert!(
            pairing
                .answer(waiting.request, Some(approval("g1")), always, None, &send)
                .unwrap()
        );
        assert!(
            pairing
                .admit(project, false, approval("g2"), &send)
                .unwrap()
                .is_some()
        );

        let asked = feature(Some("/p"));
        assert!(
            pairing
                .admit(asked.clone(), true, approval("g3"), &send)
                .unwrap()
                .is_none()
        );
        let space = Requester {
            own_space: true,
            ..asked.clone()
        };
        assert_eq!(
            pairing.ask(space, &send).err().unwrap().code,
            ErrorCode::BadRequest
        );
        let unknown = Requester {
            role: JoinRole::Unknown,
            ..agent()
        };
        assert_eq!(
            pairing.ask(unknown, &send).err().unwrap().code,
            ErrorCode::BadRequest
        );

        let waiting = pairing.ask(asked, &send).unwrap();
        assert!(matches!(
            events.lock().unwrap().last(),
            Some(Event::JoinRequested {
                role: JoinRole::Feature,
                ..
            })
        ));
        let refused = |scope, own_space| {
            let answer = pairing.answer(
                waiting.request,
                Some(approval("g4")),
                scope,
                own_space,
                &send,
            );
            answer.unwrap_err().code
        };
        assert_eq!(refused(always, None), ErrorCode::BadRequest);
        assert_eq!(refused(None, Some(true)), ErrorCode::BadRequest);
        assert!(
            pairing
                .answer(waiting.request, Some(approval("g4")), None, None, &send)
                .unwrap()
        );
        assert_eq!(pairing.role("g4"), Some(JoinRole::Feature));
        let listed = pairing.grants().into_iter().find(|g| g.grant == "g4");
        assert_eq!(listed.unwrap().role, JoinRole::Feature);
    }

    #[test]
    fn auto_allow_join_is_on_unless_set_off() {
        let dir = tempfile::tempdir().unwrap();
        let key = Key::AutoAllowJoin.name();
        assert!(auto_allow_join(dir.path()));
        settings::set(dir.path(), key, "off").unwrap();
        assert!(!auto_allow_join(dir.path()));
        settings::set(dir.path(), key, "on").unwrap();
        assert!(auto_allow_join(dir.path()));
        std::fs::write(settings::path(dir.path()), "not toml [").unwrap();
        assert!(!auto_allow_join(dir.path()));

        let set = |value: &str, source| Setting {
            key: key.into(),
            value: value.into(),
            source,
        };
        assert_eq!(fixed_auto_allow_join(&[]), None);
        assert_eq!(fixed_auto_allow_join(&[set("off", Source::File)]), None);
        assert_eq!(
            fixed_auto_allow_join(&[set("off", Source::Env)]),
            Some(false)
        );
        assert_eq!(
            fixed_auto_allow_join(&[set("on", Source::Flag)]),
            Some(true)
        );
    }

    #[test]
    fn unprompted_joins_stop_at_the_grant_cap() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), false, &send);
        let _host = pairing.host_subscribed(&send);
        for n in 0..MAX_AUTO_GRANTS {
            let admitted = pairing.admit(agent(), true, approval(&format!("g{n}")), &send);
            assert!(admitted.unwrap().is_some());
        }
        let full = pairing.admit(agent(), true, approval("gx"), &send);
        assert_eq!(full.unwrap_err().code, ErrorCode::Busy);
        pairing.revoke("g0").unwrap();
        assert!(
            pairing
                .admit(agent(), true, approval("g0"), &send)
                .unwrap()
                .is_some()
        );
    }

    /// Every end of a request is announced once, after the request, and
    /// never under the lock.
    #[test]
    fn events_are_sent_after_the_lock_is_released() {
        let pairing = Pairing::default();
        let events = Mutex::new(Vec::new());
        let send = |e| {
            assert!(
                pairing.state.try_lock().is_ok(),
                "sent under the lock: {e:?}"
            );
            events.lock().unwrap().push(e);
        };
        let advertise = || pairing.set_advert(1, Some("w".into()), false, &send);
        let ends = |request, reason| {
            let sent = std::mem::take(&mut *events.lock().unwrap());
            assert!(matches!(sent[0], Event::JoinRequested { request: r, .. } if r == request));
            assert_eq!(sent[1..], [Event::JoinEnded { request, reason }]);
        };
        advertise();

        // The last host subscriber goes.
        let host = pairing.host_subscribed(&send);
        let mut waiting = pairing.ask(agent(), &send).unwrap();
        drop(host);
        ends(waiting.request, JoinEnd::HostGone);
        assert!(matches!(waiting.answer.try_recv(), Ok(Answer::HostGone)));

        let _host = pairing.host_subscribed(&send);
        let waiting = pairing.ask(agent(), &send).unwrap();
        pairing.set_advert(1, None, true, &send);
        ends(waiting.request, JoinEnd::HostGone);

        advertise();
        let waiting = pairing.ask(agent(), &send).unwrap();
        pairing.closed(1, &send);
        ends(waiting.request, JoinEnd::HostGone);

        advertise();
        for (approval, reason) in [
            (None, JoinEnd::Denied),
            (Some(approval("g1")), JoinEnd::Allowed),
        ] {
            let waiting = pairing.ask(agent(), &send).unwrap();
            pairing
                .answer(waiting.request, approval, None, None, &send)
                .unwrap();
            ends(waiting.request, reason);
        }
        let waiting = pairing.ask(agent(), &send).unwrap();
        assert!(pairing.expire(waiting.request, &send));
        ends(waiting.request, JoinEnd::Timeout);
    }

    /// A request that ends while it is still being announced: the host
    /// hears of it first, then of its end.
    #[test]
    fn an_end_waits_for_its_request_to_be_announced() {
        let pairing = Pairing::default();
        let events = Mutex::new(Vec::new());
        let keep = |e| events.lock().unwrap().push(e);
        let send = |e| {
            if matches!(e, Event::JoinRequested { .. }) {
                pairing.closed(1, &keep);
            }
            keep(e);
        };
        pairing.set_advert(1, Some("w".into()), false, &keep);
        let _host = pairing.host_subscribed(&keep);
        let waiting = pairing.ask(agent(), &send).unwrap();
        let request = waiting.request;
        drop(waiting);
        let events = events.lock().unwrap();
        assert!(matches!(events[0], Event::JoinRequested { .. }));
        let reason = JoinEnd::HostGone;
        assert_eq!(events[1..], [Event::JoinEnded { request, reason }]);
    }

    /// An approval that lands as the requester's time runs out stands: the
    /// requester finds it instead of reporting a timeout.
    #[test]
    fn an_answer_that_beats_expiry_is_kept() {
        let pairing = Pairing::default();
        let events = Mutex::new(Vec::new());
        let send = |e| events.lock().unwrap().push(e);
        pairing.set_advert(1, Some("w".into()), false, &send);
        let _host = pairing.host_subscribed(&send);
        let mut waiting = pairing.ask(agent(), &send).unwrap();
        let answered = pairing.answer(waiting.request, Some(approval("g1")), None, None, &send);
        assert!(answered.unwrap());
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
        pairing.set_advert(1, Some("w".into()), false, &send);
        let _host = pairing.host_subscribed(&send);
        let waiting = pairing.ask(agent(), &send).unwrap();
        let answered = pairing.answer(waiting.request, Some(approval("g1")), None, None, &send);
        assert!(answered.unwrap());
        drop(waiting);
        assert!(pairing.grants().is_empty());
        assert!(pairing.hold("g1", THIS_TIME_IDLE, THIS_TIME_MAX).is_none());
    }

    /// A "this time" grant past its end can't be held again, even before
    /// its timer removes it (a Mac waking from sleep, say).
    #[test]
    fn an_ended_this_time_grant_cannot_be_held_again() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), true, &send);
        let _host = pairing.host_subscribed(&send);
        let waiting = pairing.ask(agent(), &send).unwrap();
        let answered = pairing.answer(waiting.request, Some(approval("g1")), None, None, &send);
        assert!(answered.unwrap());
        assert!(pairing.hold("g1", Duration::ZERO, THIS_TIME_MAX).is_none());
        assert!(pairing.hold("g1", Duration::ZERO, Duration::ZERO).is_none());
        let held = pairing.hold("g1", THIS_TIME_IDLE, THIS_TIME_MAX).unwrap();
        // Held now, so the idle end no longer applies; only the cap does.
        assert!(
            pairing
                .end_if_due("g1", Duration::ZERO, THIS_TIME_MAX)
                .is_none()
        );
        drop(held);
        assert!(
            pairing
                .end_if_due("g1", THIS_TIME_IDLE, THIS_TIME_MAX)
                .is_none()
        );
        assert!(
            pairing
                .end_if_due("g1", Duration::ZERO, THIS_TIME_MAX)
                .is_some()
        );
        assert!(pairing.grants().is_empty());
    }

    /// A project join refused at the grant cap keeps the project's
    /// approval.
    #[test]
    fn a_project_join_refused_at_the_cap_keeps_the_approval() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), false, &send);
        let _host = pairing.host_subscribed(&send);
        for n in 0..MAX_AUTO_GRANTS {
            let admitted = pairing.admit(agent(), true, approval(&format!("g{n}")), &send);
            assert!(admitted.unwrap().is_some());
        }
        // A prompted approval is not capped.
        let project = who("p", Some("/p"), false);
        let waiting = pairing.ask(project.clone(), &send).unwrap();
        let scope = Some(JoinScope::Project);
        assert!(
            pairing
                .answer(waiting.request, Some(approval("gp")), scope, None, &send)
                .unwrap()
        );
        let refused = pairing.admit(project, true, approval("gq"), &send);
        assert_eq!(refused.unwrap_err().code, ErrorCode::Busy);
        assert!(pairing.grants().iter().any(|g| g.grant == "gp"));
    }

    /// A denial needs no valid scope: one a newer host sends still denies.
    #[test]
    fn a_denial_ignores_its_scope() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), false, &send);
        let _host = pairing.host_subscribed(&send);
        let mut waiting = pairing.ask(agent(), &send).unwrap();
        let denied = pairing.answer(waiting.request, None, Some(JoinScope::Unknown), None, &send);
        assert!(!denied.unwrap());
        assert!(matches!(waiting.answer.try_recv(), Ok(Answer::Deny)));
    }

    /// "This time" ends `idle` after the last holder let go, or `max` after
    /// issue, whichever is first; holding it pushes only the idle end out.
    #[test]
    fn a_this_time_grant_ends_idle_after_its_last_holder_or_at_its_cap() {
        let pairing = Pairing::default();
        let send = |_| {};
        pairing.set_advert(1, Some("w".into()), true, &send);
        let _host = pairing.host_subscribed(&send);
        let waiting = pairing.ask(agent(), &send).unwrap();
        assert!(
            pairing
                .answer(waiting.request, Some(approval("g1")), None, None, &send)
                .unwrap()
        );
        let (idle, max) = (Duration::from_secs(120), Duration::from_secs(86_400));
        let (unheld, _) = pairing.this_time("g1", idle, max).unwrap();
        let held = pairing.hold("g1", idle, max).unwrap();
        let (capped, _) = pairing.this_time("g1", idle, max).unwrap();
        assert!(capped > unheld + Duration::from_secs(3600));
        drop(held);
        let (released, _) = pairing.this_time("g1", idle, max).unwrap();
        assert!(released >= unheld && released < capped);
        assert_eq!(pairing.grants()[0].scope, Some(JoinScope::ThisTime));
    }
}
