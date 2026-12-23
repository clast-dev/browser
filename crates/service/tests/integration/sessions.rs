//! #905, #906: the owner sees every workspace as a session and can end it.
//! Ending waits out a grace period the owner can cancel in; after it the
//! session's tokens stop working and its open connections close. A session
//! no agent has been connected to for a while settles and can be revived;
//! one the MCP server made for itself is ended after it has been settled
//! for a while, an explicit one never is.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::fake::{FAKE_TITLE, FakeEngine};
use clast_browser_sdk::{
    BrowserMode, Client, ErrorCode, HumanReason, Provenance, SessionInfo, SessionState,
    WorkspaceEngine, WorkspaceGrant, WorkspaceOptions,
};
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
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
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
        let all = self.owner.browser().list_sessions().await.unwrap();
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
    let auto = env
        .owner
        .create_workspace_on(WorkspaceOptions::default().auto_cleanup())
        .await
        .unwrap();

    let mut agent = env.agent(&explicit).await;
    let second = env.agent(&explicit).await;
    let first = agent.open_tab(None).await.unwrap();
    let closed = agent.open_tab(None).await.unwrap();
    let third = agent.open_tab(None).await.unwrap();
    agent.close_tab(&closed).await.unwrap();
    // The person's app is no agent.
    let _host = Client::connect(&env.socket, &auto.host_token)
        .await
        .unwrap();

    let sessions = env.owner.browser().list_sessions().await.unwrap();
    let ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [explicit.workspace.as_str(), auto.workspace.as_str()]);
    let (a, b) = (&sessions[0], &sessions[1]);
    assert_eq!(
        (a.provenance, a.agents, a.tabs, a.state),
        (Provenance::Explicit, 2, 2, SessionState::Active)
    );
    assert!(a.last_call_ms.is_some_and(|t| t >= a.created_ms));
    // #9: what the shell needs to offer a watch of each tab.
    assert_eq!(a.open_tabs, [first.0.clone(), third.0.clone()]);
    assert_eq!(
        (a.engine.as_deref(), a.mode),
        (Some("fake"), Some(BrowserMode::Headless))
    );
    assert!(b.open_tabs.is_empty());
    assert_eq!(
        (b.provenance, b.agents, b.tabs, b.last_call_ms),
        (Provenance::McpAuto, 0, 0, None)
    );

    let mut host = Client::connect(&env.socket, &explicit.host_token)
        .await
        .unwrap();
    for refused in [
        code(agent.browser().list_sessions().await),
        code(agent.browser().end_session(&explicit.workspace).await),
        code(agent.browser().cancel_end(&explicit.workspace).await),
        code(host.browser().list_sessions().await),
    ] {
        assert_eq!(refused, ErrorCode::Forbidden);
    }

    drop(second);
    env.agents(&explicit.workspace, 1).await;
}

#[tokio::test]
async fn only_the_owner_lists_open_tabs_in_a_session() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let other = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;
    let mut other_agent = env.agent(&other).await;
    let mut host = Client::connect(&env.socket, &grant.host_token)
        .await
        .unwrap();
    let first = agent.open_tab(None).await.unwrap();
    let closed = agent.open_tab(None).await.unwrap();
    let last_url = "https://fixture.test/last";
    let last = agent.open_tab(Some(last_url)).await.unwrap();
    let first_url = "https://fixture.test/first";
    agent.navigate(&first, first_url).await.unwrap();
    agent.close_tab(&closed).await.unwrap();
    other_agent
        .open_tab(Some("https://fixture.test/other"))
        .await
        .unwrap();

    let tabs = env.owner.browser().session_tabs(id).await.unwrap();
    let listed: Vec<_> = tabs
        .iter()
        .map(|t| (&t.tab, t.url.as_str(), t.title.text.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            (&first, first_url, FAKE_TITLE),
            (&last, last_url, FAKE_TITLE)
        ]
    );
    assert!(tabs[0].can_go_back);
    assert!(!tabs[1].can_go_back);

    assert_eq!(
        code(agent.browser().session_tabs(id).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(other_agent.browser().session_tabs(id).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(host.browser().session_tabs(id).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(env.owner.browser().session_tabs("w99").await),
        ErrorCode::UnknownSession
    );
}

#[tokio::test]
async fn ending_can_be_cancelled_within_the_grace_and_not_otherwise() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;

    assert_eq!(
        code(env.owner.browser().end_session("w99").await),
        ErrorCode::UnknownSession
    );
    assert_eq!(
        code(env.owner.browser().cancel_end("w99").await),
        ErrorCode::UnknownSession
    );
    assert_eq!(
        code(env.owner.browser().cancel_end(id).await),
        ErrorCode::BadRequest
    );

    env.owner.browser().end_session(id).await.unwrap();
    assert_eq!(env.session(id).await.unwrap().state, SessionState::Ending);
    // Ending twice is the same ending; calls work meanwhile.
    env.owner.browser().end_session(id).await.unwrap();
    agent.open_tab(None).await.unwrap();
    env.owner.browser().cancel_end(id).await.unwrap();
    assert_eq!(env.session(id).await.unwrap().state, SessionState::Active);

    tokio::time::sleep(GRACE * 2).await;
    agent.open_tab(None).await.unwrap();
    assert_eq!(env.session(id).await.unwrap().tabs, 2);
    assert_eq!(
        code(env.owner.browser().cancel_end(id).await),
        ErrorCode::BadRequest
    );
}

#[tokio::test]
async fn an_ended_session_refuses_its_token_and_closes_its_connections() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let other = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;
    let mut other_agent = env.agent(&other).await;
    let other_tab = other_agent.open_tab(None).await.unwrap();
    let mut events = env.agent(&grant).await.subscribe().await.unwrap();
    let mut host = Client::connect(&env.socket, &grant.host_token)
        .await
        .unwrap();
    agent.open_tab(None).await.unwrap();

    env.owner.browser().end_session(id).await.unwrap();
    assert_eq!(env.state(id).await, SessionState::Ending);
    env.gone(id).await;
    assert_eq!(env.state(&other.workspace).await, SessionState::Active);
    assert_eq!(other_agent.list_tabs().await.unwrap()[0].tab, other_tab);
    assert!(
        env.session(id).await.is_none(),
        "a fresh list still omits it"
    );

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
        code(env.owner.browser().end_session(id).await),
        ErrorCode::UnknownSession
    );
}

impl Env {
    async fn state(&mut self, id: &str) -> SessionState {
        self.session(id).await.unwrap().state
    }
}

const KEEP: Duration = Duration::from_millis(200);

/// #906: a session settles once no agent has been connected for
/// `settle_after`; an `mcp_auto` one is ended `keep_settled` later, an
/// explicit one never is.
#[tokio::test]
async fn sessions_settle_once_their_agents_leave_and_mcp_auto_ones_end_later() {
    let mut env = start().await;
    let explicit = env.owner.create_workspace().await.unwrap();
    let idle = env
        .owner
        .create_workspace_on(WorkspaceOptions::default().auto_cleanup())
        .await
        .unwrap();
    let busy = env
        .owner
        .create_workspace_on(WorkspaceOptions::default().auto_cleanup())
        .await
        .unwrap();
    let agent = env.agent(&busy).await;

    let after = Duration::from_millis(100);
    tokio::time::sleep(after * 2).await;
    env.service.settle_once(after, KEEP).await;
    for settled in [&explicit, &idle] {
        assert_eq!(env.state(&settled.workspace).await, SessionState::Settled);
    }
    assert_eq!(env.state(&busy.workspace).await, SessionState::Active);

    tokio::time::sleep(KEEP).await;
    env.service.settle_once(after, KEEP).await;
    env.gone(&idle.workspace).await;
    assert_eq!(env.state(&explicit.workspace).await, SessionState::Settled);

    // The busy one counts from when its agent left.
    drop(agent);
    env.agents(&busy.workspace, 0).await;
    env.service.settle_once(after, KEEP).await;
    assert_eq!(env.state(&busy.workspace).await, SessionState::Active);
    tokio::time::sleep(after * 2).await;
    env.service.settle_once(after, KEEP).await;
    assert_eq!(env.state(&busy.workspace).await, SessionState::Settled);

    // Long after, the explicit one is still there, settled.
    tokio::time::sleep(KEEP).await;
    env.service.settle_once(after, KEEP).await;
    env.gone(&busy.workspace).await;
    assert_eq!(env.state(&explicit.workspace).await, SessionState::Settled);
}

/// Revive, and an agent connecting again, make a settled session active
/// with its tabs; only the owner revives, and only a settled session.
#[tokio::test]
async fn a_settled_session_is_revived_by_the_owner_or_its_agent() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    let mut agent = env.agent(&grant).await;
    let tab = agent.open_tab(None).await.unwrap();
    assert_eq!(
        code(agent.browser().revive_session(id).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(env.owner.browser().revive_session(id).await),
        ErrorCode::BadRequest
    );
    assert_eq!(
        code(env.owner.browser().revive_session("w99").await),
        ErrorCode::UnknownSession
    );
    drop(agent);
    env.agents(id, 0).await;

    env.service.settle_once(Duration::ZERO, KEEP).await;
    assert_eq!(env.state(id).await, SessionState::Settled);
    env.owner.browser().revive_session(id).await.unwrap();
    assert_eq!(env.state(id).await, SessionState::Active);
    // Its settle clock starts again at the revive.
    env.service.settle_once(Duration::from_secs(60), KEEP).await;
    assert_eq!(env.state(id).await, SessionState::Active);

    env.service.settle_once(Duration::ZERO, KEEP).await;
    assert_eq!(env.state(id).await, SessionState::Settled);
    let mut agent = env.agent(&grant).await;
    assert_eq!(env.state(id).await, SessionState::Active);
    let tabs = agent.list_tabs().await.unwrap();
    assert_eq!(tabs.iter().map(|t| &t.tab).collect::<Vec<_>>(), [&tab]);

    // Ending a settled session ends it.
    drop(agent);
    env.agents(id, 0).await;
    env.service.settle_once(Duration::ZERO, KEEP).await;
    env.owner.browser().end_session(id).await.unwrap();
    assert_eq!(env.state(id).await, SessionState::Ending);
    env.gone(id).await;
}

/// An engine that cannot unload tabs and take them back never sleeps while
/// a session, settled or not, has a context in it: it would lose its tabs.
#[tokio::test]
async fn an_engine_without_unloading_sleeps_only_after_its_sessions_end() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let id = grant.workspace.as_str();
    env.agent(&grant).await.open_tab(None).await.unwrap();
    env.agents(id, 0).await;

    assert!(!env.service.sleep_if_idle(Duration::ZERO).await, "active");
    env.service.settle_once(Duration::ZERO, KEEP).await;
    assert_eq!(env.state(id).await, SessionState::Settled);
    assert!(!env.service.sleep_if_idle(Duration::ZERO).await, "settled");

    env.owner.browser().end_session(id).await.unwrap();
    env.gone(id).await;
    assert!(env.service.sleep_if_idle(Duration::ZERO).await);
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
    let mut claims = clast_browser_sdk::NoteClaims::open(env.agent(&grant).await, "me")
        .await
        .unwrap();
    let before = env.session(id).await.unwrap().last_call_ms.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    claims.claim(&tab).await.unwrap();
    let after = env.session(id).await.unwrap().last_call_ms.unwrap();
    assert!(after > before, "{after} <= {before}");
}

/// #926: a harness session key gets its workspace back with a new agent
/// token while the workspace is active or settled; another key never
/// reaches it, and once it ends the key gets a new one.
#[tokio::test]
async fn a_session_key_resumes_only_its_own_live_session() {
    let mut env = start().await;
    let made = env
        .owner
        .create_keyed_workspace("key-a", WorkspaceOptions::default())
        .await
        .unwrap();
    let id = made.workspace.clone();
    let mut first = Client::connect(&env.socket, &made.token).await.unwrap();
    let tab = first.open_tab(None).await.unwrap();

    let again = env
        .owner
        .create_keyed_workspace("key-a", WorkspaceOptions::default())
        .await
        .unwrap();
    assert_eq!(again.workspace, id, "the same key gets the same session");
    assert_ne!(again.token, made.token, "with a new agent token");
    // A process of the same harness session still running keeps opening
    // connections with its token (codex review on 446ffe41).
    let mut still = Client::connect(&env.socket, &made.token).await.unwrap();
    assert_eq!(still.list_tabs().await.unwrap().len(), 1);
    drop(still);
    let mut resumed = Client::connect(&env.socket, &again.token).await.unwrap();
    let tabs = resumed.list_tabs().await.unwrap();
    assert_eq!(tabs.iter().map(|t| &t.tab).collect::<Vec<_>>(), [&tab]);
    assert!(
        first.list_tabs().await.is_ok(),
        "an open connection stays up"
    );

    let other = env
        .owner
        .create_keyed_workspace("key-b", WorkspaceOptions::default())
        .await
        .unwrap();
    assert_ne!(other.workspace, id);
    let mut other = Client::connect(&env.socket, &other.token).await.unwrap();
    assert!(other.list_tabs().await.unwrap().is_empty());
    assert!(env.owner.resume_session("key-c").await.unwrap().is_none());

    // A settled session resumes, and connecting revives it.
    drop((first, resumed));
    env.agents(&id, 0).await;
    env.service
        .settle_once(Duration::ZERO, Duration::from_secs(3600))
        .await;
    assert_eq!(env.session(&id).await.unwrap().state, SessionState::Settled);
    let woke = env.owner.resume_session("key-a").await.unwrap().unwrap();
    assert_eq!(woke.workspace, id);
    let mut woke = Client::connect(&env.socket, &woke.token).await.unwrap();
    assert_eq!(env.session(&id).await.unwrap().state, SessionState::Active);
    assert_eq!(woke.list_tabs().await.unwrap().len(), 1);

    // An ending session is not resumed; after it closes the key starts over.
    env.owner.browser().end_session(&id).await.unwrap();
    assert!(env.owner.resume_session("key-a").await.unwrap().is_none());
    env.gone(&id).await;
    for token in [&made.token, &again.token] {
        let refused = Client::connect(&env.socket, token).await;
        assert_eq!(code(refused.map(|_| ())), ErrorCode::Unauthorized);
    }
    let fresh = env
        .owner
        .create_keyed_workspace("key-a", WorkspaceOptions::default())
        .await
        .unwrap();
    assert_ne!(fresh.workspace, id);
    let mut fresh = Client::connect(&env.socket, &fresh.token).await.unwrap();
    assert!(fresh.list_tabs().await.unwrap().is_empty());

    assert_eq!(
        code(other.resume_session("key-a").await),
        ErrorCode::Forbidden,
        "only the owner resumes"
    );
}

/// A key made a new session while its old one was ending; cancelling the
/// old end leaves the key with the new one (codex review on d943b04a).
#[tokio::test]
async fn a_cancelled_end_does_not_take_the_key_back() {
    let mut env = start().await;
    let old = env
        .owner
        .create_keyed_workspace("key-a", WorkspaceOptions::default())
        .await
        .unwrap();
    env.owner
        .browser()
        .end_session(&old.workspace)
        .await
        .unwrap();
    let new = env
        .owner
        .create_keyed_workspace("key-a", WorkspaceOptions::default())
        .await
        .unwrap();
    assert_ne!(new.workspace, old.workspace);
    env.owner
        .browser()
        .cancel_end(&old.workspace)
        .await
        .unwrap();
    for _ in 0..3 {
        let resumed = env.owner.resume_session("key-a").await.unwrap().unwrap();
        assert_eq!(resumed.workspace, new.workspace);
    }
    let kept = env.session(&old.workspace).await.unwrap();
    assert_eq!(kept.state, SessionState::Active, "reachable by its token");
}

/// A settled `mcp_auto` session says when it ends; an explicit one, and an
/// active one, say nothing.
#[tokio::test]
async fn a_settled_mcp_auto_session_reports_when_it_ends() {
    let mut env = start().await;
    let explicit = env.owner.create_workspace().await.unwrap();
    let auto = env
        .owner
        .create_workspace_on(WorkspaceOptions::default().auto_cleanup())
        .await
        .unwrap();
    let keep = Duration::from_secs(3600);
    let after = Duration::from_millis(50);

    env.service.settle_once(Duration::from_secs(60), keep).await;
    assert_eq!(env.session(&auto.workspace).await.unwrap().ends_ms, None);

    tokio::time::sleep(after * 2).await;
    let unix_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let keep_ms = keep.as_millis() as u64;
    // The service reads its clock between these two reads and rounds to
    // whole milliseconds, so `ends` lies within them plus `keep`, give or
    // take one rounding millisecond.
    let before = unix_ms();
    env.service.settle_once(after, keep).await;
    let ends = env.session(&auto.workspace).await.unwrap().ends_ms.unwrap();
    let later = unix_ms();
    assert!(ends + 1 >= before + keep_ms, "{ends} < {before} + keep");
    assert!(ends <= later + keep_ms, "{ends} > {later} + keep");
    assert!(
        ends <= before + keep_ms + 1000,
        "{ends} is over a second late"
    );
    let explicit = env.session(&explicit.workspace).await.unwrap();
    assert_eq!(explicit.state, SessionState::Settled);
    assert_eq!(explicit.ends_ms, None);
}

/// #610: a private test workspace's key never reaches another session, its
/// agents never reach the person, and it is never hosted.
#[tokio::test]
async fn a_private_test_workspace_stays_apart_and_never_asks_for_the_person() {
    let mut env = start().await;
    let private = || WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let personal = env
        .owner
        .create_keyed_workspace("key-a", WorkspaceOptions::default())
        .await
        .unwrap();
    let made = env
        .owner
        .create_keyed_workspace("key-a", private())
        .await
        .unwrap();
    assert_ne!(
        made.workspace, personal.workspace,
        "a matching key of a session made without private_test is not resumed"
    );
    let again = env
        .owner
        .create_keyed_workspace("key-a", private())
        .await
        .unwrap();
    assert_eq!(
        again.workspace, made.workspace,
        "it resumes as a private one"
    );
    let resumed = env.owner.resume_session("key-a").await.unwrap().unwrap();
    assert_eq!(
        resumed.workspace, personal.workspace,
        "the plain key keeps its own session"
    );
    assert!(env.session(&made.workspace).await.unwrap().private_test);
    assert!(!env.session(&personal.workspace).await.unwrap().private_test);

    let mut agent = Client::connect(&env.socket, &made.token).await.unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    let human = agent.request_human(&tab, HumanReason::Login, None).await;
    assert_eq!(code(human), ErrorCode::Forbidden);
    let signin = agent
        .signin()
        .request_site_signin("example.com", None)
        .await;
    assert_eq!(code(signin), ErrorCode::Forbidden);
    let fill = agent.signin().fill_login(&tab, "e1").await;
    assert_eq!(code(fill), ErrorCode::Forbidden);
    assert!(
        env.session(&made.workspace)
            .await
            .unwrap()
            .human_requests
            .is_empty()
    );

    let hosted = env
        .owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted).private_test())
        .await;
    assert_eq!(code(hosted), ErrorCode::BadRequest);

    // Its host token cannot open it to joins or share its tabs.
    let unkeyed = env.owner.create_workspace_on(private()).await.unwrap();
    let mut host = Client::connect(&env.socket, &unkeyed.host_token)
        .await
        .unwrap();
    let opened = host.open_tab(None).await.unwrap();
    let joinable = host.browser().set_joinable(Some("Test")).await;
    assert_eq!(code(joinable), ErrorCode::Forbidden);
    let shared = host.browser().share_tab(&opened).await;
    assert_eq!(code(shared), ErrorCode::Forbidden);
}

/// #610: a private hello admits only an agent token of a private test
/// workspace, and refuses any other before it counts or revives a session.
#[tokio::test]
async fn a_private_hello_admits_only_a_private_agent_and_revives_nothing() {
    let mut env = start().await;
    let personal = env
        .owner
        .create_workspace_on(WorkspaceOptions::default())
        .await
        .unwrap();
    drop(env.agent(&personal).await);
    env.agents(&personal.workspace, 0).await;
    env.service
        .settle_once(Duration::ZERO, Duration::from_secs(3600))
        .await;
    let settled = env.session(&personal.workspace).await.unwrap();
    assert_eq!(settled.state, SessionState::Settled);
    let refused = Client::hello_private(&env.socket, &personal.token).await;
    assert_eq!(code(refused.map(|_| ())), ErrorCode::Forbidden);
    let after = env.session(&personal.workspace).await.unwrap();
    assert_eq!(after.state, SessionState::Settled, "nothing revived it");
    assert_eq!(after.agents, 0);
    assert_eq!(after.last_call_ms, settled.last_call_ms);

    let private = env
        .owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test())
        .await
        .unwrap();
    let host = Client::hello_private(&env.socket, &private.host_token).await;
    assert_eq!(code(host.map(|_| ())), ErrorCode::Forbidden);
    let mut agent = Client::hello_private(&env.socket, &private.token)
        .await
        .unwrap();
    assert!(agent.list_tabs().await.unwrap().is_empty());
}

#[tokio::test]
async fn page_script_requires_an_engine_capability() {
    let mut env = start().await;
    let grant = env
        .owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test())
        .await
        .unwrap();
    let mut agent = env.agent(&grant).await;
    assert!(
        !agent
            .workspace_capabilities()
            .await
            .unwrap()
            .capabilities
            .contains(&clast_browser_sdk::Capability::RunPageScript)
    );
    let tab = agent.open_tab(None).await.unwrap();
    assert_eq!(
        code(agent.automation().run_page_script(&tab, "1", None).await),
        ErrorCode::Unsupported,
    );
}

/// #610: the same harness key names one private test workspace per engine,
/// so a request for another engine never gets this one back.
#[tokio::test]
async fn a_private_key_resumes_only_on_the_engine_it_asked_for() {
    let mut env = start().await;
    let on = |engine| WorkspaceOptions::new(engine).private_test();
    let chromium = env
        .owner
        .create_keyed_workspace("key-a", on(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let webkit = env
        .owner
        .create_keyed_workspace("key-a", on(WorkspaceEngine::Webkit))
        .await;
    assert_eq!(
        code(webkit),
        ErrorCode::Unsupported,
        "it asks for WebKit, which this service has not"
    );
    let again = env
        .owner
        .create_keyed_workspace("key-a", on(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    assert_eq!(again.workspace, chromium.workspace);
}
