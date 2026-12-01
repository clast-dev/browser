//! Site sign-in for a headless workspace (#106). An agent asks for the
//! person's sign-in to one site; the profile host ([`crate::profile`]) asks
//! the person and exports the site's cookies, which the service copies into
//! the workspace's browser.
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
    ErrorBody, ErrorCode, Event, JoinEnd, SigninEntry, SigninScope, SiteCookie,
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

#[derive(Default)]
struct State {
    /// The registered profile host's registration number, and where its
    /// events go.
    host: Option<(u64, mpsc::UnboundedSender<Event>)>,
    next_host: u64,
    next_request: u64,
    pending: HashMap<u64, Pending>,
    next_approval: u64,
    approvals: HashMap<String, Approval>,
    /// Each workspace's open agent connections, for "this time".
    holders: HashMap<String, Holders>,
}

struct Pending {
    workspace: String,
    site: String,
    project: Option<String>,
    /// The approval that covers it with no prompt.
    approved: Option<String>,
    answer: oneshot::Sender<Answer>,
}

struct Approval {
    workspace: String,
    site: String,
    project: Option<String>,
    scope: SigninScope,
    /// Wall clock, as for join grants: "this time" counts the hours the
    /// person lived through, sleep included.
    issued_at: SystemTime,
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
    Deny,
    HostGone,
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
        if st.pending.remove(&self.request).is_some() {
            notify(&st, ended(self.request, JoinEnd::RequesterGone));
        } else if let Ok(Answer::Allow {
            approval,
            created: true,
            ..
        }) = self.answer.try_recv()
        {
            // Approved, but nobody took it: nothing was copied under it.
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
    workspace: String,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut st = self.signins.state();
        if let Some(h) = st.holders.get_mut(&self.workspace) {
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
        let mut st = self.state();
        st.next_host += 1;
        st.host = Some((st.next_host, events));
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
        let now = SystemTime::now();
        let approved = st
            .approvals
            .iter()
            .filter(|(_, a)| match a.scope {
                SigninScope::Project => project.is_some() && a.project == project,
                _ => a.workspace == workspace && a.site == site,
            })
            .filter(|(_, a)| {
                this_time_end(a, st.holders.get(workspace), limits).is_none_or(|end| end > now)
            })
            .map(|(id, a)| (id.clone(), a.scope))
            .min_by(|a, b| a.0.cmp(&b.0));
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

    /// Ends a request that ran out of time. False when an answer won the
    /// race: it is already in the request's channel.
    pub(crate) fn expire(&self, request: u64) -> bool {
        let mut st = self.state();
        let expired = st.pending.remove(&request).is_some();
        if expired {
            notify(&st, ended(request, JoinEnd::Timeout));
        }
        expired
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
        let Some(asked) = st.pending.get(&request) else {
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
            notify(&st, ended(request, reason));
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
            notify(&st, ended(request, JoinEnd::RequesterGone));
            return Ok(None);
        }
        notify(&st, ended(request, JoinEnd::Allowed));
        Ok((created && scope == SigninScope::ThisTime).then_some(approval))
    }

    /// An agent connection to `workspace` opened. "This time" approvals of
    /// the workspace past their end have ended first; true when any did,
    /// for the caller to clean up.
    pub(crate) fn hold(&self, workspace: &str, limits: (Duration, Duration)) -> (Held<'_>, bool) {
        let mut st = self.state();
        let ended = due(&st, workspace, limits);
        for id in &ended {
            st.approvals.remove(id);
        }
        let h = st
            .holders
            .entry(workspace.to_owned())
            .or_insert_with(Holders::new);
        h.held += 1;
        h.changed.send_replace(());
        let held = Held {
            signins: self,
            workspace: workspace.to_owned(),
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
        let holders = st.holders.get(&approval.workspace)?;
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
        let end = this_time_end(approval, st.holders.get(&approval.workspace), limits);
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
            let end = this_time_end(a, st.holders.get(&a.workspace), limits);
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
            })
            .collect();
        entries.sort_by(|a, b| a.approval.cmp(&b.approval));
        entries
    }

    /// The workspace ended: its own approvals go, but a project's stay for
    /// the project's other workspaces.
    pub(crate) fn closed(&self, workspace: &str) {
        let mut st = self.state();
        st.approvals
            .retain(|_, a| a.workspace != workspace || a.scope == SigninScope::Project);
        st.holders.remove(workspace);
    }
}

/// The "this time" approvals of `workspace` whose end has passed.
fn due(st: &State, workspace: &str, limits: (Duration, Duration)) -> Vec<String> {
    let now = SystemTime::now();
    let holders = st.holders.get(workspace);
    st.approvals
        .iter()
        .filter(|(_, a)| a.workspace == workspace)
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
        let _ = events.send(event);
    }
}

fn ended(request: u64, reason: JoinEnd) -> Event {
    Event::SiteSigninEnded { request, reason }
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
