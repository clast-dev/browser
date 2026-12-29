//! #814: agents join a workspace by the person's approval, over the socket.
//! The fake engine serves pages; a bare SDK host stands in for the shell
//! where a test needs a connected host app.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::Engine;
use clast_browser_engine_fake::{
    DrivingEngine, FakeEngine, KeyLog, LoggingEngine, OverlayGate, SlowOverlayEngine,
};
use clast_browser_protocol::settings;
use clast_browser_sdk::host::{Host, HostCalls, HostEvent, HostOp, HostResult, HostSender};
use clast_browser_sdk::{
    Client, DriveInput, ErrorCode, Event, JoinEnd, JoinRole, JoinScope, NoteImage, OverlayItem,
    Role, Step, Subscription, Tab, Target, Watch, WorkspaceEngine, WorkspaceGrant,
    WorkspaceOptions,
};
use clast_browser_service::Service;

struct Env {
    socket: std::path::PathBuf,
    service: Arc<Service>,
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
    start_with(FakeEngine).await
}

async fn start_with(engine: impl Engine) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(engine, dir.path().join("files"));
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
        host.browser().set_joinable(Some(title)).await.unwrap();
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
        Event::JoinRequested {
            request, name: n, ..
        } => {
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
async fn opening_the_browser_requires_pairing_and_an_app() {
    let env = start().await;
    let missing_app = env._dir.path().join("missing-app");
    env.service
        .set_webkit_host(missing_app, env.socket.clone(), None);
    let mut owner = env.client(&env.owner).await;
    assert_eq!(code(owner.open_browser().await), ErrorCode::Forbidden);
    assert_eq!(
        code(env.pair().await.open_browser().await),
        ErrorCode::Unsupported
    );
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
    shown
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    // The grant exists once the answer returns, before the requester has
    // its reply.
    let ended = Event::JoinEnded {
        request,
        reason: JoinEnd::Allowed,
    };
    assert_eq!(next(&mut shown.requests).await, ended);
    let listed = shown.host.browser().grants(None).await.unwrap();
    assert_eq!(listed.len(), 1);
    let joined = asking.await.unwrap().unwrap();
    assert_eq!(joined.workspace, shown.grant.workspace);
    assert_eq!(listed[0].grant, joined.grant);

    // The grant reaches the workspace as an agent, across reconnects.
    for _ in 0..2 {
        let mut agent = env.client(&joined.token).await;
        let role = Role::Workspace {
            workspace: shown.grant.workspace.clone(),
        };
        assert_eq!(agent.role(), &role);
        agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    }
    let grants = shown.host.browser().grants(None).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].grant, joined.grant);
    assert_eq!(grants[0].name, "Claude Code");
}

#[tokio::test]
async fn only_host_subscribers_see_which_approved_grant_opened_a_tab() {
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
    shown
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let joined = asking.await.unwrap().unwrap();
    let mut agent = env.client(&joined.token).await;
    assert!(matches!(
        next(&mut shown.requests).await,
        Event::JoinEnded { .. }
    ));

    let host_tab = shown.host.open_tab(None).await.unwrap();
    assert!(matches!(
        next(&mut shown.requests).await,
        Event::TabOpened { tab, .. } if tab == host_tab.0
    ));
    let agent_tab = agent.open_tab(None).await.unwrap();
    let (mut saw_open, mut saw_grant, mut saw_mark) = (false, false, false);
    for _ in 0..3 {
        match next(&mut shown.requests).await {
            Event::TabOpened { tab, .. } => {
                assert_eq!(tab, agent_tab.0);
                saw_open = true;
            }
            Event::PairedTabOpened { tab, grant, name } => {
                assert_eq!(tab, agent_tab.0);
                assert_eq!(grant, joined.grant);
                assert_eq!(name, "agent");
                saw_grant = true;
            }
            Event::TabAgent { tab, agent } => {
                assert_eq!(tab, agent_tab.0);
                assert_eq!(agent.unwrap().grant, joined.grant);
                saw_mark = true;
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(saw_open && saw_grant && saw_mark);

    // A later ordinary event confirms the subscription skipped the
    // grant event, regardless of its order relative to TabOpened.
    agent.close_tab(&agent_tab).await.unwrap();
    for expected in [host_tab, agent_tab.clone()] {
        assert!(matches!(
            next(&mut agent_events).await,
            Event::TabOpened { tab, .. } if tab == expected.0
        ));
    }
    assert!(matches!(
        next(&mut agent_events).await,
        Event::TabClosed { tab } if tab == agent_tab.0
    ));
}

/// The next change of a tab's agent: the tab, and the new agent's grant.
async fn marked(events: &mut Subscription) -> (String, Option<String>) {
    loop {
        if let Event::TabAgent { tab, agent } = next(events).await {
            return (tab, agent.map(|agent| agent.grant));
        }
    }
}

/// #193: agents that share the window under one name.
#[tokio::test]
async fn a_tab_shows_the_joined_agent_that_last_acted_until_its_grant_ends() {
    let env = start_default().await;
    let mut shown = env.shown("Clast Browser").await;
    let workspace = shown.grant.workspace.clone();
    let mut joined = Vec::new();
    for _ in 0..2 {
        let mut pairing = env.pair().await;
        let grant = pairing.request_join(&workspace, "Claude Code").await;
        joined.push(grant.unwrap());
    }
    let grants = shown.host.browser().grants(None).await.unwrap();
    let mark = |i: usize| {
        let entry = grants.iter().find(|g| g.grant == joined[i].grant);
        entry.unwrap().mark.clone().unwrap()
    };
    assert_ne!(mark(0).color, mark(1).color);
    assert_ne!(mark(0).glyph, mark(1).glyph);

    let mut first = env.client(&joined[0].token).await;
    let mut second = env.client(&joined[1].token).await;
    let url = Some("http://fixture.test/a");
    let yours = shown.host.open_tab(url).await.unwrap();
    let a = first.open_tab(url).await.unwrap();
    let b = second.open_tab(url).await.unwrap();
    let grant = |i: usize| Some(joined[i].grant.clone());
    assert_eq!(marked(&mut shown.requests).await, (a.0.clone(), grant(0)));
    assert_eq!(marked(&mut shown.requests).await, (b.0.clone(), grant(1)));

    // Reading leaves a tab's agent, and so does the person's own use.
    second.snapshot(&a).await.unwrap();
    shown.host.reload(&a).await.unwrap();
    let tabs = shown.host.list_tabs().await.unwrap();
    let agent = |tab: &Tab| tabs.iter().find(|t| t.tab == *tab).unwrap().agent.clone();
    assert_eq!(agent(&yours), None);
    let shows = agent(&a).unwrap();
    assert_eq!(
        (shows.name.as_str(), &shows.mark),
        ("Claude Code", &mark(0))
    );
    assert_eq!(agent(&b).unwrap().mark, mark(1));
    // Agents do not learn each other's grants.
    let seen = second.list_tabs().await.unwrap();
    assert!(seen.iter().all(|t| t.agent.is_none()));

    // Acting moves it, in the person's tab too; a tab that does not exist
    // gets none.
    let unknown = second.reload(&Tab("t999".into())).await;
    assert_eq!(code(unknown), ErrorCode::UnknownTab);
    // Nor does a call that is refused: the next mark is the reload's.
    let refused = second.automation().workflow(&a, Vec::<Step>::new()).await;
    assert_eq!(code(refused), ErrorCode::BadRequest);
    let read = second
        .automation()
        .workflow(&a, [Step::Sleep { ms: 1 }])
        .await;
    assert!(read.unwrap().failed.is_none());
    // A workflow refused at its first step answers with a report.
    shown.host.browser().take_over(&a).await.unwrap();
    let url = "http://fixture.test/b".into();
    let report = second
        .automation()
        .workflow(&a, [Step::Navigate { url }])
        .await
        .unwrap();
    let refused = report.failed.unwrap().error.code;
    assert_eq!(refused, ErrorCode::UnderHumanControl);
    shown.host.browser().hand_back(&a).await.unwrap();
    let tabs = shown.host.list_tabs().await.unwrap();
    let still = tabs.iter().find(|t| t.tab == a).unwrap().agent.clone();
    assert_eq!(still.unwrap().grant, joined[0].grant);
    second.reload(&a).await.unwrap();
    assert_eq!(marked(&mut shown.requests).await, (a.0.clone(), grant(1)));
    first.reload(&yours).await.unwrap();
    assert_eq!(
        marked(&mut shown.requests).await,
        (yours.0.clone(), grant(0))
    );

    shown
        .host
        .browser()
        .revoke_grant(None, &joined[1].grant)
        .await
        .unwrap();
    let mut ended = [
        marked(&mut shown.requests).await,
        marked(&mut shown.requests).await,
    ];
    ended.sort();
    assert_eq!(ended, [(a.0.clone(), None), (b.0.clone(), None)]);
    let tabs = shown.host.list_tabs().await.unwrap();
    let left: Vec<_> = tabs.iter().filter(|t| t.agent.is_some()).collect();
    assert_eq!(left.len(), 1, "the other agent keeps its tab");
    assert_eq!(left[0].tab, yours);

    let shown = format!("{grants:?} {tabs:?} {seen:?}");
    assert!(joined.iter().all(|j| !shown.contains(&j.token)));
}

#[tokio::test]
async fn agent_tokens_and_grants_never_act_for_the_person() {
    let env = start().await;
    let mut shown = env.shown("Clast Browser").await;
    let asking = ask(&env, &shown.grant.workspace, "agent");
    let request = requested(&mut shown.requests, "agent").await;
    shown
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let joined = asking.await.unwrap().unwrap();
    let tab = shown
        .host
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();

    for token in [&shown.grant.token, &joined.token] {
        let mut agent = env.client(token).await;
        assert_eq!(
            code(agent.browser().take_over(&tab).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(agent.browser().set_joinable(Some("mine")).await),
            ErrorCode::Forbidden
        );
        assert_eq!(code(agent.browser().focused().await), ErrorCode::Forbidden);
        assert_eq!(
            code(agent.browser().answer_join(request, true).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(agent.browser().grants(None).await),
            ErrorCode::Forbidden
        );
        let revoke = agent.browser().revoke_grant(None, &joined.grant).await;
        assert_eq!(code(revoke), ErrorCode::Forbidden);
        assert_eq!(code(agent.list_joinable().await), ErrorCode::Forbidden);
    }
    // Neither can attach as a host, even to a hosted workspace.
    let hosted = env
        .client(&env.owner)
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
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
    shown
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    assert_eq!(code(asking.await.unwrap()), ErrorCode::JoinDenied);
    let ended = Event::JoinEnded {
        request,
        reason: JoinEnd::Denied,
    };
    assert_eq!(next(&mut shown.requests).await, ended);
    // An answered request cannot be answered again.
    let again = shown.host.browser().answer_join(request, true).await;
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
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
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
    second.host.browser().focused().await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    first.host.browser().focused().await.unwrap();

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
    first.host.browser().set_joinable(None).await.unwrap();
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
    shown
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let joined = asking.await.unwrap().unwrap();
    let mut agent = env.client(&joined.token).await;
    let mut events = env.client(&joined.token).await.subscribe().await.unwrap();
    agent.list_tabs().await.unwrap();

    shown
        .host
        .browser()
        .revoke_grant(None, &joined.grant)
        .await
        .unwrap();
    assert!(agent.list_tabs().await.is_err(), "its connection closed");
    let closed = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
    assert!(
        matches!(closed, Ok(Err(_) | Ok(None))),
        "its event stream closed: {closed:?}"
    );
    let refused = Client::connect(&env.socket, &joined.token).await;
    assert_eq!(code(refused.map(|_| ())), ErrorCode::Unauthorized);
    assert!(shown.host.browser().grants(None).await.unwrap().is_empty());
    let twice = shown.host.browser().revoke_grant(None, &joined.grant).await;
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
        project: None,
        own_space: false,
    };
    assert_eq!(next(&mut shown.requests).await, notice);
    let grants = shown.host.browser().grants(None).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].name, "Claude Code");
    let mut agent = env.client(&joined.token).await;
    agent.open_tab(Some("http://fixture.test/a")).await.unwrap();

    // Revoking works as for an approved join.
    shown
        .host
        .browser()
        .revoke_grant(None, &joined.grant)
        .await
        .unwrap();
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
    shown
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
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

// #105: approvals in a window on the person's profile last
// "this time" or "always for this project".

impl Env {
    /// A window on the person's profile.
    async fn profile(&self) -> Shown {
        let shown = self.shown("Clast Browser").await;
        let mut host = shown.host;
        host.browser()
            .set_profile_joinable("Clast Browser")
            .await
            .unwrap();
        Shown { host, ..shown }
    }
}

/// Starts a join request reporting `project`, on its own connection.
fn ask_from(
    env: &Env,
    workspace: &str,
    name: &str,
    project: Option<&str>,
) -> tokio::task::JoinHandle<clast_browser_sdk::Result<clast_browser_sdk::JoinGrant>> {
    let socket = env.socket.clone();
    let (workspace, name) = (workspace.to_owned(), name.to_owned());
    let project = project.map(str::to_owned);
    tokio::spawn(async move {
        let mut pairing = Client::pair(&socket).await?;
        pairing
            .request_join_from(&workspace, &name, project.as_deref())
            .await
    })
}

/// The next join request's id, checking the project it reports.
async fn requested_from(events: &mut Subscription, project: Option<&str>) -> u64 {
    match next(events).await {
        Event::JoinRequested {
            request,
            project: p,
            ..
        } => {
            assert_eq!(p.as_deref(), project);
            request
        }
        other => panic!("expected a join request, got {other:?}"),
    }
}

/// Approves the next request "this time" in profile window `shown`.
async fn approved(env: &Env, shown: &mut Shown) -> clast_browser_sdk::JoinGrant {
    let asking = ask(env, &shown.grant.workspace, "agent");
    let request = requested(&mut shown.requests, "agent").await;
    shown
        .host
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    asking.await.unwrap().unwrap()
}

async fn refused(env: &Env, token: &str) -> bool {
    Client::connect(&env.socket, token)
        .await
        .err()
        .and_then(|e| e.code())
        == Some(ErrorCode::Unauthorized)
}

#[tokio::test]
async fn an_approval_in_a_profile_window_lasts_this_time() {
    let env = start().await;
    let mut profile = env.profile().await;
    let joined = approved(&env, &mut profile).await;
    let grants = profile.host.browser().grants(None).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].grant, joined.grant);
    // Approved with no scope, a profile window's join lasts this time.
    assert_eq!(grants[0].scope, Some(JoinScope::ThisTime));
    env.client(&joined.token).await.list_tabs().await.unwrap();
}

/// #402: the setting covers the person's own window too, and the grant ends
/// on its own there.
#[tokio::test]
async fn auto_allow_covers_a_profile_window_for_this_time() {
    let env = start_default().await;
    let idle = Duration::from_millis(400);
    env.service
        .set_this_time_limits(idle, Duration::from_secs(60));
    let mut profile = env.profile().await;
    let joined = env
        .pair()
        .await
        .request_join(&profile.grant.workspace, "agent")
        .await
        .unwrap();
    assert!(matches!(
        next(&mut profile.requests).await,
        Event::Joined { .. }
    ));
    let grants = profile.host.browser().grants(None).await.unwrap();
    assert_eq!(grants[0].scope, Some(JoinScope::ThisTime));
    env.client(&joined.token).await.list_tabs().await.unwrap();
    tokio::time::sleep(idle * 3).await;
    assert!(refused(&env, &joined.token).await);
    let grants = profile.host.browser().grants(None).await.unwrap();
    assert!(grants.is_empty());

    // A feature still asks there.
    let (socket, workspace) = (env.socket.clone(), profile.grant.workspace.clone());
    let asking = tokio::spawn(async move {
        let mut pairing = Client::pair(&socket).await?;
        pairing.request_feature_join(&workspace, "reporter").await
    });
    let request = requested(&mut profile.requests, "reporter").await;
    let mut host = profile.host;
    host.browser().answer_join(request, false).await.unwrap();
    assert_eq!(code(asking.await.unwrap()), ErrorCode::JoinDenied);

    // Another workspace's grant lasts until it is revoked.
    let mut other = env.shown("Other").await;
    let joined = env
        .pair()
        .await
        .request_join(&other.grant.workspace, "agent")
        .await
        .unwrap();
    assert!(matches!(
        next(&mut other.requests).await,
        Event::Joined { .. }
    ));
    let grants = other.host.browser().grants(None).await.unwrap();
    assert_eq!(grants[0].grant, joined.grant);
    assert_eq!(grants[0].scope, None);
}

#[tokio::test]
async fn turning_auto_allow_off_applies_to_the_next_join() {
    let env = start_default().await;
    let mut profile = env.profile().await;
    let files = env._dir.path().join("files");
    std::fs::create_dir_all(&files).unwrap();
    settings::set(&files, "sessions.auto_allow_join", "off").unwrap();
    let shown = async || {
        let mut owner = env.client(&env.owner).await;
        let all = owner.browser().settings().await.unwrap();
        let key = "sessions.auto_allow_join";
        all.into_iter().find(|s| s.key == key).unwrap().value
    };
    assert_eq!(shown().await, "off");
    // A file that cannot be read asks too, and says so.
    settings::set(&files, "sessions.auto_allow_join", "on").unwrap();
    assert_eq!(shown().await, "on");
    std::fs::write(settings::path(&files), "not toml [").unwrap();
    assert_eq!(shown().await, "off");
    let asking = ask(&env, &profile.grant.workspace, "agent");
    let request = requested(&mut profile.requests, "agent").await;
    profile
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    assert_eq!(code(asking.await.unwrap()), ErrorCode::JoinDenied);
}

#[tokio::test]
async fn grants_from_before_a_window_turns_profile_end() {
    let env = start_default().await;
    let mut shown = env.shown("Clast Browser").await;
    let joined = env
        .pair()
        .await
        .request_join(&shown.grant.workspace, "agent")
        .await
        .unwrap();
    assert!(matches!(
        next(&mut shown.requests).await,
        Event::Joined { .. }
    ));
    let mut agent = env.client(&joined.token).await;
    agent.list_tabs().await.unwrap();

    let mut host = shown.host;
    host.browser()
        .set_profile_joinable("Clast Browser")
        .await
        .unwrap();
    assert!(agent.list_tabs().await.is_err(), "its connection closed");
    assert!(refused(&env, &joined.token).await);
    assert!(host.browser().grants(None).await.unwrap().is_empty());
    // A workspace token handed out by the person keeps working.
    env.client(&shown.grant.token)
        .await
        .list_tabs()
        .await
        .unwrap();
    // Grants approved under the profile rule survive a re-advert.
    env.service.set_auto_allow_join(false);
    let mut profile = Shown { host, ..shown };
    let kept = approved(&env, &mut profile).await;
    profile
        .host
        .browser()
        .set_profile_joinable("Clast Browser")
        .await
        .unwrap();
    env.client(&kept.token).await.list_tabs().await.unwrap();
}

#[tokio::test]
async fn this_time_ends_once_no_connection_held_it_for_the_idle_limit() {
    let env = start().await;
    let idle = Duration::from_millis(400);
    env.service
        .set_this_time_limits(idle, Duration::from_secs(60));
    let mut profile = env.profile().await;
    let joined = approved(&env, &mut profile).await;

    // Held past the idle limit, and reconnecting within it, keeps it.
    let mut agent = env.client(&joined.token).await;
    tokio::time::sleep(idle * 2).await;
    agent.list_tabs().await.unwrap();
    drop(agent);
    tokio::time::sleep(idle / 4).await;
    let agent = env.client(&joined.token).await;
    drop(agent);

    tokio::time::sleep(idle * 3).await;
    assert!(refused(&env, &joined.token).await);
    assert!(
        profile
            .host
            .browser()
            .grants(None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn this_time_ends_at_its_cap_even_while_held() {
    let env = start().await;
    let max = Duration::from_millis(500);
    env.service
        .set_this_time_limits(Duration::from_secs(60), max);
    let mut profile = env.profile().await;
    let joined = approved(&env, &mut profile).await;
    let mut agent = env.client(&joined.token).await;
    agent.list_tabs().await.unwrap();

    tokio::time::sleep(max * 3).await;
    assert!(agent.list_tabs().await.is_err(), "its connection closed");
    assert!(refused(&env, &joined.token).await);
    assert!(
        profile
            .host
            .browser()
            .grants(None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn always_for_this_project_admits_the_same_project_without_asking() {
    let env = start().await;
    let mut profile = env.profile().await;
    let workspace = profile.grant.workspace.clone();

    // A request with no project can't be approved for one, and stays
    // answerable.
    let asking = ask_from(&env, &workspace, "agent", None);
    let request = requested_from(&mut profile.requests, None).await;
    let refused_scope = profile
        .host
        .browser()
        .allow_join(request, JoinScope::Project)
        .await;
    assert_eq!(code(refused_scope), ErrorCode::BadRequest);
    profile
        .host
        .browser()
        .allow_join(request, JoinScope::ThisTime)
        .await
        .unwrap();
    asking.await.unwrap().unwrap();
    assert!(matches!(
        next(&mut profile.requests).await,
        Event::JoinEnded { .. }
    ));

    let asking = ask_from(&env, &workspace, "first", Some("/work/app"));
    let request = requested_from(&mut profile.requests, Some("/work/app")).await;
    profile
        .host
        .browser()
        .allow_join(request, JoinScope::Project)
        .await
        .unwrap();
    let first = asking.await.unwrap().unwrap();
    assert!(matches!(
        next(&mut profile.requests).await,
        Event::JoinEnded { .. }
    ));
    // Connected, so a later join of the project leaves it alone.
    let _first_agent = env.client(&first.token).await;

    // The same project joins at once, and the window hears who joined.
    let second = env
        .pair()
        .await
        .request_join_from(&workspace, "second", Some("/work/app"))
        .await
        .unwrap();
    let notice = Event::Joined {
        grant: second.grant.clone(),
        name: "second".into(),
        project: Some("/work/app".into()),
        own_space: false,
    };
    assert_eq!(next(&mut profile.requests).await, notice);
    let listed = profile.host.browser().grants(None).await.unwrap();
    let project_grants: Vec<_> = listed
        .iter()
        .filter(|g| g.scope == Some(JoinScope::Project))
        .collect();
    assert_eq!(project_grants.len(), 2);
    assert!(
        project_grants
            .iter()
            .all(|g| g.project.as_deref() == Some("/work/app"))
    );
    // Joining again replaces the project's grants nobody holds: the
    // unconnected second goes, the connected first stays.
    let third = env
        .pair()
        .await
        .request_join_from(&workspace, "third", Some("/work/app"))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut profile.requests).await,
        Event::Joined { .. }
    ));
    assert!(refused(&env, &second.token).await);
    let mut kept: Vec<String> = profile
        .host
        .browser()
        .grants(None)
        .await
        .unwrap()
        .into_iter()
        .filter(|g| g.scope == Some(JoinScope::Project))
        .map(|g| g.grant)
        .collect();
    kept.sort();
    let mut expected = vec![first.grant.clone(), third.grant.clone()];
    expected.sort();
    assert_eq!(kept, expected);

    // Another project still asks.
    let other = ask_from(&env, &workspace, "other", Some("/work/other"));
    let request = requested_from(&mut profile.requests, Some("/work/other")).await;
    profile
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    assert_eq!(code(other.await.unwrap()), ErrorCode::JoinDenied);
    assert!(matches!(
        next(&mut profile.requests).await,
        Event::JoinEnded { .. }
    ));

    // Revoking one of the project's grants ends its approval: both go, and
    // the project asks again.
    profile
        .host
        .browser()
        .revoke_grant(None, &first.grant)
        .await
        .unwrap();
    assert!(refused(&env, &first.token).await);
    assert!(refused(&env, &third.token).await);
    let again = ask_from(&env, &workspace, "fourth", Some("/work/app"));
    let request = requested_from(&mut profile.requests, Some("/work/app")).await;
    profile
        .host
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    assert_eq!(code(again.await.unwrap()), ErrorCode::JoinDenied);
}

#[tokio::test]
async fn a_project_is_bounded_plain_text() {
    let env = start().await;
    let shown = env.shown("Clast Browser").await;
    let mut pairing = env.pair().await;
    for project in ["", "line\nbreak", &"x".repeat(1025)] {
        let refused = pairing
            .request_join_from(&shown.grant.workspace, "agent", Some(project))
            .await;
        assert_eq!(code(refused), ErrorCode::BadRequest, "{project:?}");
    }
}

/// #528: a feature, such as a bug reporter, joins an agent's workspace by
/// the person's approval with a token of its own, even where agents join
/// without asking, and sees the same tabs; revoking it leaves the agent.
#[tokio::test]
async fn a_feature_joins_by_approval_and_shares_the_agents_tabs() {
    let env = start_default().await;
    let mut shown = env.shown("Clast Browser").await;
    let workspace = shown.grant.workspace.clone();
    let mut agent = env.client(&shown.grant.token).await;
    let url = Some("http://fixture.test/a");
    let agents_tab = agent.open_tab(url).await.unwrap();

    let socket = env.socket.clone();
    let asked = workspace.clone();
    let asking = tokio::spawn(async move {
        let mut pairing = Client::pair(&socket).await?;
        pairing.request_feature_join(&asked, "Bug reporter").await
    });
    let request = loop {
        match next(&mut shown.requests).await {
            Event::JoinRequested {
                request,
                name,
                role,
                ..
            } => {
                assert_eq!((name.as_str(), role), ("Bug reporter", JoinRole::Feature));
                break request;
            }
            Event::Joined { .. } => panic!("a feature joined without asking"),
            _ => {}
        }
    };
    // A host that shows every request as an agent's cannot let it in.
    let unnamed = shown.host.browser().answer_join(request, true).await;
    assert_eq!(code(unnamed), ErrorCode::BadRequest);
    shown
        .host
        .browser()
        .allow_join_in(request, None, false, JoinRole::Feature)
        .await
        .unwrap();
    let joined = asking.await.unwrap().unwrap();
    let listed = shown.host.browser().grants(None).await.unwrap();
    let entry = listed.iter().find(|g| g.grant == joined.grant).unwrap();
    assert_eq!(entry.role, JoinRole::Feature);

    let mut feature = env.client(&joined.token).await;
    let role = Role::Feature {
        workspace: workspace.clone(),
    };
    assert_eq!(feature.role(), &role);
    let ids = |tabs: Vec<clast_browser_sdk::TabSummary>| {
        let mut ids: Vec<_> = tabs.into_iter().map(|t| t.tab).collect();
        ids.sort_by(|a, b| a.0.cmp(&b.0));
        ids
    };
    let features_tab = feature.open_tab(url).await.unwrap();
    let seen = ids(feature.list_tabs().await.unwrap());
    assert_eq!(seen, ids(agent.list_tabs().await.unwrap()));
    assert!(seen.contains(&agents_tab) && seen.contains(&features_tab));
    feature.snapshot(&agents_tab).await.unwrap();

    // Its token reaches no other workspace, and none of the agent's or
    // the host's rights.
    // Tab ids count per workspace, so the other one's third tab has an id
    // this workspace never gave out.
    let other = env.workspace().await;
    let mut there = env.client(&other.token).await;
    let elsewhere = "http://fixture.test/b";
    for _ in 0..3 {
        there.open_tab(Some(elsewhere)).await.unwrap();
    }
    let third = there.list_tabs().await.unwrap().pop().unwrap().tab;
    assert!(!seen.contains(&third));
    let listed = feature.list_tabs().await.unwrap();
    assert!(listed.iter().all(|t| t.url != elsewhere));
    assert_eq!(code(feature.snapshot(&third).await), ErrorCode::UnknownTab);
    let signin = feature
        .signin()
        .request_site_signin("example.com", None)
        .await;
    assert_eq!(code(signin), ErrorCode::Forbidden);
    let fill = feature
        .signin()
        .fill_login(&agents_tab, "e1")
        .await
        .unwrap_err();
    assert!(
        fill.to_string()
            .contains("only an agent joined by the person's approval"),
        "refused for its role, before the window's: {fill}"
    );
    let context = clast_browser_sdk::agent_context("bug-reporter");
    assert_eq!(
        code(feature.report_context(context).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(feature.browser().grants(None).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(feature.browser().set_joinable(Some("x")).await),
        ErrorCode::Forbidden
    );
    let refused = Host::connect(&env.socket, &joined.token, "fake", &["open"]).await;
    assert!(refused.is_err(), "a feature never attaches as the host");

    let mut events = env.client(&joined.token).await.subscribe().await.unwrap();
    shown
        .host
        .browser()
        .revoke_grant(None, &joined.grant)
        .await
        .unwrap();
    assert!(feature.list_tabs().await.is_err(), "its connection closed");
    let closed = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
    assert!(
        matches!(closed, Ok(Err(_) | Ok(None))),
        "its event stream closed: {closed:?}"
    );
    let reconnect = Client::connect(&env.socket, &joined.token).await;
    assert_eq!(code(reconnect.map(|_| ())), ErrorCode::Unauthorized);
    agent.list_tabs().await.unwrap();
}

#[tokio::test]
async fn an_app_watches_and_drives_only_its_workspace_until_revoked() {
    for multiplex in [false, true] {
        let log = KeyLog::default();
        let env = start_with(DrivingEngine(log.clone())).await;
        let workspace = env.workspace().await;
        let session = &workspace.workspace;
        let other = env.workspace().await;
        let mut agent = env.client(&workspace.token).await;
        let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
        let mut outsider = env.client(&other.token).await;
        let other_tab = outsider
            .open_tab(Some("http://fixture.test/b"))
            .await
            .unwrap();
        let mut owner = env.client(&env.owner).await;
        let app_role = JoinRole::App;
        let grant = owner
            .browser()
            .issue_grant(session, "Viewer", app_role)
            .await
            .unwrap();
        let listed = owner.browser().grants(Some(session)).await.unwrap();
        assert_eq!((&listed[0].grant, listed[0].role), (&grant.grant, app_role));

        let client = |token: String| {
            let socket = &env.socket;
            async move {
                if multiplex {
                    let client = Client::connect_negotiated(socket, &token).await.unwrap();
                    assert!(client.multiplex().is_some());
                    client
                } else {
                    Client::connect(socket, &token).await.unwrap()
                }
            }
        };
        let mut app = client(grant.token.clone()).await;
        assert_eq!(
            app.role(),
            &Role::App {
                workspace: session.clone()
            }
        );
        assert_eq!(app.list_tabs().await.unwrap()[0].tab, tab);
        assert_eq!(
            code(app.signin().request_site_signin("fixture.test", None).await),
            ErrorCode::Forbidden
        );
        app.browser().clip_frame(session, &tab, "e1").await.unwrap();
        let mut watch = Watch::open(client(grant.token.clone()).await, session, &tab)
            .await
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), watch.next()).await;
        assert!(matches!(frame, Ok(Ok(Some(_)))));

        let click = DriveInput::Click {
            x: 1.0,
            y: 2.0,
            count: 1,
            extend: false,
        };
        let feature = owner
            .browser()
            .issue_grant(session, "Reporter", JoinRole::Feature)
            .await
            .unwrap();
        for (token, target, target_tab) in [
            (&grant.token, &other.workspace, &other_tab),
            (&workspace.token, session, &tab),
            (&feature.token, session, &tab),
        ] {
            let mut denied = client(token.clone()).await;
            assert_eq!(
                code(
                    denied
                        .browser()
                        .drive(target, target_tab, click.clone())
                        .await
                ),
                ErrorCode::Forbidden
            );
            assert_eq!(
                code(denied.browser().drive_end(target, target_tab).await),
                ErrorCode::Forbidden
            );
            assert_eq!(
                code(denied.browser().watched_dialog(target, target_tab).await),
                ErrorCode::Forbidden
            );
            assert_eq!(
                code(denied.browser().clip_frame(target, target_tab, "e1").await),
                ErrorCode::Forbidden
            );
            assert_eq!(
                code(Watch::open(denied, target, target_tab).await.map(drop)),
                ErrorCode::Forbidden
            );
        }

        let owner_click = DriveInput::Click {
            x: 3.0,
            y: 4.0,
            count: 1,
            extend: false,
        };
        owner
            .browser()
            .drive(&other.workspace, &other_tab, owner_click)
            .await
            .unwrap();
        assert_eq!(
            code(app.browser().drive(session, &tab, click.clone()).await),
            ErrorCode::Busy
        );
        owner
            .browser()
            .drive_end(&other.workspace, &other_tab)
            .await
            .unwrap();
        app.browser()
            .drive(session, &tab, click.clone())
            .await
            .unwrap();
        assert!(
            app.browser()
                .watched_dialog(session, &tab)
                .await
                .unwrap()
                .driving
        );
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == "drive_click t1 1,2 1")
        );
        app.browser().drive_end(session, &tab).await.unwrap();
        agent.navigate(&tab, "http://fixture.test/c").await.unwrap();
        app.browser()
            .drive(session, &tab, click.clone())
            .await
            .unwrap();

        let mut events = agent.subscribe().await.unwrap();
        owner
            .browser()
            .revoke_grant(Some(session), &grant.grant)
            .await
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match watch.next().await {
                    Ok(Some(_)) => {}
                    closed => break closed,
                }
            }
        })
        .await;
        assert!(matches!(closed, Ok(Err(_) | Ok(None))));
        assert!(app.list_tabs().await.is_err());
        let reconnect = Client::connect(&env.socket, &grant.token).await;
        assert_eq!(code(reconnect.map(drop)), ErrorCode::Unauthorized);
        loop {
            if matches!(next(&mut events).await, Event::HandedBack { tab: id, disconnected: true } if id == tab.0)
            {
                break;
            }
        }
        env.client(&workspace.token)
            .await
            .navigate(&tab, "http://fixture.test/d")
            .await
            .unwrap();
        env.service.flush_journal().await;
        let (journal, _) = owner
            .automation()
            .journal_show(session, None)
            .await
            .unwrap();
        let drivers: Vec<_> = journal
            .iter()
            .filter(|event| event.op == "drive")
            .map(|event| event.agent.as_ref().unwrap())
            .collect();
        assert_eq!(drivers.len(), 2);
        assert!(drivers.iter().all(|actor| actor.grant == grant.grant
            && actor.name == "Viewer"
            && actor.role == Some(JoinRole::App)));

        let next_grant = owner
            .browser()
            .issue_grant(session, "Next viewer", app_role)
            .await
            .unwrap();
        let mut next_app = client(next_grant.token).await;
        next_app
            .browser()
            .drive(session, &tab, click)
            .await
            .unwrap();
        drop(next_app);
        loop {
            if matches!(next(&mut events).await, Event::HandedBack { tab: id, disconnected: true } if id == tab.0)
            {
                break;
            }
        }
    }
}

#[tokio::test]
async fn automatic_and_remembered_agent_approvals_do_not_admit_an_app() {
    use clast_browser_protocol::{ClientMessage, Op, Outcome, PROTOCOL_VERSION, ServerMessage};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let env = start().await;
    let mut profile = env.profile().await;
    let session = &profile.grant.workspace;
    let project = "/work/app";
    let asking = ask_from(&env, session, "Agent", Some(project));
    let request = requested_from(&mut profile.requests, Some(project)).await;
    profile
        .host
        .browser()
        .allow_join(request, JoinScope::Project)
        .await
        .unwrap();
    asking.await.unwrap().unwrap();
    env.service.set_auto_allow_join(true);

    let headless = env.workspace().await;
    for session in [session, &headless.workspace] {
        let stream = clast_browser_os::local::Stream::connect(&env.socket)
            .await
            .unwrap();
        let mut wire = BufReader::new(stream);
        let messages = [
            ClientMessage::Pair {
                protocol: PROTOCOL_VERSION,
            },
            ClientMessage::Request {
                id: 1,
                action: None,
                op: Op::RequestJoin {
                    workspace: session.clone(),
                    name: "Viewer".into(),
                    project: Some(project.into()),
                    own_space: false,
                    role: JoinRole::App,
                },
            },
        ];
        let mut line = String::new();
        for message in messages {
            let mut request = serde_json::to_vec(&message).unwrap();
            request.push(b'\n');
            wire.write_all(&request).await.unwrap();
            line.clear();
            tokio::time::timeout(Duration::from_secs(5), wire.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
        }
        let refused: ServerMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            refused,
            ServerMessage::Response { result: Outcome::Err(error), .. }
                if error.code == ErrorCode::BadRequest
                    && error.message == "only the owner issues app grants"
        ));
    }
    let mut owner = env.client(&env.owner).await;
    assert!(
        owner
            .browser()
            .grants(Some(&headless.workspace))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(profile.host.browser().grants(None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn only_person_connections_can_change_groups_and_only_the_owner_names_a_session() {
    let env = start().await;
    let workspace = env.workspace().await;
    let session = &workspace.workspace;
    let mut host = env.client(&workspace.host_token).await;
    let mut owner = env.client(&env.owner).await;
    let feature = owner
        .browser()
        .issue_grant(session, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let app = owner
        .browser()
        .issue_grant(session, "Notes", JoinRole::App)
        .await
        .unwrap();
    let mut requests = env
        .client(&workspace.host_token)
        .await
        .subscribe()
        .await
        .unwrap();
    host.browser().set_joinable(Some("Notes")).await.unwrap();
    let asking = ask(&env, session, "Helper");
    let request = requested(&mut requests, "Helper").await;
    host.browser().answer_join(request, true).await.unwrap();
    let paired = asking.await.unwrap().unwrap();
    let mut app = env.client(&app.token).await;
    let mut agent = env.client(&workspace.token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let page = agent.snapshot(&tab).await.unwrap();
    let mut ids = Vec::new();
    for words in ["Make it taller", "Make it wider"] {
        let note = app
            .notes()
            .create_note(&tab, "e1", page.revision, words, false)
            .await
            .unwrap();
        ids.push(note.note);
    }
    app.notes().send_tab_notes(&tab).await.unwrap();
    for token in [&paired.token, &feature.token] {
        let mut reader = env.client(token).await;
        assert_eq!(
            code(reader.notes().link_notes(&ids).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(reader.notes().unlink_note(&ids[0]).await),
            ErrorCode::Forbidden
        );
    }
    assert_eq!(
        code(owner.notes().link_notes(&ids).await),
        ErrorCode::BadRequest
    );
    assert_eq!(
        code(owner.notes().unlink_note(&ids[0]).await),
        ErrorCode::BadRequest
    );
    for person in [&mut host, &mut app] {
        for error in [
            person
                .notes()
                .link_notes_in(session, &ids)
                .await
                .unwrap_err(),
            person
                .notes()
                .unlink_note_in(session, &ids[0])
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.code(), Some(ErrorCode::BadRequest));
            assert!(
                error
                    .to_string()
                    .contains("only the owner token names the session")
            );
        }
    }
    let linked = owner.notes().link_notes_in(session, &ids).await.unwrap();
    assert!(linked.iter().all(|note| note.unreached));
    let unlinked = app.notes().unlink_note(&ids[0]).await.unwrap();
    assert!(
        unlinked
            .iter()
            .all(|note| note.unreached && note.group.is_none())
    );
}

/// #352: the person writes notes through the app's grant.
#[tokio::test]
async fn an_apps_drafts_stay_private_from_the_agent_until_sent() {
    let env = start_default().await;
    let workspace = env.workspace().await;
    let mut agent = env.client(&workspace.token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let revision = agent.snapshot(&tab).await.unwrap().revision;
    let mut owner = env.client(&env.owner).await;
    let grant = owner
        .browser()
        .issue_grant(&workspace.workspace, "Notes", JoinRole::App)
        .await
        .unwrap();
    let mut app = env.client(&grant.token).await;
    let draft = app
        .notes()
        .create_note(&tab, "e1", revision, "make it blue", false)
        .await
        .unwrap();
    let feature = owner
        .browser()
        .issue_grant(&workspace.workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let mut feature = env.client(&feature.token).await;
    for other in [&mut agent, &mut feature] {
        assert_eq!(other.notes().list_notes(true).await.unwrap(), []);
        assert_eq!(other.notes().send_notes().await.unwrap(), []);
        assert_eq!(other.notes().send_tab_notes(&tab).await.unwrap(), []);
        // The draft's id answers like one that never was.
        let mut refusals = Vec::new();
        for id in [draft.note.as_str(), "n999"] {
            let refused = [
                code(other.notes().edit_note(id, 1, "mine").await),
                code(other.notes().reply_note(id, 1, "mine").await),
                code(other.notes().follow_up_note(id, "mine").await),
                code(other.notes().acknowledge_note(id).await),
                code(other.notes().acknowledge_note_at(id, 1).await),
                code(other.notes().answer_note(id, "mine").await),
                code(other.notes().answer_note_at(id, 1, "mine").await),
                code(other.notes().resolve_note(id).await),
                code(other.notes().reopen_note(id).await),
                code(other.notes().note_image(id, NoteImage::Pinned).await),
                code(other.notes().note_round_image(id, 1).await),
            ];
            refusals.push(refused);
        }
        assert_eq!(refusals[0], refusals[1]);
        // This engine has no captures to answer with, for any note.
        let known = refusals[0].iter().filter(|c| **c != ErrorCode::Unsupported);
        assert!(known.clone().count() == 9 && known.clone().all(|c| *c == ErrorCode::UnknownNote));
    }
    let edited = app.notes().edit_note(&draft.note, 1, "make it red").await;
    assert_eq!(edited.unwrap().text, "make it red");
    // It outlives the grant: the person's next app connection has it.
    owner
        .browser()
        .revoke_grant(Some(&workspace.workspace), &grant.grant)
        .await
        .unwrap();
    let grant = owner
        .browser()
        .issue_grant(&workspace.workspace, "Notes", JoinRole::App)
        .await
        .unwrap();
    let mut app = env.client(&grant.token).await;
    assert_eq!(app.notes().list_notes(true).await.unwrap().len(), 1);
    app.notes().send_tab_notes(&tab).await.unwrap();
    let sent = agent.notes().list_notes(false).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "make it red");
}

/// #528: where no window would answer a request, such as on a server, the
/// owner lets a feature in by naming it, and revokes it the same way.
#[tokio::test]
async fn the_owner_lets_a_feature_into_a_workspace_no_window_shows() {
    let env = start_default().await;
    let headless = env.workspace().await;
    let session = headless.workspace.clone();
    let mut agent = env.client(&headless.token).await;
    let agents_tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let mut owner = env.client(&env.owner).await;

    // Only a feature, named as one, and only in a workspace that exists.
    let as_agent = owner.browser().issue_grant(&session, "x", JoinRole::Agent);
    assert_eq!(code(as_agent.await), ErrorCode::BadRequest);
    let nowhere = owner.browser().issue_grant("w999", "x", JoinRole::Feature);
    assert_eq!(code(nowhere.await), ErrorCode::UnknownSession);
    // A window shows this one: the person approves there.
    let shown = env.shown("Clast Browser").await;
    let windowed = owner
        .browser()
        .issue_grant(&shown.grant.workspace, "x", JoinRole::Feature);
    assert_eq!(code(windowed.await), ErrorCode::Forbidden);

    let joined = owner
        .browser()
        .issue_grant(&session, "Bug reporter", JoinRole::Feature)
        .await
        .unwrap();
    assert_eq!(joined.workspace, session);
    let listed = owner.browser().grants(Some(&session)).await.unwrap();
    let entry = listed.iter().find(|g| g.grant == joined.grant).unwrap();
    assert_eq!(
        (entry.name.as_str(), entry.role),
        ("Bug reporter", JoinRole::Feature)
    );

    let mut feature = env.client(&joined.token).await;
    let role = Role::Feature {
        workspace: session.clone(),
    };
    assert_eq!(feature.role(), &role);
    let tabs = feature.list_tabs().await.unwrap();
    assert!(tabs.iter().any(|t| t.tab == agents_tab));
    feature.snapshot(&agents_tab).await.unwrap();

    // No workspace token names a session's grants, the feature's included.
    for token in [&headless.token, &headless.host_token, &joined.token] {
        let mut client = env.client(token).await;
        let issued = client
            .browser()
            .issue_grant(&session, "x", JoinRole::Feature);
        assert_eq!(code(issued.await), ErrorCode::Forbidden);
        let mut client = env.client(token).await;
        assert_eq!(
            code(client.browser().grants(Some(&session)).await),
            ErrorCode::Forbidden
        );
    }
    // The owner names the session; a host's call without one is refused.
    assert_eq!(
        code(owner.browser().revoke_grant(None, &joined.grant).await),
        ErrorCode::BadRequest
    );

    let mut events = env.client(&joined.token).await.subscribe().await.unwrap();
    owner
        .browser()
        .revoke_grant(Some(&session), &joined.grant)
        .await
        .unwrap();
    assert!(feature.list_tabs().await.is_err(), "its connection closed");
    let closed = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
    assert!(
        matches!(closed, Ok(Err(_) | Ok(None))),
        "its event stream closed: {closed:?}"
    );
    let reconnect = Client::connect(&env.socket, &joined.token).await;
    assert_eq!(code(reconnect.map(|_| ())), ErrorCode::Unauthorized);
    assert!(
        owner
            .browser()
            .grants(Some(&session))
            .await
            .unwrap()
            .is_empty()
    );
    agent.list_tabs().await.unwrap();
}

#[tokio::test]
async fn overlay_layers_belong_to_feature_and_app_grants_until_disconnect_or_revocation() {
    let log = KeyLog::default();
    let env = start_with(LoggingEngine(log.clone())).await;
    let workspace = env.workspace().await;
    let mut agent = env.client(&workspace.token).await;
    let mut host = env.client(&workspace.host_token).await;
    let mut owner = env.client(&env.owner).await;
    let tab = agent.open_tab(None).await.unwrap();
    let revision = agent.snapshot(&tab).await.unwrap().revision;
    let items = [OverlayItem {
        r#ref: "e1".into(),
        badge: Some("Review".into()),
        outline: true,
    }];
    for denied in [&mut agent, &mut host, &mut owner] {
        assert_eq!(
            code(denied.overlay().set(&tab, revision, &items).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(denied.overlay().clear(&tab).await),
            ErrorCode::Forbidden
        );
    }
    let feature = owner
        .browser()
        .issue_grant(&workspace.workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let app = owner
        .browser()
        .issue_grant(&workspace.workspace, "App", JoinRole::App)
        .await
        .unwrap();
    let mut first = env.client(&feature.token).await;
    let mut second = env.client(&feature.token).await;
    let mut app_client = env.client(&app.token).await;
    assert_eq!(
        first
            .overlay()
            .set(&tab, revision, &items)
            .await
            .unwrap()
            .drawn,
        ["e1"]
    );
    assert_eq!(
        app_client
            .overlay()
            .set(&tab, revision, &items)
            .await
            .unwrap()
            .drawn,
        ["e1"]
    );
    let (feature_layer, app_layer) = {
        let log = log.lock().unwrap();
        let set_layers: Vec<_> = log
            .iter()
            .filter_map(|line| line.strip_prefix("set_overlay t1 "))
            .collect();
        assert_eq!(set_layers.len(), 2);
        (set_layers[0].to_owned(), set_layers[1].to_owned())
    };
    assert_ne!(feature_layer, app_layer);
    let clears = |grant: &str| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|line| **line == format!("clear_overlay t1 {grant}"))
            .count()
    };
    drop(first);
    let wait_for_clear = |grant: String| async move {
        loop {
            if clears(&grant) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            wait_for_clear(feature_layer.clone())
        )
        .await
        .is_err()
    );
    assert_eq!(
        second
            .overlay()
            .set(&tab, revision, &items)
            .await
            .unwrap()
            .drawn,
        ["e1"]
    );
    drop(second);
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_clear(feature_layer.clone()),
    )
    .await
    .unwrap();
    assert_eq!(clears(&feature_layer), 1);
    assert_eq!(clears(&app_layer), 0);

    owner
        .browser()
        .revoke_grant(Some(&workspace.workspace), &app.grant)
        .await
        .unwrap();
    assert_eq!(clears(&app_layer), 1);
    assert!(app_client.list_tabs().await.is_err());
    assert_eq!(agent.list_tabs().await.unwrap()[0].tab, tab);

    let _requests = env
        .client(&workspace.host_token)
        .await
        .subscribe()
        .await
        .unwrap();
    host.browser()
        .set_joinable(Some("Fixture workspace"))
        .await
        .unwrap();
    let joined = env
        .pair()
        .await
        .request_join(&workspace.workspace, "Agent")
        .await
        .unwrap();
    let mut paired = env.client(&joined.token).await;
    assert_eq!(paired.list_tabs().await.unwrap()[0].tab, tab);
    assert_eq!(
        code(paired.overlay().set(&tab, revision, &items).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(paired.overlay().clear(&tab).await),
        ErrorCode::Forbidden
    );
}

#[tokio::test]
async fn overlay_rejects_foreign_tabs_stale_revisions_and_large_sets() {
    let log = KeyLog::default();
    let env = start_with(LoggingEngine(log.clone())).await;
    let workspace = env.workspace().await;
    let other = env.workspace().await;
    let mut agent = env.client(&workspace.token).await;
    let mut outside = env.client(&other.token).await;
    let tab = agent.open_tab(None).await.unwrap();
    let revision = agent.snapshot(&tab).await.unwrap().revision;
    // Tab addresses are workspace-local. Use a second tab that exists only outside.
    outside.open_tab(None).await.unwrap();
    let foreign = outside.open_tab(None).await.unwrap();
    let foreign_revision = outside.snapshot(&foreign).await.unwrap().revision;
    assert_ne!(foreign, tab);

    let mut owner = env.client(&env.owner).await;
    let grant = owner
        .browser()
        .issue_grant(&workspace.workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let mut feature = env.client(&grant.token).await;
    let item = OverlayItem {
        r#ref: "e1".into(),
        badge: None,
        outline: true,
    };
    let items = std::slice::from_ref(&item);
    assert_eq!(
        code(
            feature
                .overlay()
                .set(&foreign, foreign_revision, items)
                .await
        ),
        ErrorCode::UnknownTab
    );
    assert_eq!(
        code(feature.overlay().clear(&foreign).await),
        ErrorCode::UnknownTab
    );
    let oversized = vec![item.clone(); clast_browser_protocol::MAX_OVERLAY_ITEMS + 1];
    assert_eq!(
        code(feature.overlay().set(&tab, revision, &oversized).await),
        ErrorCode::BadRequest
    );
    assert!(
        log.lock().unwrap().is_empty(),
        "none of the refused overlays reached an engine"
    );

    agent
        .navigate(&tab, "https://fixture.test/new")
        .await
        .unwrap();
    assert_eq!(
        code(feature.overlay().set(&tab, revision, items).await),
        ErrorCode::StaleRevision
    );
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn overlay_revocation_clears_after_an_in_flight_set_without_blocking_another_grant() {
    let log = KeyLog::default();
    let gate = OverlayGate::default();
    let env = start_with(SlowOverlayEngine(log.clone(), gate.clone())).await;
    let workspace = env.workspace().await;
    let mut agent = env.client(&workspace.token).await;
    let slow = agent.open_tab(Some("fake:slow-overlay")).await.unwrap();
    let revision = agent.snapshot(&slow).await.unwrap().revision;
    let normal = agent.open_tab(None).await.unwrap();
    let normal_revision = agent.snapshot(&normal).await.unwrap().revision;
    let mut owner = env.client(&env.owner).await;
    let first = owner
        .browser()
        .issue_grant(&workspace.workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let second = owner
        .browser()
        .issue_grant(&workspace.workspace, "Reviewer", JoinRole::Feature)
        .await
        .unwrap();
    let mut feature = env.client(&first.token).await;
    let mut watch = env.client(&first.token).await.subscribe().await.unwrap();
    let mut other = env.client(&second.token).await;
    let item = OverlayItem {
        r#ref: "e1".into(),
        badge: None,
        outline: true,
    };
    let slow_item = item.clone();
    let set =
        tokio::spawn(async move { feature.overlay().set(&slow, revision, &[slow_item]).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered())
        .await
        .unwrap();
    let revoke = tokio::spawn(async move {
        owner
            .browser()
            .revoke_grant(Some(&workspace.workspace), &first.grant)
            .await
    });
    let closed = tokio::time::timeout(Duration::from_secs(5), watch.next()).await;
    assert!(matches!(closed, Ok(Ok(None) | Err(_))));
    let placed = tokio::time::timeout(
        Duration::from_secs(2),
        other.overlay().set(&normal, normal_revision, &[item]),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(placed.drawn, ["e1"]);
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|entry| entry.starts_with("clear_overlay t1 "))
    );
    gate.resume();
    tokio::time::timeout(Duration::from_secs(5), revoke)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(set.await.unwrap().is_err());
    let log = log.lock().unwrap();
    let first: Vec<_> = log.iter().filter(|entry| entry.contains(" t1 ")).collect();
    assert_eq!(first.len(), 2);
    let layer = first[0].strip_prefix("set_overlay t1 ").unwrap();
    assert_eq!(first[1].strip_prefix("clear_overlay t1 "), Some(layer));
}

#[tokio::test]
async fn a_closed_driven_tab_does_not_keep_other_apps_busy() {
    let env = start_with(DrivingEngine(KeyLog::default())).await;
    let mut owner = env.client(&env.owner).await;
    let mut apps = Vec::new();
    for _ in 0..2 {
        let workspace = env.workspace().await;
        let tab = env
            .client(&workspace.token)
            .await
            .open_tab(Some("http://fixture.test/a"))
            .await
            .unwrap();
        let grant = owner
            .browser()
            .issue_grant(&workspace.workspace, "Viewer", JoinRole::App)
            .await
            .unwrap();
        let app = Client::connect(&env.socket, &grant.token).await.unwrap();
        apps.push((app, workspace.workspace, tab));
    }
    let click = DriveInput::Click {
        x: 1.0,
        y: 2.0,
        count: 1,
        extend: false,
    };
    let (first, first_session, first_tab) = &mut apps[0];
    first
        .browser()
        .drive(first_session, first_tab, click.clone())
        .await
        .unwrap();
    first.close_tab(first_tab).await.unwrap();
    let (second, second_session, second_tab) = &mut apps[1];
    second
        .browser()
        .drive(second_session, second_tab, click)
        .await
        .unwrap();
}

#[tokio::test]
async fn only_the_current_share_code_can_be_claimed_once() {
    let env = start().await;
    let (grant, mut host, _calls, _send, tab) = hosted_tab(&env).await;
    let old = host.browser().share_tab(&tab).await.unwrap();
    let current = host.browser().share_tab(&tab).await.unwrap();
    assert!(current.code.len() >= 32 && current.code.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(!format!("{current:?}").contains(&current.code));
    let remaining = std::time::UNIX_EPOCH + Duration::from_millis(current.expires_at);
    let remaining = remaining
        .duration_since(std::time::SystemTime::now())
        .unwrap();
    assert!((Duration::from_secs(590)..=Duration::from_secs(600)).contains(&remaining));

    let replaced = Client::claim_tab(&env.socket, &old.code).await;
    assert_eq!(replaced.err().unwrap().code(), Some(ErrorCode::InvalidCode));

    let claims = tokio::join!(
        Client::claim_tab(&env.socket, &current.code),
        Client::claim_tab(&env.socket, &current.code),
    );
    let mut claimed = match claims {
        (Ok(claimed), Err(error)) | (Err(error), Ok(claimed)) => {
            assert_eq!(error.code(), Some(ErrorCode::InvalidCode));
            claimed
        }
        _ => panic!("exactly one concurrent claim must succeed"),
    };
    assert_eq!(
        claimed.role(),
        &Role::Tab {
            workspace: grant.workspace,
            tab: tab.0.clone(),
        }
    );
    let tabs = claimed.list_tabs().await.unwrap();
    assert_eq!(tabs.iter().map(|t| &t.tab).collect::<Vec<_>>(), [&tab]);
    let reused = Client::claim_tab(&env.socket, &current.code).await;
    assert_eq!(reused.err().unwrap().code(), Some(ErrorCode::InvalidCode));
    assert_eq!(
        code(claimed.browser().stop_sharing(&tab).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        code(claimed.browser().share_tab(&tab).await),
        ErrorCode::Forbidden
    );
}

async fn hosted_tab(env: &Env) -> (WorkspaceGrant, Client, HostCalls, HostSender, Tab) {
    let grant = env
        .client(&env.owner)
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let (calls, send) = Host::connect(
        &env.socket,
        &grant.host_token,
        "webkit",
        &[
            "open",
            "navigate",
            "snapshot",
            "input",
            "takeover",
            "grant_ended",
        ],
    )
    .await
    .unwrap();
    assert!(calls.ends_grants());
    let host = env.client(&grant.host_token).await;
    let mut events = env.client(&grant.token).await.subscribe().await.unwrap();
    let tab = Tab("fixture-shared".into());
    send.event(&tab.0, HostEvent::Opened { opener: None })
        .await
        .unwrap();
    assert!(matches!(next(&mut events).await, Event::TabOpened { tab: id, .. } if id == tab.0));
    (grant, host, calls, send, tab)
}

/// #565: the window marks a shared tab with its agent from the claim, and
/// takes the mark off when the person stops sharing.
#[tokio::test]
async fn a_shared_tab_shows_its_agent_until_sharing_stops() {
    let env = start().await;
    let (grant, mut host, _calls, _send, tab) = hosted_tab(&env).await;
    let mut window = env
        .client(&grant.host_token)
        .await
        .subscribe()
        .await
        .unwrap();
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let _agent = Client::claim_tab(&env.socket, &shared.code).await.unwrap();
    let grants = host.browser().grants(None).await.unwrap();
    let claimed = grants
        .iter()
        .find(|entry| entry.tab.as_deref() == Some(tab.0.as_str()))
        .expect("the tab grant is listed");
    assert_eq!(
        marked(&mut window).await,
        (tab.0.clone(), Some(claimed.grant.clone()))
    );
    host.browser().stop_sharing(&tab).await.unwrap();
    assert_eq!(marked(&mut window).await, (tab.0.clone(), None));
}

/// A window reads from the mark that the tab grant's agent works in a tab the
/// shared one opened (#567).
#[tokio::test]
async fn a_tab_the_shared_one_opened_shows_the_agent_once_it_acts_there() {
    let env = start().await;
    let (grant, mut host, mut calls, send, tab) = hosted_tab(&env).await;
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let mut agent = Client::claim_tab(&env.socket, &shared.code).await.unwrap();
    let mut window = env
        .client(&grant.host_token)
        .await
        .subscribe()
        .await
        .unwrap();
    let child = Tab("fixture-child".into());
    let opened = HostEvent::Opened {
        opener: Some(tab.0.clone()),
    };
    send.event(&child.0, opened).await.unwrap();
    let going = child.clone();
    let running = tokio::spawn(async move {
        agent.navigate(&going, "http://fixture.test/next").await?;
        Ok::<_, clast_browser_sdk::Error>(agent)
    });
    let call = calls.next_call().await.unwrap().unwrap();
    assert!(matches!(call.call, HostOp::Navigate { .. }));
    send.reply(call.id, 1, Ok(HostResult::Done)).await.unwrap();
    let _agent = running.await.unwrap().unwrap();
    let grants = host.browser().grants(None).await.unwrap();
    assert_eq!(
        marked(&mut window).await,
        (child.0.clone(), Some(grants[0].grant.clone()))
    );
}

/// #603: the app that hosts the tabs can tell whose pointer it draws, and
/// hears when that agent's grant ends, also for a tab the agent's mark never
/// reached.
#[tokio::test]
async fn a_host_call_names_its_grant_until_the_host_hears_that_it_ended() {
    let env = start().await;
    let (grant, mut host, mut calls, send, tab) = hosted_tab(&env).await;
    let person = env.client(&grant.host_token).await;
    let mut window = person.subscribe().await.unwrap();
    let mut other = env.client(&grant.token).await;
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let mut agent = Client::claim_tab(&env.socket, &shared.code).await.unwrap();
    let id = host.browser().grants(None).await.unwrap()[0].grant.clone();
    let child = Tab("fixture-child".into());
    let opened = HostEvent::Opened {
        opener: Some(tab.0.clone()),
    };
    send.event(&child.0, opened).await.unwrap();
    while !matches!(next(&mut window).await, Event::TabOpened { tab, .. } if tab == child.0) {}

    let going = child.clone();
    let running = tokio::spawn(async move { agent.navigate(&going, "http://a.test/").await });
    let call = calls.next_call().await.unwrap().unwrap();
    assert_eq!((call.tab, call.grant), (child.0.clone(), Some(id.clone())));
    // The call never ends, so the tab has no mark.
    let listed = host.list_tabs().await.unwrap();
    let listed = listed.iter().find(|entry| entry.tab == child).unwrap();
    assert_eq!(listed.agent, None);
    host.browser().stop_sharing(&tab).await.unwrap();
    assert!(running.await.unwrap().is_err());
    let ended = async |calls: &mut HostCalls, grant: String| {
        let ended = HostOp::GrantEnded { grant };
        tokio::time::timeout(Duration::from_secs(10), async {
            while calls.next_call().await.unwrap().unwrap().call != ended {}
        })
        .await
        .expect("the host hears that the grant ended");
    };
    ended(&mut calls, id).await;

    let going = tab.clone();
    let running = tokio::spawn(async move { other.navigate(&going, "http://b.test/").await });
    let call = calls.next_call().await.unwrap().unwrap();
    assert!(matches!(call.call, HostOp::Navigate { .. }));
    assert_eq!(call.grant, None, "a workspace token is no grant");
    send.reply(call.id, 1, Ok(HostResult::Done)).await.unwrap();
    running.await.unwrap().unwrap();

    // A feature marks no tab, but the host draws its pointer all the same.
    let mut owner = env.client(&env.owner).await;
    let issued = owner
        .browser()
        .issue_grant(&grant.workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let mut feature = env.client(&issued.token).await;
    let running = tokio::spawn(async move { feature.navigate(&tab, "http://c.test/").await });
    let call = calls.next_call().await.unwrap().unwrap();
    assert_eq!(call.grant.as_ref(), Some(&issued.grant));
    send.reply(call.id, 1, Ok(HostResult::Done)).await.unwrap();
    running.await.unwrap().unwrap();
    let revoked = host.browser().revoke_grant(None, &issued.grant).await;
    revoked.unwrap();
    ended(&mut calls, issued.grant).await;
}

/// #782: a tab lists every agent that has it from a code, whoever acted last,
/// and only to the person.
#[tokio::test]
async fn a_tab_lists_each_agent_that_has_it_from_a_code() {
    let env = start().await;
    let (grant, mut host, _calls, send, tab) = hosted_tab(&env).await;
    let window = env.client(&grant.host_token).await;
    let mut window = window.subscribe().await.unwrap();
    let opens = env.client(&grant.host_token).await;
    let mut opens = opens.subscribe().await.unwrap();
    let mut claim = async |host: &mut Client, tab: &Tab| {
        let share = host.browser().share_tab(tab).await.unwrap();
        let agent = Client::claim_tab(&env.socket, &share.code).await.unwrap();
        while next(&mut window).await != Event::SharesChanged {}
        agent
    };
    let mut first = claim(&mut host, &tab).await;
    let child = Tab("fixture-child".into());
    let opened = HostEvent::Opened {
        opener: Some(tab.0.clone()),
    };
    send.event(&child.0, opened).await.unwrap();
    while !matches!(next(&mut opens).await, Event::TabOpened { tab, .. } if tab == child.0) {}
    let _second = claim(&mut host, &child).await;

    let grants = host.browser().grants(None).await.unwrap();
    let of = |tab: &Tab| {
        let grant = grants.iter().find(|g| g.tab.as_ref() == Some(&tab.0));
        grant.unwrap().grant.clone()
    };
    let (one, two) = (of(&tab), of(&child));
    let listed = shared_with(&mut host).await;
    assert_eq!(listed[&tab.0], std::slice::from_ref(&one));
    assert_eq!(listed[&child.0], [one, two.clone()]);
    let told = shared_with(&mut first).await;
    assert!(told.len() == 2 && told.values().all(Vec::is_empty));

    host.browser().stop_sharing(&tab).await.unwrap();
    let listed = shared_with(&mut host).await;
    assert_eq!(listed[&tab.0], [""; 0]);
    assert_eq!(listed[&child.0], [two]);
}

/// The grants each tab is shared with, by its id.
async fn shared_with(client: &mut Client) -> std::collections::HashMap<String, Vec<String>> {
    let tabs = client.list_tabs().await.unwrap().into_iter();
    tabs.map(|tab| {
        let grants = tab.shared_with.into_iter().map(|agent| agent.grant);
        (tab.tab.0, grants.collect())
    })
    .collect()
}

/// A refused claim on another tab tells nothing of it, not even its
/// incarnation.
#[tokio::test]
async fn a_refused_note_claim_names_nothing_of_the_other_tab() {
    use clast_browser_protocol::{ClientMessage, Op, Outcome, PROTOCOL_VERSION, ServerMessage};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let env = start().await;
    let (grant, mut host, _calls, send, tab) = hosted_tab(&env).await;
    let mut events = env.client(&grant.token).await.subscribe().await.unwrap();
    let opened = HostEvent::Opened { opener: None };
    send.event("fixture-other", opened).await.unwrap();
    assert!(matches!(next(&mut events).await, Event::TabOpened { .. }));
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let token = claim_token(&env, &shared.code).await;

    let socket = clast_browser_os::local::Stream::connect(&env.socket)
        .await
        .unwrap();
    let (read, mut write) = socket.into_split();
    let mut lines = BufReader::new(read).lines();
    let request = |id, op| ClientMessage::Request {
        id,
        action: None,
        op,
    };
    let claim = Op::NoteClaim {
        tab: "fixture-other".into(),
    };
    let holder = "Fixture".into();
    for message in [
        ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            token,
        },
        request(1, Op::NoteClaims { holder }),
        request(2, claim),
    ] {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        write.write_all(&line).await.unwrap();
    }
    let refused = loop {
        let line = lines.next_line().await.unwrap().unwrap();
        if let ServerMessage::Response {
            id: 2,
            result,
            identity,
            close_reason,
            ..
        } = serde_json::from_str(&line).unwrap()
        {
            break (result, identity, close_reason);
        }
    };
    assert!(
        matches!(&refused, (Outcome::Err(e), None, None) if e.code == ErrorCode::Forbidden),
        "{refused:?}"
    );
}

#[tokio::test]
async fn page_script_is_forbidden_to_a_shared_tab_grant() {
    let env = start().await;
    let (_, mut host, _calls, _send, tab) = hosted_tab(&env).await;
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let mut agent = Client::claim_tab(&env.socket, &shared.code).await.unwrap();
    let error = agent
        .automation()
        .run_page_script(&tab, "document.title = 'changed'", None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Forbidden));
}

#[tokio::test]
async fn an_expired_tab_share_code_is_invalid() {
    let env = start().await;
    let (_, mut host, _calls, _send, tab) = hosted_tab(&env).await;
    env.service.set_share_code_ttl(Duration::ZERO);
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let expired = Client::claim_tab(&env.socket, &shared.code).await;
    assert_eq!(expired.err().unwrap().code(), Some(ErrorCode::InvalidCode));
}

/// Keep the token to check reconnects and both protocol versions.
async fn claim_token(env: &Env, code: &str) -> String {
    use clast_browser_protocol::{
        ClientMessage, Op, Outcome, PROTOCOL_VERSION, Reply, ServerMessage,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let socket = clast_browser_os::local::Stream::connect(&env.socket)
        .await
        .unwrap();
    let (read, mut write) = socket.into_split();
    let mut read = BufReader::new(read);
    let hello = ClientMessage::Pair {
        protocol: PROTOCOL_VERSION,
    };
    let claim = ClientMessage::Request {
        id: 1,
        action: None,
        op: Op::ClaimTab {
            code: clast_browser_protocol::SecretValue(code.to_owned()),
        },
    };
    for msg in [hello, claim] {
        let mut line = serde_json::to_vec(&msg).unwrap();
        line.push(b'\n');
        write.write_all(&line).await.unwrap();
    }
    let mut line = String::new();
    read.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<ServerMessage>(&line).unwrap(),
        ServerMessage::Welcome {
            role: Role::Pairing
        }
    ));
    line.clear();
    read.read_line(&mut line).await.unwrap();
    match serde_json::from_str::<ServerMessage>(&line).unwrap() {
        ServerMessage::Response {
            id: 1,
            result: Outcome::Ok(Reply::Joined { token, .. }),
            ..
        } => token,
        _ => panic!("expected a tab grant"),
    }
}

#[tokio::test]
async fn a_tab_grant_only_lists_reads_acts_on_and_streams_its_tab_tree() {
    for multiplex in [false, true] {
        let env = start().await;
        let (grant, mut host, _calls, send, tab) = hosted_tab(&env).await;
        let other = Tab("fixture-other".into());
        let older_child = Tab("fixture-older-child".into());
        let older_branch = Tab("fixture-older-branch".into());
        let before_claim = Tab("fixture-before-claim".into());
        let child = Tab("fixture-child".into());
        let grandchild = Tab("fixture-grandchild".into());
        let mut everyone = env.client(&grant.token).await.subscribe().await.unwrap();
        send.event(&other.0, HostEvent::Opened { opener: None })
            .await
            .unwrap();
        assert!(
            matches!(next(&mut everyone).await, Event::TabOpened { tab, .. } if tab == other.0)
        );
        send.event(
            &older_child.0,
            HostEvent::Opened {
                opener: Some(tab.0.clone()),
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(next(&mut everyone).await, Event::TabOpened { tab, .. } if tab == older_child.0)
        );
        let shared = host.browser().share_tab(&tab).await.unwrap();
        send.event(
            &before_claim.0,
            HostEvent::Opened {
                opener: Some(tab.0.clone()),
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(next(&mut everyone).await, Event::TabOpened { tab, .. } if tab == before_claim.0)
        );
        let token = claim_token(&env, &shared.code).await;
        let connect = || async {
            if multiplex {
                let client = Client::connect_negotiated(&env.socket, &token)
                    .await
                    .unwrap();
                assert!(client.multiplex().is_some());
                client
            } else {
                env.client(&token).await
            }
        };
        let mut agent = connect().await;
        let mut events = connect().await.subscribe().await.unwrap();
        assert_eq!(
            agent
                .list_tabs()
                .await
                .unwrap()
                .into_iter()
                .map(|t| t.tab)
                .collect::<Vec<_>>(),
            [tab.clone(), before_claim.clone()]
        );
        assert_eq!(
            code(agent.tab_info(&older_child).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(
                agent
                    .navigate(&older_child, "http://fixture.test/private")
                    .await
            ),
            ErrorCode::Forbidden
        );
        assert_eq!(code(agent.tab_info(&other).await), ErrorCode::Forbidden);
        assert_eq!(code(agent.snapshot(&other).await), ErrorCode::Forbidden);
        assert_eq!(code(agent.click(&other, "e1").await), ErrorCode::Forbidden);
        assert_eq!(
            code(agent.fill(&other, "e1", "x").await),
            ErrorCode::Forbidden
        );
        let element = Target::Ref("e1".into());
        assert_eq!(
            code(agent.inspect().element(&other, element, None, None).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(agent.inspect().accessibility(&other).await),
            ErrorCode::Forbidden
        );
        // Allowed on the shared tab, and this engine has no such check.
        assert_eq!(
            code(agent.inspect().accessibility(&tab).await),
            ErrorCode::Unsupported
        );
        assert_eq!(
            code(agent.navigate(&other, "http://fixture.test/private").await),
            ErrorCode::Forbidden
        );
        assert_eq!(code(agent.open_tab(None).await), ErrorCode::Forbidden);
        assert_eq!(
            code(agent.browser().grants(None).await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(agent.signin().fill_login(&tab, "fixture-ref").await),
            ErrorCode::Forbidden
        );
        assert_eq!(
            code(agent.automation().receipt("fixture-action").await),
            ErrorCode::Forbidden
        );
        let mut claims = clast_browser_sdk::NoteClaims::open(connect().await, "Fixture")
            .await
            .unwrap();
        assert_eq!(code(claims.claim(&other).await), ErrorCode::Forbidden);
        claims.claim(&tab).await.unwrap();
        drop(claims);
        agent.set_action("fixture-action");
        assert_eq!(
            code(agent.navigate(&tab, "http://fixture.test/action").await),
            ErrorCode::Forbidden
        );
        send.event(
            &other.0,
            HostEvent::Title {
                url: "http://fixture.test/private".into(),
                title: "Other tab".into(),
            },
        )
        .await
        .unwrap();
        send.event(
            &older_child.0,
            HostEvent::Title {
                url: "http://fixture.test/older".into(),
                title: "Older child".into(),
            },
        )
        .await
        .unwrap();
        send.event(
            &older_branch.0,
            HostEvent::Opened {
                opener: Some(older_child.0.clone()),
            },
        )
        .await
        .unwrap();
        send.event(
            &child.0,
            HostEvent::Opened {
                opener: Some(tab.0.clone()),
            },
        )
        .await
        .unwrap();
        send.event(
            &grandchild.0,
            HostEvent::Opened {
                opener: Some(child.0.clone()),
            },
        )
        .await
        .unwrap();
        send.event(&child.0, HostEvent::Closed).await.unwrap();
        assert!(matches!(next(&mut events).await, Event::TabOpened { tab, .. } if tab == child.0));
        assert!(
            matches!(next(&mut events).await, Event::TabOpened { tab, .. } if tab == grandchild.0)
        );
        assert!(matches!(next(&mut events).await, Event::TabClosed { tab } if tab == child.0));
        assert_eq!(
            agent
                .list_tabs()
                .await
                .unwrap()
                .into_iter()
                .map(|t| t.tab)
                .collect::<Vec<_>>(),
            [tab.clone(), before_claim, grandchild.clone()]
        );
        assert_eq!(
            code(agent.tab_info(&older_branch).await),
            ErrorCode::Forbidden
        );
        agent.tab_info(&grandchild).await.unwrap();
        send.event(&tab.0, HostEvent::Closed).await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), events.next()).await,
            Ok(Err(_) | Ok(None))
        ));
        assert_eq!(
            code(Client::connect(&env.socket, &token).await.map(drop)),
            ErrorCode::Unauthorized
        );
    }
}

#[tokio::test]
async fn takeover_and_stop_sharing_apply_to_a_running_tab_agent() {
    let env = start().await;
    let (grant, mut host, mut calls, send, tab) = hosted_tab(&env).await;
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let token = claim_token(&env, &shared.code).await;
    let mut agent = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let entries = host.browser().grants(None).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].role, JoinRole::Tab);
    assert_eq!(entries[0].tab.as_deref(), Some(tab.0.as_str()));
    let grant_id = &entries[0].grant;

    host.browser().take_over(&tab).await.unwrap();
    assert!(matches!(next(&mut events).await, Event::TakenOver { .. }));
    assert_eq!(
        code(agent.navigate(&tab, "http://fixture.test/paused").await),
        ErrorCode::UnderHumanControl
    );
    host.browser().hand_back(&tab).await.unwrap();
    assert!(matches!(next(&mut events).await, Event::HandedBack { .. }));

    let go = |mut agent: Client, tab: Tab| {
        tokio::spawn(async move {
            agent.navigate(&tab, "http://fixture.test/next").await?;
            Ok::<_, clast_browser_sdk::Error>(agent)
        })
    };
    let running = go(agent, tab.clone());
    let call = tokio::time::timeout(Duration::from_secs(5), calls.next_call())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(call.call, HostOp::Navigate { .. }));
    send.reply(call.id, 1, Ok(HostResult::Done)).await.unwrap();
    let agent = running.await.unwrap().unwrap();
    env.service.flush_journal().await;
    let (journal, _) = env
        .client(&env.owner)
        .await
        .automation()
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    assert!(journal.iter().any(|entry| {
        entry.op == "navigate"
            && entry
                .agent
                .as_ref()
                .is_some_and(|actor| actor.role == Some(JoinRole::Tab) && &actor.grant == grant_id)
    }));
    assert!(
        !serde_json::to_string(&journal)
            .unwrap()
            .contains(&shared.code)
    );

    let running = go(agent, tab.clone());
    let call = tokio::time::timeout(Duration::from_secs(5), calls.next_call())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(call.call, HostOp::Navigate { .. }));
    host.browser().stop_sharing(&tab).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), events.next()).await,
        Ok(Err(_) | Ok(None))
    ));
    assert_eq!(
        code(Client::connect(&env.socket, &token).await.map(drop)),
        ErrorCode::Unauthorized
    );
    assert!(host.browser().grants(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn webkit_host_disconnect_ends_claimed_and_unclaimed_shares() {
    let env = start().await;
    let (grant, mut host, calls, send, tab) = hosted_tab(&env).await;
    let mut everyone = env.client(&grant.token).await.subscribe().await.unwrap();
    let other = Tab("fixture-unclaimed".into());
    send.event(&other.0, HostEvent::Opened { opener: None })
        .await
        .unwrap();
    assert!(matches!(next(&mut everyone).await, Event::TabOpened { tab, .. } if tab == other.0));
    let pending = host.browser().share_tab(&other).await.unwrap();
    let current = host.browser().share_tab(&tab).await.unwrap();
    let token = claim_token(&env, &current.code).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    drop((calls, send));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), events.next()).await,
        Ok(Err(_) | Ok(None))
    ));
    let refused = Client::claim_tab(&env.socket, &pending.code).await;
    assert_eq!(refused.err().unwrap().code(), Some(ErrorCode::InvalidCode));
    assert_eq!(
        code(Client::connect(&env.socket, &token).await.map(drop)),
        ErrorCode::Unauthorized
    );
    assert!(host.browser().grants(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn stop_sharing_does_not_wait_behind_a_multiplexed_hosts_tab_call() {
    let env = start().await;
    let (grant, _, mut calls, _send, tab) = hosted_tab(&env).await;
    let mut host = Client::connect_negotiated(&env.socket, &grant.host_token)
        .await
        .unwrap();
    let shared = host.browser().share_tab(&tab).await.unwrap();
    let agent = Client::claim_tab(&env.socket, &shared.code).await.unwrap();
    let mut events = agent.subscribe().await.unwrap();
    let multiplex = host.multiplex().unwrap().clone();
    let id = tab.0.clone();
    let pending = tokio::spawn(async move {
        multiplex
            .request(clast_browser_sdk::Op::Navigate {
                tab: id,
                url: "http://fixture.test/slow".into(),
            })
            .await
    });
    let call = tokio::time::timeout(Duration::from_secs(5), calls.next_call())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(call.call, HostOp::Navigate { .. }));
    tokio::time::timeout(Duration::from_secs(2), host.browser().stop_sharing(&tab))
        .await
        .expect("stop sharing bypasses the host's pending navigation")
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), events.next()).await,
        Ok(Err(_) | Ok(None))
    ));
    pending.abort();
}

/// #566: a lent workspace's tabs are the app's own. Whatever ends it leaves
/// them open, and nothing outlives the app's host connection.
#[tokio::test]
async fn a_lent_workspace_ends_with_its_host_and_closes_no_tab() {
    let env = start().await;
    let lend = async || {
        let mut owner = env.client(&env.owner).await;
        let grant = owner.browser().create_lent_workspace().await.unwrap();
        let hosting = Host::connect(
            &env.socket,
            &grant.host_token,
            "chromium",
            &["open", "snapshot"],
        );
        let (calls, send) = hosting.await.unwrap();
        let mut host = env.client(&grant.host_token).await;
        let mut events = env.client(&grant.token).await.subscribe().await.unwrap();
        let tab = Tab("p-own".into());
        send.event(&tab.0, HostEvent::Opened { opener: None })
            .await
            .unwrap();
        next(&mut events).await;
        let shared = host.browser().share_tab(&tab).await.unwrap();
        let agent = Client::claim_tab(&env.socket, &shared.code).await.unwrap();
        (owner, grant, calls, send, agent)
    };
    let ended = async |owner: &mut Client, id: &str| {
        for _ in 0..200 {
            let listed = owner.browser().list_sessions().await.unwrap();
            if !listed.iter().any(|s| s.id == id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the workspace outlives what ended it");
    };

    // The app goes.
    let (mut owner, grant, calls, send, mut agent) = lend().await;
    drop((calls, send));
    ended(&mut owner, &grant.workspace).await;
    assert!(agent.list_tabs().await.is_err());
    let back = Client::connect(&env.socket, &grant.host_token).await;
    assert_eq!(back.err().unwrap().code(), Some(ErrorCode::Unauthorized));

    // The app died before it came to host it.
    env.service.set_end_grace(Duration::from_millis(50));
    let mut owner = env.client(&env.owner).await;
    let grant = owner.browser().create_lent_workspace().await.unwrap();
    ended(&mut owner, &grant.workspace).await;

    // Cleanup never ends it while the app hosts it, however idle.
    let (mut owner, grant, mut calls, _send, mut agent) = lend().await;
    for _ in 0..3 {
        env.service
            .settle_once(Duration::ZERO, Duration::ZERO)
            .await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    agent.list_tabs().await.unwrap();

    // The person ends the session: the app is told to close nothing.
    env.service.set_end_grace(Duration::ZERO);
    owner.browser().end_session(&grant.workspace).await.unwrap();
    let call = tokio::time::timeout(Duration::from_secs(10), calls.next_call()).await;
    assert!(call.expect("the host is let go").unwrap().is_none());
    ended(&mut owner, &grant.workspace).await;
    assert!(agent.list_tabs().await.is_err());
}
