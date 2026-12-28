//! A site sign-in's cookies in the store of a host that has one of the
//! workspace's own (`site_cookies`). The store outlives the host, so cookies
//! to delete while no host is attached are remembered: the next host deletes
//! them before it opens any tab.

use clast_browser_engine::{Capability, Cookie, CookieCopy, CookieKey, Result, SameSite, TabId};
use clast_browser_protocol as wire;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::oneshot;

use crate::{
    Claim, HostedContext, OutgoingCall, Pending, Queued, Shared, State, Waiter, unavailable,
    unexpected,
};

/// Waits while the host of `generation` has its first delete to answer: no
/// other call leaves for it before.
pub(crate) async fn first_delete_done(shared: &Shared, generation: u64) {
    loop {
        let forgot = shared.forgot.notified();
        tokio::pin!(forgot);
        forgot.as_mut().enable();
        let sent = |p: &Pending| {
            p.generation == generation
                && matches!(p.waiter, Waiter::Forget(_))
                && p.outgoing.is_none()
        };
        if !shared.lock().pending.values().any(sent) {
            return;
        }
        forgot.await;
    }
}

impl HostedContext {
    /// Has the next host delete the cookies under `keys` before it opens any
    /// tab.
    pub fn doom_cookies(&self, keys: impl IntoIterator<Item = CookieKey>) {
        let mut st = self.shared.lock();
        for key in keys {
            if !st.doomed.contains(&key) {
                st.doomed.push(key);
            }
        }
    }

    /// The cookies a host still has to delete.
    pub fn doomed_cookies(&self) -> Vec<CookieKey> {
        self.shared.lock().doomed.clone()
    }

    /// Waits until the live host answered the delete its attach began with,
    /// or went away.
    pub async fn attach_deletes_settled(&self) {
        loop {
            let settled = self.shared.forgot.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            let waiting = |p: &Pending| matches!(p.waiter, Waiter::Forget(_));
            if !self.shared.lock().pending.values().any(waiting) {
                return;
            }
            settled.await;
        }
    }

    /// Queues the delete a new host begins with, if one is owed. Fails when
    /// the host cannot do it.
    pub(crate) fn forget_first(&self, st: &mut State) -> Result<()> {
        if st.doomed.is_empty() {
            return Ok(());
        }
        let keys = st.doomed.clone();
        let op = delete_op(&keys);
        self.enqueue_cookies(st, op, Waiter::Forget(keys))
            .map(|_| ())
    }

    pub(crate) async fn copy(&self, cookies: &[Cookie]) -> Result<CookieCopy> {
        let cookies = cookies.iter().map(wire_cookie).collect();
        let op = wire::HostOp::CopyCookies { cookies };
        match self.cookie_call(op).await? {
            wire::HostResult::CookiesCopied { copied, refused } => {
                let copied: Vec<CookieKey> = copied.iter().map(key_of_wire).collect();
                let mut st = self.shared.lock();
                st.doomed.retain(|key| !copied.contains(key));
                Ok(CookieCopy { copied, refused })
            }
            other => Err(unexpected(&other)),
        }
    }

    /// Deletes the cookies under `keys`, and any still owed, now or, with no
    /// host, before the next one opens a tab. A host that does not confirm it
    /// is dropped, so no page it shows can use them any longer.
    pub(crate) async fn delete(&self, keys: &[CookieKey]) {
        self.doom_cookies(keys.iter().cloned());
        let (generation, keys) = {
            let st = self.shared.lock();
            match &st.host {
                Some(host) if !st.doomed.is_empty() => (host.generation, st.doomed.clone()),
                _ => return,
            }
        };
        let deleted = self.cookie_call(delete_op(&keys)).await;
        let mut st = self.shared.lock();
        if matches!(deleted, Ok(wire::HostResult::Done)) {
            st.doomed.retain(|key| !keys.contains(key));
        } else {
            self.shared.drop_host(&mut st, generation);
        }
    }

    async fn cookie_call(&self, op: wire::HostOp) -> Result<wire::HostResult> {
        let (tx, answer) = oneshot::channel();
        let (generation, id, claim) =
            self.enqueue_cookies(&mut self.shared.lock(), op, Waiter::Caller(tx))?;
        let queued = Queued {
            answer,
            generation,
            id,
            claim,
            mutates: true,
            must_send: false,
            tab: TabId(String::new()),
            reference: None,
            capability: Capability::SiteCookies,
        };
        Ok(self.wait(queued, None).await?.result)
    }

    /// Queues a call on the workspace's store.
    fn enqueue_cookies(
        &self,
        st: &mut State,
        op: wire::HostOp,
        waiter: Waiter,
    ) -> Result<(u64, u64, Claim)> {
        if let Some(host) = &st.host
            && !host.capabilities.contains(&Capability::SiteCookies)
        {
            return Err(clast_browser_engine::EngineError::Unsupported(
                Capability::SiteCookies,
            ));
        }
        self.shared.enqueue_tabless(st, op, waiter)
    }
}

impl Shared {
    /// Queues a call that names no tab.
    pub(crate) fn enqueue_tabless(
        self: &Arc<Self>,
        st: &mut State,
        op: wire::HostOp,
        waiter: Waiter,
    ) -> Result<(u64, u64, Claim)> {
        let Some(host) = &st.host else {
            return Err(unavailable("no host is connected to this workspace"));
        };
        let (generation, ref_epoch, calls) = (host.generation, host.ref_epoch, host.calls.clone());
        st.next_call += 1;
        let (id, claim) = (st.next_call, Claim::default());
        let outgoing = OutgoingCall {
            id,
            tab: String::new(),
            revision: None,
            grant: None,
            call: op,
            expires: Instant::now() + self.timing.deadline,
            claim: claim.clone(),
            shared: self.clone(),
            generation,
        };
        st.pending.insert(
            id,
            Pending {
                generation,
                ref_epoch,
                tab: TabId(String::new()),
                waiter,
                claim: claim.clone(),
                opens: false,
                closes: false,
                awaits_pick: false,
                releases_pointer: false,
                releases_keys: false,
                dialogs_opened: 0,
                outgoing: Some(outgoing),
            },
        );
        if calls.send(id).is_err() {
            st.pending.remove(&id);
            return Err(unavailable("the host connection is closing"));
        }
        Ok((generation, id, claim))
    }
}

fn delete_op(keys: &[CookieKey]) -> wire::HostOp {
    wire::HostOp::DeleteCookies {
        keys: keys.iter().map(wire_key).collect(),
    }
}

pub fn wire_key(key: &CookieKey) -> wire::SiteCookieKey {
    wire::SiteCookieKey {
        name: key.name.clone(),
        domain: key.cookie_domain(),
        path: key.path.clone(),
    }
}

pub fn key_of_wire(key: &wire::SiteCookieKey) -> CookieKey {
    CookieKey::new(&key.name, &key.domain, &key.path)
}

fn wire_cookie(cookie: &Cookie) -> wire::SiteCookie {
    wire::SiteCookie {
        name: cookie.name.clone(),
        value: cookie.value.clone(),
        domain: cookie.domain.clone(),
        path: cookie.path.clone(),
        expires: cookie.expires,
        secure: cookie.secure,
        http_only: cookie.http_only,
        same_site: cookie.same_site.map(|policy| match policy {
            SameSite::Strict => wire::CookieSameSite::Strict,
            SameSite::Lax => wire::CookieSameSite::Lax,
            SameSite::None => wire::CookieSameSite::None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use clast_browser_engine::Context as _;

    use super::*;
    use crate::{HostSession, Timing};

    fn attach(ctx: &HostedContext) -> HostSession {
        let declared = ["open".to_owned(), "site_cookies".to_owned()];
        ctx.attach("webkit", &declared).unwrap()
    }

    fn done() -> wire::HostOutcome {
        wire::HostOutcome::Result(wire::HostResult::Done)
    }

    fn failed() -> wire::HostOutcome {
        wire::HostOutcome::Error(wire::ErrorBody {
            code: wire::ErrorCode::Engine,
            message: "kept".into(),
        })
    }

    fn is_delete(op: &wire::HostOp) -> bool {
        matches!(op, wire::HostOp::DeleteCookies { .. })
    }

    /// No page may load with a sign-in that ended while nobody hosted it.
    #[tokio::test]
    async fn the_next_host_deletes_before_it_opens_a_tab() {
        let ctx = HostedContext::new(Timing::default());
        ctx.restore([("https://a.test/".to_owned(), String::new())]);
        let sid = [CookieKey::new("sid", ".a.test", "/")];
        ctx.delete_cookies(&sid).await.unwrap();
        assert_eq!(ctx.doomed_cookies(), sid);

        let mut session = attach(&ctx);
        let first = session.next_call().await.unwrap();
        assert!(is_delete(&first.call), "{first:?}");
        let early = Duration::from_millis(50);
        let second = tokio::time::timeout(early, session.next_call()).await;
        assert!(second.is_err(), "nothing leaves before the answer");
        // Still owed until a host says it is done.
        drop(session);
        assert_eq!(ctx.doomed_cookies(), sid);
        ctx.attach_deletes_settled().await;

        // One that fails, or cannot do it, gets no tab.
        let mut session = attach(&ctx);
        let call = session.next_call().await.unwrap();
        session.reply(call.id, 0, failed());
        assert!(session.next_call().await.is_none());
        assert!(ctx.capabilities().is_none());
        drop(session);
        let mut old = ctx.attach("webkit", &["open".to_owned()]).unwrap();
        assert!(old.next_call().await.is_none());
        assert!(ctx.capabilities().is_none());
        drop(old);

        let mut session = attach(&ctx);
        let again = session.next_call().await.unwrap();
        assert!(is_delete(&again.call), "{again:?}");
        session.reply(again.id, 0, done());
        ctx.attach_deletes_settled().await;
        assert!(ctx.doomed_cookies().is_empty());
        let open = session.next_call().await.unwrap();
        assert!(matches!(open.call, wire::HostOp::OpenTab { .. }));
    }

    /// Its pages could go on using the cookie.
    #[tokio::test]
    async fn a_host_that_fails_a_delete_is_dropped() {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let mut session = attach(&ctx);
        let sid = CookieKey::new("sid", "a.test", "/");
        let deleting = tokio::spawn({
            let (ctx, sid) = (ctx.clone(), sid.clone());
            async move { ctx.delete_cookies(&[sid]).await }
        });
        let call = session.next_call().await.unwrap();
        session.reply(call.id, 0, failed());
        deleting.await.unwrap().unwrap();
        assert!(ctx.capabilities().is_none());
        assert_eq!(ctx.doomed_cookies(), [sid]);
    }
}
