//! #814: agents join a workspace by the person's approval, over the socket.
//! The fake engine serves pages; a bare SDK host stands in for the shell
//! where a test needs a connected host app.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::host::Host;
use clast_browser_sdk::{
    Client, ErrorCode, Event, JoinEnd, Role, Subscription, Tab, WorkspaceGrant,
};
use clast_browser_service::Service;

struct Env {
    socket: std::path::PathBuf,
    service: Arc<Service<FakeEngine>>,
    owner: String,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let env = start_default().await;
    // These tests cover the prompt; `auto_allow_join` tests use the default.
    env.service.set_auto_allow_join(false);
    env
}

async fn start_default() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    Env {
        socket,
        service,
        owner,
        _dir: dir,
    }
}

/// A workspace the person's app shows: its requests connection made it
/// joinable, and its subscription sees join requests.
struct Shown {
    grant: WorkspaceGrant,
    host: Client,
    requests: Subscription,
}

impl Env {
    async fn client(&self, token: &str) -> Client {
        Client::connect(&self.socket, token).await.unwrap()
    }

    async fn workspace(&self) -> WorkspaceGrant {
        self.client(&self.owner)
            .await
            .create_workspace()
            .await
            .unwrap()
    }

    async fn shown(&self, title: &str) -> Shown {
        let grant = self.workspace().await;
        let requests = self
            .client(&grant.host_token)
            .await
            .subscribe()
            .await
            .unwrap();
        let mut host = self.client(&grant.host_token).await;
        host.set_joinable(Some(title)).await.unwrap();
        Shown {
            grant,
            host,
            requests,
        }
    }

    async fn pair(&self) -> Client {
        Client::pair(&self.socket).await.unwrap()
    }
}

/// The next event, within a few seconds.
async fn next(events: &mut Subscription) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("an event in time")
        .unwrap()
        .expect("the stream is open")
}

/// Starts a join request on its own connection.
fn ask(
    env: &Env,
    workspace: &str,
    name: &str,
) -> tokio::task::JoinHandle<clast_browser_sdk::Result<clast_browser_sdk::JoinGrant>> {
    let socket = env.socket.clone();
    let (workspace, name) = (workspace.to_owned(), name.to_owned());
    tokio::spawn(async move {
        let mut pairing = Client::pair(&socket).await?;
        pairing.request_join(&workspace, &name).await
    })
}

/// The request id of the next join request, checking its name.
async fn requested(events: &mut Subscription, name: &str) -> u64 {
    match next(events).await {
        Event::JoinRequested { request, name: n } => {
            assert_eq!(n, name);
            request
        }
        other => panic!("expected a join request, got {other:?}"),
    }
}

fn code<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) -> ErrorCode {
    result.unwrap_err().code().unwrap()
}

#[tokio::test]
async fn an_approved_agent_joins_with_its_own_grant() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;

    let mut pairing = env.pair().await;
    assert_eq!(pairing.role(), &Role::Pairing);
    let list = pairing.list_joinable().await.unwrap();
    assert_eq!(list.workspaces.len(), 1);
    assert_eq!(list.workspaces[0].workspace, shown.grant.workspace);
    assert_eq!(list.workspaces[0].title, "Clast Browser");
    // A pairing connection reaches no pages.
    assert_eq!(code(pairing.open_tab(None).await), ErrorCode::Forbidden);

    let asking = ask(&env, &shown.grant.workspace, "Claude Code");
    let request = requested(&mut shown.requests, "Claude Code").await;
    shown.host.answer_join(request, true).await.unwrap();
    // The grant exists once the answer returns, before the requester has
    // its reply.
    let ended = Event::JoinEnded {
        request,
        reason: JoinEnd::Allowed,
    };
    assert_eq!(next(&mut shown.requests).await, ended);
    let listed = shown.host.list_grants().await.unwrap();
    assert_eq!(listed.len(), 1);
    let joined = asking.await.unwrap().unwrap();
    // #21: the agent gets a workspace of its own, not the window's.
    assert_ne!(joined.workspace, shown.grant.workspace);
    assert_eq!(listed[0].grant, joined.grant);

    // The grant reaches that workspace as an agent, across reconnects.
    for _ in 0..2 {
        let mut agent = env.client(&joined.token).await;
        let role = Role::Workspace {
            workspace: joined.workspace.clone(),
        };
        assert_eq!(agent.role(), &role);
        agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    }
    let grants = shown.host.list_grants().await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].grant, joined.grant);
    assert_eq!(grants[0].name, "Claude Code");
}

#[tokio::test]
async fn agent_tokens_and_grants_never_act_for_the_person() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;
    let asking = ask(&env, &shown.grant.workspace, "agent");
    let request = requested(&mut shown.requests, "agent").await;
    shown.host.answer_join(request, true).await.unwrap();
    let joined = asking.await.unwrap().unwrap();
    let tab = shown
        .host
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();

    for token in [&shown.grant.token, &joined.token] {
        let mut agent = env.client(token).await;
        assert_eq!(code(agent.take_over(&tab).await), ErrorCode::Forbidden);
        assert_eq!(
            code(agent.set_joinable(Some("mine")).await),
            ErrorCode::Forbidden
        );
        assert_eq!(code(agent.focused().await), ErrorCode::Forbidden);
        assert_eq!(
            code(agent.answer_join(request, true).await),
            ErrorCode::Forbidden
        );
        assert_eq!(code(agent.list_grants().await), ErrorCode::Forbidden);
        let revoke = agent.revoke_grant(&joined.grant).await;
        assert_eq!(code(revoke), ErrorCode::Forbidden);
        assert_eq!(code(agent.list_joinable().await), ErrorCode::Forbidden);
    }
    // Neither can attach as a host, even to a hosted workspace.
    let hosted = env
        .client(&env.owner)
        .await
        .create_hosted_workspace()
        .await
        .unwrap();
    for token in [&hosted.token, &joined.token] {
        let refused = Host::connect(&env.socket, token, "fake", &["open"]).await;
        let code = refused.err().unwrap().code();
        assert!(
            matches!(code, Some(ErrorCode::Forbidden)),
            "agent tokens never host: {code:?}"
        );
    }
    Host::connect(&env.socket, &hosted.host_token, "fake", &["open"])
        .await
        .unwrap();
    // The grant was not consumed or widened by any of that.
    let mut agent = env.client(&joined.token).await;
    agent.open_tab(None).await.unwrap();
}

#[tokio::test]
async fn denial_timeout_a_dropped_requester_and_host_loss_each_end_a_request() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;
    let workspace = shown.grant.workspace.clone();

    // Denied.
    let asking = ask(&env, &workspace, "denied");
    let request = requested(&mut shown.requests, "denied").await;
    shown.host.answer_join(request, false).await.unwrap();
    assert_eq!(code(asking.await.unwrap()), ErrorCode::JoinDenied);
    let ended = Event::JoinEnded {
        request,
        reason: JoinEnd::Denied,
    };
    assert_eq!(next(&mut shown.requests).await, ended);
    // An answered request cannot be answered again.
    let again = shown.host.answer_join(request, true).await;
    assert_eq!(code(again), ErrorCode::UnknownJoin);

    // Timed out.
    env.service.set_join_timeout(Duration::from_millis(200));
    let asking = ask(&env, &workspace, "slow");
    let request = requested(&mut shown.requests, "slow").await;
    assert_eq!(code(asking.await.unwrap()), ErrorCode::JoinTimeout);
    let ended = Event::JoinEnded {
        request,
        reason: JoinEnd::Timeout,
    };
    assert_eq!(next(&mut shown.requests).await, ended);
    env.service.set_join_timeout(Duration::from_secs(60));

    // The requester hung up.
    let asking = ask(&env, &workspace, "gone");
    let request = requested(&mut shown.requests, "gone").await;
    asking.abort();
    let ended = Event::JoinEnded {
        request,
        reason: JoinEnd::RequesterGone,
    };
    assert_eq!(next(&mut shown.requests).await, ended);

    // The host's subscription went away while a request waited.
    let asking = ask(&env, &workspace, "orphan");
    requested(&mut shown.requests, "orphan").await;
    drop(shown.requests);
    assert_eq!(code(asking.await.unwrap()), ErrorCode::HostGone);

    // With nobody listening, a request ends at once.
    let mut pairing = env.pair().await;
    let at_once = pairing.request_join(&workspace, "late").await;
    assert_eq!(code(at_once), ErrorCode::HostGone);
}

#[tokio::test]
async fn closing_the_advertising_connection_ends_requests_and_joinability() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;
    let workspace = shown.grant.workspace.clone();
    let asking = ask(&env, &workspace, "waiting");
    requested(&mut shown.requests, "waiting").await;
    drop(shown.host);
    assert_eq!(code(asking.await.unwrap()), ErrorCode::HostGone);

    let mut pairing = env.pair().await;
    assert!(pairing.list_joinable().await.unwrap().workspaces.is_empty());
    let refused = pairing.request_join(&workspace, "late").await;
    assert_eq!(code(refused), ErrorCode::NotJoinable);
}

#[tokio::test]
async fn discovery_reports_a_connected_host_with_nothing_joinable() {
    let env = start().await;
    let mut pairing = env.pair().await;
    let empty = pairing.list_joinable().await.unwrap();
    assert!(!empty.host_connected);
    assert!(empty.workspaces.is_empty());

    let hosted = env
        .client(&env.owner)
        .await
        .create_hosted_workspace()
        .await
        .unwrap();
    let _host = Host::connect(&env.socket, &hosted.host_token, "fake", &["open"])
        .await
        .unwrap();
    // R19: a host is connected, but the person has not allowed joining.
    let list = pairing.list_joinable().await.unwrap();
    assert!(list.host_connected);
    assert!(list.workspaces.is_empty());
    let refused = pairing.request_join(&hosted.workspace, "agent").await;
    assert_eq!(code(refused), ErrorCode::NotJoinable);
    let unknown = pairing.request_join("w999", "agent").await;
    assert_eq!(code(unknown), ErrorCode::NotJoinable);
}

#[tokio::test]
async fn the_most_recently_focused_workspace_lists_first() {
    let env = start().await;
    let mut first = env.shown("First").await;
    let mut second = env.shown("Second").await;
    second.host.focused().await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    first.host.focused().await.unwrap();

    let mut pairing = env.pair().await;
    let titles: Vec<String> = pairing
        .list_joinable()
        .await
        .unwrap()
        .workspaces
        .into_iter()
        .map(|w| w.title)
        .collect();
    assert_eq!(titles, ["First", "Second"]);

    // Withdrawing joinability takes a workspace off the list.
    first.host.set_joinable(None).await.unwrap();
    let left = pairing.list_joinable().await.unwrap().workspaces;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].title, "Second");
}

#[tokio::test]
async fn revoking_a_grant_closes_its_connections_and_its_token() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;
    let asking = ask(&env, &shown.grant.workspace, "agent");
    let request = requested(&mut shown.requests, "agent").await;
    shown.host.answer_join(request, true).await.unwrap();
    let joined = asking.await.unwrap().unwrap();
    let mut agent = env.client(&joined.token).await;
    let mut events = env.client(&joined.token).await.subscribe().await.unwrap();
    agent.list_tabs().await.unwrap();

    shown.host.revoke_grant(&joined.grant).await.unwrap();
    assert!(agent.list_tabs().await.is_err(), "its connection closed");
    let closed = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
    assert!(
        matches!(closed, Ok(Err(_) | Ok(None))),
        "its event stream closed: {closed:?}"
    );
    let refused = Client::connect(&env.socket, &joined.token).await;
    assert_eq!(code(refused.map(|_| ())), ErrorCode::Unauthorized);
    assert!(shown.host.list_grants().await.unwrap().is_empty());
    let twice = shown.host.revoke_grant(&joined.grant).await;
    assert_eq!(code(twice), ErrorCode::UnknownJoin);
    // The workspace's own agent token is untouched.
    env.client(&shown.grant.token)
        .await
        .list_tabs()
        .await
        .unwrap();
}

#[tokio::test]
async fn by_default_a_join_is_granted_at_once_and_the_host_hears_who_joined() {
    let env = start_default().await;
    // Not joinable, or no host listening: refused as when asking.
    let workspace = env.workspace().await.workspace;
    let refused = env.pair().await.request_join(&workspace, "agent").await;
    assert_eq!(code(refused), ErrorCode::NotJoinable);
    let mut shown = env.shown("Clast Browser").await;
    let bad = env
        .pair()
        .await
        .request_join(&shown.grant.workspace, "")
        .await;
    assert_eq!(code(bad), ErrorCode::BadRequest);

    let mut pairing = env.pair().await;
    let joined = pairing
        .request_join(&shown.grant.workspace, "Claude Code")
        .await
        .unwrap();
    let notice = Event::Joined {
        grant: joined.grant.clone(),
        name: "Claude Code".into(),
    };
    assert_eq!(next(&mut shown.requests).await, notice);
    let grants = shown.host.list_grants().await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].name, "Claude Code");
    let mut agent = env.client(&joined.token).await;
    agent.open_tab(Some("http://fixture.test/a")).await.unwrap();

    // Revoking works as for an approved join.
    shown.host.revoke_grant(&joined.grant).await.unwrap();
    let refused = Client::connect(&env.socket, &joined.token).await;
    assert_eq!(code(refused.map(|_| ())), ErrorCode::Unauthorized);
}

#[tokio::test]
async fn join_requests_reach_host_subscribers_only() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;
    let mut agent_events = env
        .client(&shown.grant.token)
        .await
        .subscribe()
        .await
        .unwrap();

    let asking = ask(&env, &shown.grant.workspace, "agent");
    let request = requested(&mut shown.requests, "agent").await;
    shown.host.answer_join(request, false).await.unwrap();
    assert_eq!(code(asking.await.unwrap()), ErrorCode::JoinDenied);

    // The agents' stream skips the request and its end.
    let mut agent = env.client(&shown.grant.token).await;
    let tab: Tab = agent.open_tab(None).await.unwrap();
    let opened = next(&mut agent_events).await;
    assert!(matches!(opened, Event::TabOpened { tab: t, .. } if t == tab.0));
}

#[tokio::test]
async fn a_join_name_is_bounded_plain_text() {
    let env = start().await;
    let shown = env.shown("Clast Browser").await;
    let mut pairing = env.pair().await;
    for name in ["", "line\nbreak", &"x".repeat(101)] {
        let refused = pairing.request_join(&shown.grant.workspace, name).await;
        assert_eq!(code(refused), ErrorCode::BadRequest, "{name:?}");
    }
}

/// Joins `shown` by the default auto-allow, as `name`.
async fn join(env: &Env, shown: &Shown, name: &str) -> clast_browser_sdk::JoinGrant {
    env.pair()
        .await
        .request_join(&shown.grant.workspace, name)
        .await
        .unwrap()
}

/// The session ids the owner sees.
async fn session_ids(env: &Env) -> Vec<String> {
    let mut owner = env.client(&env.owner).await;
    let sessions = owner.list_sessions().await.unwrap();
    sessions.into_iter().map(|s| s.id).collect()
}

#[tokio::test]
async fn joined_agents_never_see_each_others_or_the_persons_tabs() {
    let env = start_default().await;
    let mut shown = env.shown("Clast Browser").await;
    let persons = shown
        .host
        .open_tab(Some("http://fixture.test/mine"))
        .await
        .unwrap();
    shown
        .host
        .open_tab(Some("http://fixture.test/also-mine"))
        .await
        .unwrap();

    let (a, b) = (join(&env, &shown, "A").await, join(&env, &shown, "B").await);
    assert_ne!(a.workspace, b.workspace);
    let mut agent_a = env.client(&a.token).await;
    let mut agent_b = env.client(&b.token).await;
    let tab_a = agent_a
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();

    assert_eq!(agent_a.list_tabs().await.unwrap().len(), 1);
    assert!(agent_b.list_tabs().await.unwrap().is_empty(), "B sees none");
    // Neither reaches the person's tabs, nor B agent A's.
    assert_eq!(agent_a.list_tabs().await.unwrap()[0].tab, tab_a);
    let second = Tab("t2".into());
    assert_eq!(
        code(agent_a.navigate(&second, "http://fixture.test/x").await),
        ErrorCode::UnknownTab
    );
    assert_eq!(
        code(agent_b.navigate(&tab_a, "http://fixture.test/x").await),
        ErrorCode::UnknownTab
    );
    // The person's window still has its two tabs, untouched.
    let mine = shown.host.list_tabs().await.unwrap();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().any(|t| t.tab == persons));
}

#[tokio::test]
async fn revoking_or_ending_a_joined_agent_closes_its_session_and_tabs() {
    let env = start_default().await;
    env.service.set_end_grace(Duration::from_millis(50));
    let mut shown = env.shown("Clast Browser").await;

    // Revoked in Manage Approved Agents: its own session ends.
    let revoked = join(&env, &shown, "revoked").await;
    env.client(&revoked.token)
        .await
        .open_tab(None)
        .await
        .unwrap();
    assert!(session_ids(&env).await.contains(&revoked.workspace));
    shown.host.revoke_grant(&revoked.grant).await.unwrap();
    gone(&env, &revoked.workspace).await;

    // Ended from the sessions list: its grant leaves the window's list.
    let ended = join(&env, &shown, "ended").await;
    env.client(&ended.token).await.open_tab(None).await.unwrap();
    let mut owner = env.client(&env.owner).await;
    owner.end_session(&ended.workspace).await.unwrap();
    gone(&env, &ended.workspace).await;
    assert!(shown.host.list_grants().await.unwrap().is_empty());
    let refused = Client::connect(&env.socket, &ended.token).await;
    assert_eq!(code(refused.map(|_| ())), ErrorCode::Unauthorized);
    // The window keeps its own session.
    assert!(session_ids(&env).await.contains(&shown.grant.workspace));
}

/// Waits until session `id` is no longer listed.
async fn gone(env: &Env, id: &str) {
    for _ in 0..100 {
        if !session_ids(env).await.iter().any(|s| s == id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("session {id} still listed");
}
