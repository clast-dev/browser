//! #905: the owner sees every workspace as a session and can end it. Ending
//! waits out a grace period the owner can cancel in; after it the session's
//! tokens stop working and its open connections close. A session the MCP
//! server made for itself is ended once no agent has been connected for a
//! while; an explicit one never is.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::{Client, ErrorCode, Provenance, SessionInfo, SessionState, WorkspaceGrant};
use clast_browser_service::Service;

struct Env {
    socket: std::path::PathBuf,
    service: Arc<Service<FakeEngine>>,
    owner: Client,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    service.set_end_grace(GRACE);
    tokio::spawn(service.clone().serve(listener));
    let owner = Client::connect(&socket, &owner).await.unwrap();
    Env {
        socket,
        service,
        owner,
        _dir: dir,
    }
}

const GRACE: Duration = Duration::from_millis(300);

fn code<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) -> ErrorCode {
    result.unwrap_err().code().unwrap()
}

impl Env {
    async fn agent(&self, grant: &WorkspaceGrant) -> Client {
        Client::connect(&self.socket, &grant.token).await.unwrap()
    }

    async fn session(&mut self, id: &str) -> Option<SessionInfo> {
        let all = self.owner.list_sessions().await.unwrap();
        all.into_iter().find(|s| s.id == id)
    }

    /// Waits for `id`'s agent count to be `agents`: a connection that
    /// hung up is noticed by the service a moment later.
    async fn agents(&mut self, id: &str, agents: u64) {
        for _ in 0..200 {
            if self.session(id).await.unwrap().agents == agents {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} never had {agents} agents");
    }

    async fn gone(&mut self, id: &str) {
        for _ in 0..200 {
            if self.session(id).await.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} was never closed");
    }
}

#[tokio::test]
async fn sessions_list_every_workspace_and_only_the_owner_asks() {
    let mut env = start().await;
    let explicit = env.owner.create_workspace().await.unwrap();
    let auto = env.owner.create_auto_workspace().await.unwrap();

    let mut agent = env.agent(&explicit).await;
    let second = env.agent(&explicit).await;
    agent.open_tab(None).await.unwrap();
    agent.open_tab(None).await.unwrap();
    // The person's app is no agent.
    let _host = Client::connect(&env.socket, &auto.host_token)
        .await
        .unwrap();

    let sessions = env.owner.list_sessions().await.unwrap();
    let ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [explicit.workspace.as_str(), auto.workspace.as_str()]);
    let (a, b) = (&sessions[0], &sessions[1]);
    assert_eq!(
        (a.provenance, a.agents, a.tabs, a.state),
        (Provenance::Explicit, 2, 2, SessionState::Active)
    );
    assert!(a.last_call_ms.is_some_and(|t| t >= a.created_ms));
    assert_eq!(
        (b.provenance, b.agents, b.tabs, b.last_call_ms),
        (Provenance::McpAuto, 0, 0, None)
    );

    let mut host = Client::connect(&env.socket, &explicit.host_token)
        .await
        .unwrap();
    for refused in [
        code(agent.list_sessions().await),
        code(agent.end_session(&explicit.workspace).await),
        code(agent.cancel_end(&explicit.workspace).await),
        code(host.list_sessions().await),
    ] {
        assert_eq!(refused, ErrorCode::Forbidden);
    }

    drop(second);
    env.agents(&explicit.workspace, 1).await;
}

#[tokio::test]
async fn ending_can_be_cancelled_within_the_grace_and_not_otherwise() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;

    assert_eq!(
        code(env.owner.end_session("w99").await),
        ErrorCode::UnknownSession
    );
    assert_eq!(
        code(env.owner.cancel_end("w99").await),
        ErrorCode::UnknownSession
    );
    assert_eq!(code(env.owner.cancel_end(id).await), ErrorCode::BadRequest);

    env.owner.end_session(id).await.unwrap();
    assert_eq!(env.session(id).await.unwrap().state, SessionState::Ending);
    // Ending twice is the same ending; calls work meanwhile.
    env.owner.end_session(id).await.unwrap();
    agent.open_tab(None).await.unwrap();
    env.owner.cancel_end(id).await.unwrap();
    assert_eq!(env.session(id).await.unwrap().state, SessionState::Active);

    tokio::time::sleep(GRACE * 2).await;
    agent.open_tab(None).await.unwrap();
    assert_eq!(env.session(id).await.unwrap().tabs, 2);
    assert_eq!(code(env.owner.cancel_end(id).await), ErrorCode::BadRequest);
}

#[tokio::test]
async fn an_ended_session_refuses_its_token_and_closes_its_connections() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;
    let mut events = env.agent(&grant).await.subscribe().await.unwrap();
    let mut host = Client::connect(&env.socket, &grant.host_token)
        .await
        .unwrap();
    agent.open_tab(None).await.unwrap();

    env.owner.end_session(id).await.unwrap();
    env.gone(id).await;

    assert!(agent.list_tabs().await.is_err(), "its connection closed");
    assert!(host.list_tabs().await.is_err(), "the host's too");
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(Some(_)) = events.next().await {}
    })
    .await;
    assert!(closed.is_ok(), "its event stream closed");
    for token in [&grant.token, &grant.host_token] {
        let refused = Client::connect(&env.socket, token).await;
        assert_eq!(code(refused.map(|_| ())), ErrorCode::Unauthorized);
    }
    assert_eq!(
        code(env.owner.end_session(id).await),
        ErrorCode::UnknownSession
    );
}

#[tokio::test]
async fn only_an_idle_mcp_auto_session_is_reaped() {
    let mut env = start().await;
    let explicit = env.owner.create_workspace().await.unwrap();
    let idle = env.owner.create_auto_workspace().await.unwrap();
    let busy = env.owner.create_auto_workspace().await.unwrap();
    let agent = env.agent(&busy).await;

    let after = Duration::from_millis(100);
    tokio::time::sleep(after * 2).await;
    env.service.reap_once(after).await;

    env.gone(&idle.workspace).await;
    for kept in [&explicit, &busy] {
        let s = env.session(&kept.workspace).await.unwrap();
        assert_eq!(s.state, SessionState::Active);
    }

    // The busy one counts from when its agent left.
    drop(agent);
    env.agents(&busy.workspace, 0).await;
    env.service.reap_once(after).await;
    assert_eq!(
        env.session(&busy.workspace).await.unwrap().state,
        SessionState::Active
    );
    tokio::time::sleep(after * 2).await;
    env.service.reap_once(after).await;
    env.gone(&busy.workspace).await;
    assert!(env.session(&explicit.workspace).await.is_some());
}

/// Claims made on a note_claims connection count as the agent's calls
/// (codex review on 0c78f911).
#[tokio::test]
async fn claim_requests_count_as_agent_calls() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;
    let tab = agent.open_tab(None).await.unwrap();
    let mut claims = env.agent(&grant).await.note_claims("me").await.unwrap();
    let before = env.session(id).await.unwrap().last_call_ms.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    claims.claim(&tab).await.unwrap();
    let after = env.session(id).await.unwrap().last_call_ms.unwrap();
    assert!(after > before, "{after} <= {before}");
}
