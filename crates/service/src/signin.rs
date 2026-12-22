//! Site sign-in for a headless workspace (#106). An agent asks for the
//! person's sign-in to one site; the profile host ([`crate::profile`]) asks
//! the person and exports the site's cookies, which the service copies into
//! the workspace's browser.
//!
//! A saved-login fill shares the store: an agent joined to a profile window
//! asks to fill a saved login into a password, username or email field, and
//! the profile host asks the person unless an approval covers it. Its
//! approvals carry the join grant that asked and never cover a site sign-in,
//! nor the reverse.
//! A fill's "this time" and "always for this site" approvals belong to the
//! grant and site, "always for this project" to the grant's project; all of
//! them end with their grant. The login the person chose for a grant and
//! site is remembered while the grant lives, so a covered fill of either
//! field kind, as on the two pages of an identifier-first sign-in, uses it
//! with no prompt while it is still saved.
//!
//! An approval belongs to the workspace that asked. "This time" and
//! "always for this site" answer later requests of that workspace for that
//! site with no prompt, "always for this project" any request reporting the
//! project. "This time" ends once no agent connection to its workspace has
//! been open for a while, or after a day. A request lives only while its
//! asking connection waits, at most [`crate::pairing::JOIN_TIMEOUT`].

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use clast_browser_protocol::{
    ErrorBody, ErrorCode, Event, JoinEnd, LoginField, SigninEntry, SigninKind, SigninScope,
    SiteCookie,
};
use tokio::sync::{mpsc, oneshot, watch};

/// Requests waiting for the profile host at once; more answer `busy`.
const MAX_PENDING: usize = 8;

/// Most cookies one answer may carry.
const MAX_COOKIES: usize = 1024;

/// Longest project path, in characters.
const MAX_PROJECT: usize = 1024;

#[derive(Default)]
pub(crate) struct Signins {
    state: Mutex<State>,
}

type HostEvents = Box<dyn Fn(Event) + Send + Sync>;

#[derive(Default)]
struct State {
    /// The registered profile host's registration number, and where its
    /// events go.
    host: Option<(u64, HostEvents)>,
    next_host: u64,
    next_request: u64,
    pending: HashMap<u64, Pending>,
    next_approval: u64,
    approvals: HashMap<String, Approval>,
    /// The username the person chose for a login fill, by workspace, join
    /// grant and site, for the grant's life: the next fill of that site
    /// under a covering approval uses it with no prompt.
    chosen: HashMap<(String, String, String), String>,
    /// Each workspace's open agent connections, for "this time".
    holders: HashMap<String, Holders>,
}

struct Pending {
    workspace: String,
    site: String,
    project: Option<String>,
    /// The approval that covers it with no prompt.
    approved: Option<String>,
    /// Set for a login fill: who asked, and the logins it may pick from.
    login: Option<LoginPending>,
    answer: oneshot::Sender<Answer>,
}

struct LoginPending {
    grant: String,
    usernames: Vec<String>,
}

struct Approval {
    workspace: String,
    site: String,
    project: Option<String>,
    /// The join grant of a login fill approval; a site sign-in has none.
    grant: Option<String>,
    scope: SigninScope,
    /// Wall clock, as for join grants: "this time" counts the hours the
    /// person lived through, sleep included.
    issued_at: SystemTime,
}

impl Approval {
    /// The key of the connections whose idleness times "this time": the
    /// workspace's agents for a site sign-in, the grant's for a login fill.
    fn holder(&self) -> String {
        self.grant
            .as_deref()
            .map_or_else(|| self.workspace.clone(), grant_key)
    }
}

/// The holders key of join grant `grant`.
pub(crate) fn grant_key(grant: &str) -> String {
    format!("grant:{grant}")
}

struct Holders {
    held: usize,
    /// When the last one closed, or when the first approval came.
    idle_since: SystemTime,
    /// Ticks whenever `held` changes, for the "this time" timer.
    changed: watch::Sender<()>,
}

impl Holders {
    fn new() -> Self {
        Self {
            held: 0,
            idle_since: SystemTime::now(),
            changed: watch::channel(()).0,
        }
    }
}

pub(crate) enum Answer {
    /// Copy `cookies` under `approval`; `created` when this answer made it.
    /// `host` is the registration that answered ([`Signins::host_is`]).
    Allow {
        approval: String,
        scope: SigninScope,
        cookies: Vec<SiteCookie>,
        created: bool,
        host: u64,
    },
    /// A login fill is approved: fill `username` under `approval`;
    /// `created` when this answer made it.
    Fill {
        approval: String,
        username: String,
        created: bool,
    },
    Deny,
    HostGone,
}

impl Answer {
    /// A login fill's answer: the approval and the login to fill, or why
    /// there is none.
    pub(crate) fn into_fill(self) -> Result<(String, String), ErrorBody> {
        match self {
            Answer::Fill {
                approval, username, ..
            } => Ok((approval, username)),
            Answer::Deny => {
                let e = "the person denied the login fill";
                Err(body(ErrorCode::SigninDenied, e))
            }
            Answer::HostGone => {
                let e = "the profile host went away before it answered";
                Err(body(ErrorCode::HostGone, e))
            }
            Answer::Allow { .. } => Err(body(ErrorCode::Engine, "a site sign-in answered it")),
        }
    }
}

/// How a login fill gets its answer ([`Signins::ask_login`]).
pub(crate) enum Asking<'a> {
    /// An approval covers it and the login is known, the only one saved or
    /// the one chosen before: the approval and the username, no prompt.
    Covered(String, String),
    Waiting(Waiting<'a>),
}

/// An approved request's export: what to write for `site`, under which
/// approval, from which profile host registration.
pub(crate) struct Export {
    pub(crate) site: String,
    pub(crate) approval: String,
    pub(crate) scope: SigninScope,
    pub(crate) host: u64,
    pub(crate) cookies: Vec<SiteCookie>,
}

/// A request its asking connection waits on. One still pending when this
/// drops lost its requester.
pub(crate) struct Waiting<'a> {
    signins: &'a Signins,
    pub(crate) request: u64,
    pub(crate) answer: oneshot::Receiver<Answer>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut st = self.signins.state();
        if let Some(pending) = st.pending.remove(&self.request) {
            notify(
                &st,
                ended(
                    pending.login.is_some(),
                    self.request,
                    JoinEnd::RequesterGone,
                ),
            );
        } else if let Ok(
            Answer::Allow {
                approval,
                created: true,
                ..
            }
            | Answer::Fill {
                approval,
                created: true,
                ..
            },
        ) = self.answer.try_recv()
        {
            // Approved, but nobody took it: nothing was copied or filled
            // under it.
            st.approvals.remove(&approval);
        }
    }
}

/// The registered profile host's link; dropping it ends every pending
/// request `host_gone`.
pub(crate) struct Attached<'a>(&'a Signins);

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state();
        st.host = None;
        for (_, pending) in st.pending.drain() {
            let _ = pending.answer.send(Answer::HostGone);
        }
    }
}

/// An agent connection to a workspace; dropping it lets go.
pub(crate) struct Held<'a> {
    signins: &'a Signins,
    key: String,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut st = self.signins.state();
        if let Some(h) = st.holders.get_mut(&self.key) {
            h.held -= 1;
            if h.held == 0 {
                h.idle_since = SystemTime::now();
            }
            h.changed.send_replace(());
        }
    }
}

impl Signins {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The registered profile host takes requests through `events`.
    pub(crate) fn attach(&self, events: mpsc::UnboundedSender<Event>) -> Attached<'_> {
        self.attach_events(move |event| {
            let _ = events.send(event);
        })
    }

    pub(crate) fn attach_events(
        &self,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> Attached<'_> {
        let mut st = self.state();
        st.next_host += 1;
        st.host = Some((st.next_host, Box::new(events)));
        Attached(self)
    }

    /// Whether registration `host` is still the profile host.
    pub(crate) fn host_is(&self, host: u64) -> bool {
        self.state().host.as_ref().is_some_and(|(h, _)| *h == host)
    }

    /// An agent of `workspace` asks for `site`. Fails at once without a
    /// profile host; otherwise the host hears of it, with the approval
    /// that covers it, if any. `limits` are "this time"'s idle and max.
    pub(crate) fn ask(
        &self,
        workspace: &str,
        site: &str,
        project: Option<String>,
        limits: (Duration, Duration),
    ) -> Result<Waiting<'_>, ErrorBody> {
        check_site(site)?;
        check_project(project.as_deref())?;
        let mut st = self.state();
        if st.host.is_none() {
            let e = "no profile host is registered: the Clast Browser app is not running";
            return Err(body(ErrorCode::HostUnavailable, e));
        }
        if st.pending.len() >= MAX_PENDING {
            return Err(body(ErrorCode::Busy, "too many site sign-ins are waiting"));
        }
        let approved = covering(&st, None, workspace, site, project.as_deref(), limits);
        st.next_request += 1;
        let request = st.next_request;
        let (answer, waiting) = oneshot::channel();
        st.pending.insert(
            request,
            Pending {
                workspace: workspace.to_owned(),
                site: site.to_owned(),
                project: project.clone(),
                approved: approved.as_ref().map(|(id, _)| id.clone()),
                login: None,
                answer,
            },
        );
        notify(
            &st,
            Event::SiteSigninRequested {
                request,
                workspace: workspace.to_owned(),
                site: site.to_owned(),
                project,
                approved: approved.map(|(_, scope)| scope),
            },
        );
        Ok(Waiting {
            signins: self,
            request,
            answer: waiting,
        })
    }

    /// An agent of join grant `grant` (named `name`, in `workspace`, which
    /// the grant reported `project` from) asks to fill one of `usernames`,
    /// the saved logins of `site`. With no prompt needed, the covering
    /// approval and the login (the only one saved, or the one chosen
    /// before and still saved); otherwise the profile host hears of it, with
    /// the approval that covers it, if any, and fails at once without a
    /// profile host.
    pub(crate) fn ask_login(
        &self,
        workspace: &str,
        (grant, name): (&str, &str),
        site: &str,
        project: Option<String>,
        (usernames, field): (Vec<String>, LoginField),
        limits: (Duration, Duration),
    ) -> Result<Asking<'_>, ErrorBody> {
        check_login_site(site)?;
        let mut st = self.state();
        let approved = covering(
            &st,
            Some(grant),
            workspace,
            site,
            project.as_deref(),
            limits,
        );
        if let Some((id, _)) = &approved {
            let chosen = st
                .chosen
                .get(&(workspace.to_owned(), grant.to_owned(), site.to_owned()))
                .filter(|u| usernames.contains(u));
            let known = chosen.or(match usernames.as_slice() {
                [only] => Some(only),
                _ => None,
            });
            if let Some(username) = known {
                return Ok(Asking::Covered(id.clone(), username.clone()));
            }
        }
        if st.host.is_none() {
            let e = "no profile host is registered: the Clast Browser app is not running";
            return Err(body(ErrorCode::HostUnavailable, e));
        }
        if st.pending.len() >= MAX_PENDING {
            return Err(body(ErrorCode::Busy, "too many requests are waiting"));
        }
        st.next_request += 1;
        let request = st.next_request;
        let (answer, waiting) = oneshot::channel();
        st.pending.insert(
            request,
            Pending {
                workspace: workspace.to_owned(),
                site: site.to_owned(),
                project: project.clone(),
                approved: approved.as_ref().map(|(id, _)| id.clone()),
                login: Some(LoginPending {
                    grant: grant.to_owned(),
                    usernames: usernames.clone(),
                }),
                answer,
            },
        );
        notify(
            &st,
            Event::LoginFillRequested {
                request,
                workspace: workspace.to_owned(),
                grant: grant.to_owned(),
                name: name.to_owned(),
                site: site.to_owned(),
                project,
                approved: approved.map(|(_, scope)| scope),
                usernames,
                field,
            },
        );
        Ok(Asking::Waiting(Waiting {
            signins: self,
            request,
            answer: waiting,
        }))
    }

    /// Waits for `waiting`'s answer, at most `timeout`: a request nobody
    /// answered in time is [`ErrorCode::SigninTimeout`]. Consumes the
    /// request, so a requester that drops this future ends it.
    pub(crate) async fn wait(
        &self,
        mut waiting: Waiting<'_>,
        timeout: Duration,
    ) -> Result<Answer, ErrorBody> {
        let answer = match tokio::time::timeout(timeout, &mut waiting.answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Answer::HostGone,
            Err(_) if self.expire(waiting.request) => {
                let e = "nobody answered the request in time";
                return Err(body(ErrorCode::SigninTimeout, e));
            }
            // Answered as the time ran out.
            Err(_) => waiting.answer.try_recv().unwrap_or(Answer::HostGone),
        };
        Ok(answer)
    }

    /// Ends a request that ran out of time. False when an answer won the
    /// race: it is already in the request's channel.
    pub(crate) fn expire(&self, request: u64) -> bool {
        let mut st = self.state();
        let expired = st.pending.remove(&request);
        if let Some(pending) = &expired {
            notify(
                &st,
                ended(pending.login.is_some(), request, JoinEnd::Timeout),
            );
        }
        expired.is_some()
    }

    /// The profile host's answer. An approval it makes is recorded for
    /// `site` of the request; `Some` with its id when it is "this time",
    /// for the caller to time.
    pub(crate) fn answer(
        &self,
        request: u64,
        allow: bool,
        scope: Option<SigninScope>,
        cookies: Vec<SiteCookie>,
    ) -> Result<Option<String>, ErrorBody> {
        let mut st = self.state();
        let Some(asked) = st.pending.get(&request).filter(|p| p.login.is_none()) else {
            let e = "no pending site sign-in request has that id";
            return Err(body(ErrorCode::UnknownSignin, e));
        };
        // Checked before the request is taken, so it stays answerable.
        if allow && asked.approved.is_none() {
            match scope {
                Some(SigninScope::Unknown) => {
                    return Err(body(ErrorCode::BadRequest, "unknown site sign-in scope"));
                }
                Some(SigninScope::Project) if asked.project.is_none() => {
                    let e = "the request reported no project; allow it this time or for this site";
                    return Err(body(ErrorCode::BadRequest, e));
                }
                _ => {}
            }
        }
        if cookies.len() > MAX_COOKIES {
            let e = format!("an answer carries at most {MAX_COOKIES} cookies");
            return Err(body(ErrorCode::BadRequest, e));
        }
        let asked = st
            .pending
            .remove(&request)
            .expect("found above under the same lock");
        if !allow {
            let reason = match asked.answer.send(Answer::Deny) {
                Ok(()) => JoinEnd::Denied,
                Err(_) => JoinEnd::RequesterGone,
            };
            notify(&st, ended(false, request, reason));
            return Ok(None);
        }
        let (approval, scope, created) = match asked.approved {
            Some(id) => {
                let scope = st
                    .approvals
                    .get(&id)
                    .map_or(SigninScope::ThisTime, |a| a.scope);
                (id, scope, false)
            }
            None => {
                st.next_approval += 1;
                let id = format!("s{}", st.next_approval);
                let scope = scope.unwrap_or(SigninScope::ThisTime);
                let issued = Approval {
                    site: asked.site,
                    workspace: asked.workspace.clone(),
                    project: asked.project,
                    grant: None,
                    scope,
                    issued_at: SystemTime::now(),
                };
                st.holders
                    .entry(asked.workspace)
                    .or_insert_with(Holders::new);
                st.approvals.insert(id.clone(), issued);
                (id, scope, true)
            }
        };
        let allowed = Answer::Allow {
            approval: approval.clone(),
            scope,
            cookies,
            created,
            host: st.host.as_ref().map_or(0, |(h, _)| *h),
        };
        if asked.answer.send(allowed).is_err() {
            if created {
                st.approvals.remove(&approval);
            }
            notify(&st, ended(false, request, JoinEnd::RequesterGone));
            return Ok(None);
        }
        notify(&st, ended(false, request, JoinEnd::Allowed));
        Ok((created && scope == SigninScope::ThisTime).then_some(approval))
    }

    /// The profile host's answer to a login fill request. An approval it
    /// makes is recorded for the site and grant (or project) of the
    /// request; `Some` with its id when it is "this time", for the caller
    /// to time. A request that lists several logins needs the one to fill
    /// named, among them.
    pub(crate) fn answer_login(
        &self,
        request: u64,
        allow: bool,
        scope: Option<SigninScope>,
        username: Option<String>,
    ) -> Result<Option<String>, ErrorBody> {
        let mut st = self.state();
        let Some(asked) = st.pending.get(&request).filter(|p| p.login.is_some()) else {
            let e = "no pending login fill request has that id";
            return Err(body(ErrorCode::UnknownSignin, e));
        };
        let login = asked.login.as_ref().expect("filtered above");
        // Checked before the request is taken, so it stays answerable.
        let mut chosen = None;
        if allow {
            chosen = match (&username, login.usernames.as_slice()) {
                (Some(u), all) if all.contains(u) => Some(u.clone()),
                (None, [only]) => Some(only.clone()),
                (None, _) => {
                    let e = "the request lists several saved logins; name the one to fill";
                    return Err(body(ErrorCode::BadRequest, e));
                }
                (Some(_), _) => {
                    let e = "that username is not one of the request's saved logins";
                    return Err(body(ErrorCode::BadRequest, e));
                }
            };
            if asked.approved.is_none() {
                match scope {
                    Some(SigninScope::Unknown) => {
                        return Err(body(ErrorCode::BadRequest, "unknown login fill scope"));
                    }
                    Some(SigninScope::Project) if asked.project.is_none() => {
                        let e =
                            "the request reported no project; allow it this time or for this site";
                        return Err(body(ErrorCode::BadRequest, e));
                    }
                    _ => {}
                }
            }
        }
        let asked = st
            .pending
            .remove(&request)
            .expect("found above under the same lock");
        let Some(username) = chosen else {
            let reason = match asked.answer.send(Answer::Deny) {
                Ok(()) => JoinEnd::Denied,
                Err(_) => JoinEnd::RequesterGone,
            };
            notify(&st, ended(true, request, reason));
            return Ok(None);
        };
        let grant = asked.login.expect("filtered above").grant;
        let remembered = (asked.workspace.clone(), grant.clone(), asked.site.clone());
        let (approval, created) = match asked.approved {
            Some(id) => (id, false),
            None => {
                st.next_approval += 1;
                let id = format!("s{}", st.next_approval);
                let scope = scope.unwrap_or(SigninScope::ThisTime);
                st.holders
                    .entry(grant_key(&grant))
                    .or_insert_with(Holders::new);
                let issued = Approval {
                    site: asked.site,
                    workspace: asked.workspace,
                    project: asked.project,
                    grant: Some(grant),
                    scope,
                    issued_at: SystemTime::now(),
                };
                st.approvals.insert(id.clone(), issued);
                (id, true)
            }
        };
        let allowed = Answer::Fill {
            approval: approval.clone(),
            username: username.clone(),
            created,
        };
        if asked.answer.send(allowed).is_err() {
            if created {
                st.approvals.remove(&approval);
            }
            notify(&st, ended(true, request, JoinEnd::RequesterGone));
            return Ok(None);
        }
        st.chosen.insert(remembered, username);
        notify(&st, ended(true, request, JoinEnd::Allowed));
        let this_time = st
            .approvals
            .get(&approval)
            .is_some_and(|a| created && a.scope == SigninScope::ThisTime);
        Ok(this_time.then_some(approval))
    }

    /// An agent connection opened that holds `key`: the workspace's id for
    /// a site sign-in, [`grant_key`] of its grant for a login fill. "This
    /// time" approvals timed by `key` past their end have ended first;
    /// true when any did, for the caller to clean up.
    pub(crate) fn hold(&self, key: &str, limits: (Duration, Duration)) -> (Held<'_>, bool) {
        let mut st = self.state();
        let ended = due(&st, key, limits);
        for id in &ended {
            st.approvals.remove(id);
        }
        let h = st
            .holders
            .entry(key.to_owned())
            .or_insert_with(Holders::new);
        h.held += 1;
        h.changed.send_replace(());
        let held = Held {
            signins: self,
            key: key.to_owned(),
        };
        (held, !ended.is_empty())
    }

    /// For a "this time" approval: when it ends unless its workspace is
    /// connected again, and a receiver that ticks when that may change.
    /// `None` for any other approval, or once it has ended.
    pub(crate) fn this_time(
        &self,
        id: &str,
        limits: (Duration, Duration),
    ) -> Option<(SystemTime, watch::Receiver<()>)> {
        let st = self.state();
        let approval = st.approvals.get(id)?;
        let holders = st.holders.get(&approval.holder())?;
        let end = this_time_end(approval, Some(holders), limits)?;
        Some((end, holders.changed.subscribe()))
    }

    /// Ends "this time" approval `id` if its end has passed, under the same
    /// lock as [`Signins::hold`]. True when it ended.
    pub(crate) fn end_if_due(&self, id: &str, limits: (Duration, Duration)) -> bool {
        let mut st = self.state();
        let Some(approval) = st.approvals.get(id) else {
            return false;
        };
        let end = this_time_end(approval, st.holders.get(&approval.holder()), limits);
        let due = end.is_some_and(|end| end <= SystemTime::now());
        if due {
            st.approvals.remove(id);
        }
        due
    }

    /// Whether approval `id` is still in force, its "this time" end not yet
    /// passed even if its timer has not fired: copies under it may run, and
    /// the cookies it owns stay.
    pub(crate) fn live(&self, id: &str, limits: (Duration, Duration)) -> bool {
        let st = self.state();
        st.approvals.get(id).is_some_and(|a| {
            let end = this_time_end(a, st.holders.get(&a.holder()), limits);
            end.is_none_or(|end| end > SystemTime::now())
        })
    }

    /// Stops approval `id`: no copy starts under it from now on.
    pub(crate) fn revoke(&self, id: &str) -> Result<(), ErrorBody> {
        match self.state().approvals.remove(id) {
            Some(_) => Ok(()),
            None => Err(body(ErrorCode::UnknownSignin, "no approval has that id")),
        }
    }

    pub(crate) fn entries(&self) -> Vec<SigninEntry> {
        let st = self.state();
        let mut entries: Vec<SigninEntry> = st
            .approvals
            .iter()
            .map(|(id, a)| SigninEntry {
                approval: id.clone(),
                workspace: a.workspace.clone(),
                scope: a.scope,
                site: (a.scope != SigninScope::Project).then(|| a.site.clone()),
                project: a.project.clone(),
                kind: if a.grant.is_some() {
                    SigninKind::LoginFill
                } else {
                    SigninKind::SiteSignin
                },
                grant: a.grant.clone(),
            })
            .collect();
        entries.sort_by(|a, b| a.approval.cmp(&b.approval));
        entries
    }

    /// The workspace ended: its own approvals go, but a site sign-in's
    /// project approval stays for the project's other workspaces. Its
    /// grants ended with it, and their login fill approvals with them.
    pub(crate) fn closed(&self, workspace: &str) {
        let mut st = self.state();
        st.approvals.retain(|_, a| {
            a.workspace != workspace || (a.scope == SigninScope::Project && a.grant.is_none())
        });
        st.chosen.retain(|(w, ..), _| w != workspace);
        st.holders.remove(workspace);
    }

    /// Ends the login fill approvals whose grant `live(workspace, grant)`
    /// no longer holds, and forgets the grants' idle clocks.
    pub(crate) fn retain_grants(&self, live: impl Fn(&str, &str) -> bool) {
        let mut st = self.state();
        st.approvals.retain(|_, a| {
            a.grant
                .as_deref()
                .is_none_or(|grant| live(&a.workspace, grant))
        });
        st.chosen
            .retain(|(workspace, grant, _), _| live(workspace, grant));
        let State {
            holders, approvals, ..
        } = &mut *st;
        holders.retain(|key, h| {
            !key.starts_with("grant:")
                || h.held > 0
                || approvals.values().any(|a| a.holder() == *key)
        });
    }
}

/// The "this time" approvals timed by `key` whose end has passed.
fn due(st: &State, key: &str, limits: (Duration, Duration)) -> Vec<String> {
    let now = SystemTime::now();
    let holders = st.holders.get(key);
    st.approvals
        .iter()
        .filter(|(_, a)| a.holder() == key)
        .filter(|(_, a)| this_time_end(a, holders, limits).is_some_and(|end| end <= now))
        .map(|(id, _)| id.clone())
        .collect()
}

/// When a "this time" approval ends unless its workspace is connected
/// again; `None` for another scope.
fn this_time_end(
    approval: &Approval,
    holders: Option<&Holders>,
    (idle, max): (Duration, Duration),
) -> Option<SystemTime> {
    if approval.scope != SigninScope::ThisTime {
        return None;
    }
    let end = approval.issued_at + max;
    Some(match holders {
        Some(h) if h.held > 0 => end,
        Some(h) => end.min(h.idle_since + idle),
        None => end.min(approval.issued_at + idle),
    })
}

fn notify(st: &State, event: Event) {
    if let Some((_, events)) = &st.host {
        events(event);
    }
}

/// The end of a request: a login fill's when `login`.
fn ended(login: bool, request: u64, reason: JoinEnd) -> Event {
    if login {
        Event::LoginFillEnded { request, reason }
    } else {
        Event::SiteSigninEnded { request, reason }
    }
}

/// The approval that covers a request of `site` (and `project`) with no
/// prompt, and its scope: for a login fill of join grant `grant` an
/// approval of a login fill, else one of a site sign-in. A site approval
/// belongs to `workspace`; a login fill's "this time" and "site" to the
/// grant. "Project" covers every request reporting the project.
fn covering(
    st: &State,
    grant: Option<&str>,
    workspace: &str,
    site: &str,
    project: Option<&str>,
    limits: (Duration, Duration),
) -> Option<(String, SigninScope)> {
    let now = SystemTime::now();
    st.approvals
        .iter()
        .filter(|(_, a)| a.grant.is_some() == grant.is_some())
        .filter(|(_, a)| match a.scope {
            SigninScope::Project => project.is_some() && a.project.as_deref() == project,
            _ => match grant {
                Some(grant) => a.grant.as_deref() == Some(grant) && a.site == site,
                None => a.workspace == workspace && a.site == site,
            },
        })
        .filter(|(_, a)| {
            this_time_end(a, st.holders.get(&a.holder()), limits).is_none_or(|end| end > now)
        })
        .map(|(id, a)| (id.clone(), a.scope))
        .min_by(|a, b| a.0.cmp(&b.0))
}

/// `site` is a registrable domain: lowercase, with no trailing dot, and
/// exactly what the public suffix list makes of it.
fn check_site(site: &str) -> Result<(), ErrorBody> {
    let plain = site
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    if plain && psl::domain_str(site) == Some(site) {
        return Ok(());
    }
    let e = format!(
        "{site:?} is not a registrable domain; name one such as example.com, lowercase, in its ASCII form"
    );
    Err(body(ErrorCode::BadRequest, e))
}

/// The site of a login fill: a registrable domain, or `localhost`, or an IP
/// literal in its canonical form, which a dev server's saved login has.
fn check_login_site(site: &str) -> Result<(), ErrorBody> {
    let canonical_ip = site
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.to_string() == site);
    if site == "localhost" || canonical_ip {
        return Ok(());
    }
    check_site(site)
}

/// Whether a cookie for `domain` (a leading dot allowed) belongs to `site`,
/// a registrable domain: `site` itself, or a subdomain in it.
pub(crate) fn in_site(domain: &str, site: &str) -> bool {
    let domain = domain
        .strip_prefix('.')
        .unwrap_or(domain)
        .to_ascii_lowercase();
    domain == site
        || domain.ends_with(&format!(".{site}")) && psl::domain_str(&domain) == Some(site)
}

fn check_project(project: Option<&str>) -> Result<(), ErrorBody> {
    let Some(project) = project else {
        return Ok(());
    };
    let count = project.chars().count();
    if count == 0 || count > MAX_PROJECT || project.chars().any(char::is_control) {
        let e = format!("a project has 1 to {MAX_PROJECT} characters and no control characters");
        return Err(body(ErrorCode::BadRequest, e));
    }
    Ok(())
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

    #[test]
    fn a_site_is_a_registrable_domain() {
        for good in [
            "example.com",
            "example.co.uk",
            "xn--bcher-kva.example",
            "example.test",
        ] {
            assert!(check_site(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "com",
            "co.uk",
            "www.example.com",
            ".example.com",
            "example.com.",
            "Example.com",
            "bücher.example",
            "127.0.0.1",
            "localhost",
        ] {
            assert!(check_site(bad).is_err(), "{bad}");
        }
    }

    const LIMITS: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(600));

    /// Approves the next request, whichever kind, "always for this site".
    fn approve_site(signins: &Signins, login: bool) {
        let ask = |signins: &Signins| signins.state().pending.keys().copied().max().unwrap();
        let request = ask(signins);
        if login {
            signins
                .answer_login(request, true, Some(SigninScope::Site), Some("ada".into()))
                .unwrap();
        } else {
            signins
                .answer(request, true, Some(SigninScope::Site), Vec::new())
                .unwrap();
        }
    }

    #[test]
    fn a_site_sign_in_approval_never_covers_a_fill_nor_the_reverse() {
        let signins = Signins::default();
        let (host, _events) = mpsc::unbounded_channel();
        let _attached = signins.attach(host);
        let site = "example.com";
        let logins = || vec!["ada".to_owned()];

        let _waiting = signins.ask("w1", site, None, LIMITS).unwrap();
        approve_site(&signins, false);
        let asked = signins
            .ask_login(
                "w1",
                ("g1", "agent"),
                site,
                None,
                (logins(), LoginField::Password),
                LIMITS,
            )
            .unwrap();
        assert!(matches!(asked, Asking::Waiting(_)), "a site approval");
        approve_site(&signins, true);

        // The fill's approval covers a fill of its grant, one login, no
        // prompt; a site sign-in of the same workspace still asks.
        let covered = signins
            .ask_login(
                "w1",
                ("g1", "agent"),
                site,
                None,
                (logins(), LoginField::Password),
                LIMITS,
            )
            .unwrap();
        assert!(matches!(covered, Asking::Covered(..)));
        let other_grant = signins
            .ask_login(
                "w1",
                ("g2", "agent"),
                site,
                None,
                (logins(), LoginField::Password),
                LIMITS,
            )
            .unwrap();
        assert!(matches!(other_grant, Asking::Waiting(_)));
        drop(other_grant);
        let kinds: Vec<_> = signins.entries().iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [SigninKind::SiteSignin, SigninKind::LoginFill]);

        // A fill approval is the only one that ends with its grant.
        signins.retain_grants(|_, _| false);
        let kinds: Vec<_> = signins.entries().iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [SigninKind::SiteSignin]);
    }

    #[test]
    fn a_login_fill_also_takes_localhost_and_canonical_ip_addresses() {
        for good in ["localhost", "127.0.0.1", "::1", "example.com"] {
            assert!(check_login_site(good).is_ok(), "{good}");
        }
        for bad in ["LOCALHOST", "127.000.0.1", "[::1]", "com", ""] {
            assert!(check_login_site(bad).is_err(), "{bad}");
        }
        // A site sign-in stays strict.
        for strict in ["localhost", "127.0.0.1"] {
            assert!(check_site(strict).is_err(), "{strict}");
        }
    }

    #[test]
    fn cookies_belong_to_their_site_and_its_subdomains_only() {
        assert!(in_site("example.com", "example.com"));
        assert!(in_site(".example.com", "example.com"));
        assert!(in_site("auth.example.com", "example.com"));
        assert!(!in_site("example.com.evil.test", "example.com"));
        assert!(!in_site("notexample.com", "example.com"));
        assert!(!in_site(".com", "example.com"));
    }
}
