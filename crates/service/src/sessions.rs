//! A workspace as the owner sees it: when it was made and by whom, which
//! agents are connected, and whether it is settled or ending (#905, #906).
//! A session no agent has been connected to for a while settles: its tabs
//! unload, its cookies and storage stay, and reviving it (or an agent
//! connecting again) makes it active. Ending takes a grace period the
//! owner can cancel in; after it the service closes the workspace's tabs
//! and context, removes its tokens and closes its open connections.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_protocol::{AgentInfo, Provenance, SessionIdentity, SessionState};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// How long a session stays `ending` before it is closed.
pub(crate) const END_GRACE: Duration = Duration::from_secs(10);

/// How long closing a session waits for its tabs to close before it hangs
/// up its connections anyway.
pub(crate) const CLOSE_TABS_WITHIN: Duration = Duration::from_secs(5);

/// How long settling a session waits for its tabs to unload before it
/// lets requests through anyway.
pub(crate) const UNLOAD_WITHIN: Duration = Duration::from_secs(5);

pub(crate) struct Session {
    pub(crate) created_ms: u64,
    pub(crate) provenance: Provenance,
    /// SHA-256 of the harness session key it was made for (#926), until a
    /// newer session for that key takes it over.
    key: Mutex<Option<[u8; 32]>>,
    /// Its color, glyph and avatar (#907), shared with its event stream.
    pub(crate) identity: Arc<Mutex<SessionIdentity>>,
    /// What its last reporting agent said and what was checked of it.
    agent: Mutex<Option<AgentInfo>>,
    /// Turns true once the session is closed; its connections watch it.
    closed: watch::Sender<bool>,
    state: Mutex<State>,
    /// Held by a settling pass from settling the session until its tabs
    /// have unloaded. Requests wait for it, so an agent that revives the
    /// session meanwhile never has a tab unloaded under it.
    pub(crate) settling: tokio::sync::Mutex<()>,
}

struct State {
    agents: u64,
    last_call_ms: Option<u64>,
    /// When the last agent connection left, or the session began.
    idle_since: Instant,
    life: Life,
}

enum Life {
    Active,
    /// Since when; its tabs were unloaded then.
    Settled(Instant),
    /// The task that closes the session when the grace ends.
    Ending(AbortHandle),
    Closed,
}

/// Why [`Session::cancel_end`] did nothing.
pub(crate) struct NotEnding;

/// Why [`Session::revive`] did nothing.
pub(crate) struct NotSettled;

/// Counts one agent connection for as long as it lives.
pub(crate) struct Connected(Arc<Session>);

impl Session {
    pub(crate) fn new(
        provenance: Provenance,
        key: Option<[u8; 32]>,
        identity: Arc<Mutex<SessionIdentity>>,
    ) -> Arc<Self> {
        Self::made_at(unix_ms(), provenance, key, identity)
    }

    /// [`Session::new`] for a session an earlier service made at
    /// `created_ms`.
    pub(crate) fn made_at(
        created_ms: u64,
        provenance: Provenance,
        key: Option<[u8; 32]>,
        identity: Arc<Mutex<SessionIdentity>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            created_ms,
            provenance,
            key: Mutex::new(key),
            identity,
            agent: Mutex::new(None),
            closed: watch::channel(false).0,
            settling: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                agents: 0,
                last_call_ms: None,
                idle_since: Instant::now(),
                life: Life::Active,
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An agent connecting to a settled session revives it.
    pub(crate) fn connected(self: &Arc<Self>) -> Connected {
        let mut st = self.state();
        st.agents += 1;
        if matches!(st.life, Life::Settled(_)) {
            st.life = Life::Active;
        }
        drop(st);
        Connected(self.clone())
    }

    /// An agent connection sent a request.
    pub(crate) fn called(&self) {
        self.state().last_call_ms = Some(unix_ms());
    }

    /// Agents connected, the last call's time and the state.
    pub(crate) fn report(&self) -> (u64, Option<u64>, SessionState) {
        let st = self.state();
        let state = match st.life {
            Life::Ending(_) => SessionState::Ending,
            Life::Settled(_) => SessionState::Settled,
            Life::Active | Life::Closed => SessionState::Active,
        };
        (st.agents, st.last_call_ms, state)
    }

    /// How long an active session has had no agent connected.
    pub(crate) fn idle_for(&self) -> Option<Duration> {
        let st = self.state();
        (st.agents == 0 && matches!(st.life, Life::Active)).then(|| st.idle_since.elapsed())
    }

    /// When a settled session ends if it stays settled for `keep_ms`, in
    /// Unix milliseconds.
    pub(crate) fn ends_at_ms(&self, keep_ms: u64) -> Option<u64> {
        let settled_ms = self.settled_for()?.as_millis() as u64;
        Some(unix_ms().saturating_sub(settled_ms).saturating_add(keep_ms))
    }

    /// How long a settled session has been settled.
    pub(crate) fn settled_for(&self) -> Option<Duration> {
        match self.state().life {
            Life::Settled(since) => Some(since.elapsed()),
            _ => None,
        }
    }

    /// Settles an active session no agent is connected to; false when it
    /// was not one.
    pub(crate) fn settle(&self) -> bool {
        let mut st = self.state();
        let idle = st.agents == 0 && matches!(st.life, Life::Active);
        if idle {
            st.life = Life::Settled(Instant::now());
        }
        idle
    }

    /// Makes a settled session active; its settle clock starts again.
    pub(crate) fn revive(&self) -> Result<(), NotSettled> {
        let mut st = self.state();
        if !matches!(st.life, Life::Settled(_)) {
            return Err(NotSettled);
        }
        st.life = Life::Active;
        st.idle_since = Instant::now();
        Ok(())
    }

    /// Starts ending an active or settled session with the task `start`
    /// makes; one that is ending or closed is left alone.
    pub(crate) fn begin_end(&self, start: impl FnOnce() -> AbortHandle) {
        let mut st = self.state();
        if matches!(st.life, Life::Active | Life::Settled(_)) {
            st.life = Life::Ending(start());
        }
    }

    pub(crate) fn cancel_end(&self) -> Result<(), NotEnding> {
        let mut st = self.state();
        match std::mem::replace(&mut st.life, Life::Active) {
            Life::Ending(task) => {
                task.abort();
                st.idle_since = Instant::now();
                Ok(())
            }
            other => {
                st.life = other;
                Err(NotEnding)
            }
        }
    }

    /// Closes a session that is ending; false when it was not.
    pub(crate) fn close(&self) -> bool {
        let mut st = self.state();
        let ending = matches!(st.life, Life::Ending(_));
        if ending {
            st.life = Life::Closed;
        }
        ending
    }

    /// Whether an agent can still join: active or settled.
    pub(crate) fn open(&self) -> bool {
        matches!(self.state().life, Life::Active | Life::Settled(_))
    }

    /// Whether a harness reconnecting with key digest `key` gets this
    /// session back: made for it, and active or settled (#926).
    pub(crate) fn resumable(&self, key: &[u8; 32]) -> bool {
        self.holds_key(key) && self.open()
    }

    pub(crate) fn holds_key(&self, key: &[u8; 32]) -> bool {
        self.key.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(key)
    }

    /// A newer session took the key over: one whose end is cancelled later
    /// stays reachable by its token only, so a key has one session.
    pub(crate) fn drop_key(&self) {
        *self.key.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn key(&self) -> Option<[u8; 32]> {
        *self.key.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn identity(&self) -> SessionIdentity {
        self.identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn agent(&self) -> Option<AgentInfo> {
        self.agent.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Stores an agent's checked report; `glyph` is the glyph it names, when
    /// that changes the session's.
    pub(crate) fn reported(&self, info: AgentInfo, glyph: Option<String>) {
        *self.agent.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
        if let Some(glyph) = glyph {
            self.identity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .glyph = glyph;
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        matches!(self.state().life, Life::Closed)
    }

    /// Tells the session's connections to hang up.
    pub(crate) fn hang_up(&self) {
        self.closed.send_replace(true);
    }

    /// Turns true when the session's connections must hang up.
    pub(crate) fn watch(&self) -> watch::Receiver<bool> {
        self.closed.subscribe()
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        let mut st = self.0.state();
        st.agents -= 1;
        if st.agents == 0 {
            st.idle_since = Instant::now();
        }
    }
}

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use crate::Dispatch;
    use std::time::Duration;

    use clast_browser_engine::Context as _;
    use clast_browser_engine::fake::FakeEngine;
    use clast_browser_protocol::{ErrorCode, Op, Reply, SessionState, WorkspaceEngine};

    use crate::{Access, Grant, Service};

    /// Closing a session closes its tabs and drops its context.
    #[tokio::test]
    async fn closing_a_session_closes_its_tabs_and_context() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.set_end_grace(Duration::ZERO);
        service.create_workspace(None, None).await.unwrap();
        let ws = service.find_session("w1").await.unwrap();
        let grant = Grant::Workspace(ws.clone(), Access::Agent);
        let opened = service
            .run_op(&grant, 1, Op::OpenTab { url: None }, &Dispatch::default())
            .await;
        assert!(matches!(opened.0, Ok(Reply::Tab { .. })));
        let context = ws.binding.lock().await.context.as_ref().unwrap().1.clone();
        assert_eq!(context.list_tabs().await.unwrap().len(), 1);

        service.end_session("w1", false).await.unwrap();
        for _ in 0..100 {
            if context.list_tabs().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(context.list_tabs().await.unwrap().is_empty());
        assert!(ws.session.is_closed());
        assert!(ws.binding.lock().await.context.is_none());
    }

    async fn open_tab(
        service: &Service<FakeEngine>,
        ws: &std::sync::Arc<
            crate::WorkspaceEntry<
                crate::Ctx<<FakeEngine as clast_browser_engine::Engine>::Context>,
            >,
        >,
    ) -> String {
        let grant = Grant::Workspace(ws.clone(), Access::Agent);
        let dispatched = Dispatch::default();
        let op = Op::OpenTab { url: None };
        match service.run_op(&grant, 1, op, &dispatched).await.0 {
            Ok(Reply::Tab { tab }) => tab,
            other => panic!("{other:?}"),
        }
    }

    /// A lease left on a tab that closed itself does not hold the session
    /// (codex review on 7a1de0b1).
    #[tokio::test]
    async fn a_lease_on_a_closed_tab_does_not_hold() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.create_workspace(None, None).await.unwrap();
        let ws = service.find_session("w1").await.unwrap();
        let tab = open_tab(&service, &ws).await;
        ws.leases.take(7, &tab, || {}).unwrap();
        assert!(ws.held());
        let context = ws.binding.lock().await.context.as_ref().unwrap().1.clone();
        let (engine_tab, _) = context.list_tabs().await.unwrap().remove(0);
        context.close_tab(&engine_tab).await.unwrap();
        assert!(!ws.held());
    }

    /// A held session does not settle until it is no longer held (#906):
    /// a person controlling a tab holds it, and so does a recording.
    #[tokio::test]
    async fn a_held_session_does_not_settle() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.create_workspace(None, None).await.unwrap();
        let ws = service.find_session("w1").await.unwrap();
        let tab = open_tab(&service, &ws).await;
        let hour = Duration::from_secs(3600);

        ws.leases.take(7, &tab, || {}).unwrap();
        assert!(ws.held());
        service.settle_once(Duration::ZERO, hour).await;
        assert!(ws.session.settled_for().is_none());
        ws.leases.release(&tab, || {});

        ws.events.tab_secrets.started(&tab);
        assert!(ws.held());
        service.settle_once(Duration::ZERO, hour).await;
        assert!(ws.session.settled_for().is_none());
        ws.events.tab_secrets.stopped(&tab);

        assert!(!ws.held());
        service.settle_once(Duration::ZERO, hour).await;
        assert!(ws.session.settled_for().is_some());
    }

    /// A settled `mcp_auto` session a person took a tab of is not ended
    /// past `keep_settled` while they hold it (critics panel on 9577aad5).
    #[tokio::test]
    async fn a_held_settled_session_is_not_ended() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.set_end_grace(Duration::from_secs(60));
        service
            .create_workspace(None, Some(clast_browser_protocol::Provenance::McpAuto))
            .await
            .unwrap();
        let ws = service.find_session("w1").await.unwrap();
        let tab = open_tab(&service, &ws).await;
        service.settle_once(Duration::ZERO, Duration::ZERO).await;
        assert!(ws.session.settled_for().is_some());

        ws.leases.take(7, &tab, || {}).unwrap();
        service.settle_once(Duration::ZERO, Duration::ZERO).await;
        assert_eq!(ws.session.report().2, SessionState::Settled);
        let crate::Reply::Sessions { sessions } = service.list_sessions().await else {
            panic!("not a session list");
        };
        assert_eq!(sessions[0].ends_ms, None, "no deadline while held");
        ws.leases.release(&tab, || {});
        service.settle_once(Duration::ZERO, Duration::ZERO).await;
        assert_eq!(ws.session.report().2, SessionState::Ending);
    }

    /// A request waits for a settling pass to finish unloading the tabs
    /// (codex review on c4596432): an agent that revived the session
    /// meanwhile never has a tab unloaded under its call.
    #[tokio::test]
    async fn a_request_waits_for_the_settling_pass() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.create_workspace(None, None).await.unwrap();
        let ws = service.find_session("w1").await.unwrap();
        let grant = Grant::Workspace(ws.clone(), Access::Agent);
        let settling = ws.session.settling.lock().await;
        let dispatched = Dispatch::default();
        let list = service.run_op(&grant, 1, Op::ListTabs, &dispatched);
        tokio::pin!(list);
        let waited = tokio::time::timeout(Duration::from_millis(50), &mut list).await;
        assert!(waited.is_err(), "ran during the settling pass");
        drop(settling);
        let listed = tokio::time::timeout(Duration::from_secs(1), list).await;
        assert!(matches!(listed.unwrap().0, Ok(Reply::Tabs { .. })));
    }

    /// A connection still open while a closed session's tabs close runs
    /// nothing more, hosted or not (codex review on 0c78f911).
    #[tokio::test]
    async fn a_closed_session_refuses_requests_on_open_connections() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.set_end_grace(Duration::ZERO);
        service
            .create_workspace(Some(WorkspaceEngine::Hosted), None)
            .await
            .unwrap();
        let ws = service.find_session("w1").await.unwrap();
        let grant = Grant::Workspace(ws.clone(), Access::Agent);
        let run = |op| {
            let (service, grant) = (&service, &grant);
            async move { service.run_op(grant, 1, op, &Dispatch::default()).await.0 }
        };
        assert!(matches!(run(Op::ListTabs).await, Ok(Reply::Tabs { .. })));

        service.end_session("w1", false).await.unwrap();
        for _ in 0..100 {
            if ws.session.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let refused = run(Op::ListTabs).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unauthorized);
    }
}
