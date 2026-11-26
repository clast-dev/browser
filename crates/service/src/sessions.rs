//! A workspace as the owner sees it: when it was made and by whom, which
//! agents are connected, and whether it is ending (#905). Ending takes a
//! grace period the owner can cancel in; after it the service closes the
//! workspace's tabs and context, removes its tokens and closes its open
//! connections.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_protocol::{Provenance, SessionState};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// How long a session stays `ending` before it is closed.
pub(crate) const END_GRACE: Duration = Duration::from_secs(10);

/// How long closing a session waits for its tabs to close before it hangs
/// up its connections anyway.
pub(crate) const CLOSE_TABS_WITHIN: Duration = Duration::from_secs(5);

pub(crate) struct Session {
    pub(crate) created_ms: u64,
    pub(crate) provenance: Provenance,
    /// Turns true once the session is closed; its connections watch it.
    closed: watch::Sender<bool>,
    state: Mutex<State>,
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
    /// The task that closes the session when the grace ends.
    Ending(AbortHandle),
    Closed,
}

/// Why [`Session::cancel_end`] did nothing.
pub(crate) struct NotEnding;

/// Counts one agent connection for as long as it lives.
pub(crate) struct Connected(Arc<Session>);

impl Session {
    pub(crate) fn new(provenance: Provenance) -> Arc<Self> {
        Arc::new(Self {
            created_ms: unix_ms(),
            provenance,
            closed: watch::channel(false).0,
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

    pub(crate) fn connected(self: &Arc<Self>) -> Connected {
        self.state().agents += 1;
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
            Life::Active | Life::Closed => SessionState::Active,
        };
        (st.agents, st.last_call_ms, state)
    }

    /// How long an active session has had no agent connected.
    pub(crate) fn idle_for(&self) -> Option<Duration> {
        let st = self.state();
        (st.agents == 0 && matches!(st.life, Life::Active)).then(|| st.idle_since.elapsed())
    }

    /// Starts ending an active session with the task `start` makes; one
    /// that is ending or closed is left alone.
    pub(crate) fn begin_end(&self, start: impl FnOnce() -> AbortHandle) {
        let mut st = self.state();
        if matches!(st.life, Life::Active) {
            st.life = Life::Ending(start());
        }
    }

    pub(crate) fn cancel_end(&self) -> Result<(), NotEnding> {
        let mut st = self.state();
        match std::mem::replace(&mut st.life, Life::Active) {
            Life::Ending(task) => {
                task.abort();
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

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use clast_browser_engine::Context as _;
    use clast_browser_engine::fake::FakeEngine;
    use clast_browser_protocol::{ErrorCode, Op, Reply, WorkspaceEngine};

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
            .run_op(
                &grant,
                1,
                Op::OpenTab { url: None },
                &AtomicBool::new(false),
            )
            .await;
        assert!(matches!(opened.0, Ok(Reply::Tab { .. })));
        let context = ws.binding.lock().await.context.as_ref().unwrap().1.clone();
        assert_eq!(context.list_tabs().await.unwrap().len(), 1);

        service.end_session("w1").await.unwrap();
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
            async move {
                service
                    .run_op(grant, 1, op, &AtomicBool::new(false))
                    .await
                    .0
            }
        };
        assert!(matches!(run(Op::ListTabs).await, Ok(Reply::Tabs { .. })));

        service.end_session("w1").await.unwrap();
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
