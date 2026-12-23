//! #911: an agent asks for the person on a tab (`request_human`). The call
//! answers at once with a request id, a repeat answers the same id, and
//! the request ends when its agent resolves it, the person takes the tab
//! over, or the tab closes. An open request shows in `list_sessions`, is
//! announced on the workspace's events, and keeps the session from
//! settling.

use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::{
    Client, ErrorCode, Event, HumanReason, HumanRequestEnd, SessionInfo, SessionState,
    Subscription, Tab, WorkspaceGrant,
};
use clast_browser_service::Service;

struct Env {
    owner: Client,
    person: Client,
    agent: Client,
    events: Subscription,
    grant: WorkspaceGrant,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let connect = |token: String| {
        let socket = socket.clone();
        async move { Client::connect(&socket, &token).await.unwrap() }
    };
    let events = connect(grant.token.clone())
        .await
        .subscribe()
        .await
        .unwrap();
    Env {
        owner,
        person: connect(grant.host_token.clone()).await,
        agent: connect(grant.token.clone()).await,
        events,
        grant,
        _dir: dir,
    }
}

impl Env {
    async fn session(&mut self) -> SessionInfo {
        let all = self.owner.browser().list_sessions().await.unwrap();
        all.into_iter()
            .find(|s| s.id == self.grant.workspace)
            .unwrap()
    }

    /// The next request event, skipping page events.
    async fn human_event(&mut self) -> Event {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), self.events.next())
                .await
                .expect("an event in time")
                .unwrap()
                .expect("the stream is open");
            if matches!(
                event,
                Event::HumanRequested { .. } | Event::HumanRequestEnded { .. }
            ) {
                return event;
            }
        }
    }
}

async fn open(agent: &mut Client) -> Tab {
    agent.open_tab(Some("http://fixture.test/a")).await.unwrap()
}

#[tokio::test]
async fn a_request_is_set_once_and_resolved_by_its_agent() {
    let mut env = start().await;
    let tab = open(&mut env.agent).await;
    let id = env
        .agent
        .request_human(&tab, HumanReason::Login, Some("sign in to GitHub"))
        .await
        .unwrap();
    assert_eq!(
        env.human_event().await,
        Event::HumanRequested {
            tab: tab.0.clone(),
            request: id.clone(),
            reason: HumanReason::Login,
            detail: Some("sign in to GitHub".into()),
        }
    );
    let again = env
        .agent
        .request_human(&tab, HumanReason::Captcha, None)
        .await;
    assert_eq!(again.unwrap(), id, "a repeat answers the open request");

    let listed = env.session().await.human_requests;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].tab.as_str(), listed[0].request.as_str()),
        (tab.0.as_str(), id.as_str())
    );
    assert_eq!(
        listed[0].reason,
        HumanReason::Login,
        "the repeat changed nothing"
    );

    env.agent.resolve_human(&tab).await.unwrap();
    assert_eq!(
        env.human_event().await,
        Event::HumanRequestEnded {
            tab: tab.0.clone(),
            request: id.clone(),
            reason: HumanRequestEnd::Resolved,
        }
    );
    assert!(env.session().await.human_requests.is_empty());
    // Resolving with none open is fine; a new request gets a new id.
    env.agent.resolve_human(&tab).await.unwrap();
    let next = env
        .agent
        .request_human(&tab, HumanReason::Other, None)
        .await
        .unwrap();
    assert_ne!(next, id);
}

#[tokio::test]
async fn a_takeover_or_the_tabs_close_ends_it() {
    let mut env = start().await;
    let tab = open(&mut env.agent).await;
    let id = env
        .agent
        .request_human(&tab, HumanReason::Confirm, None)
        .await
        .unwrap();
    env.human_event().await;
    env.person.browser().take_over(&tab).await.unwrap();
    assert_eq!(
        env.human_event().await,
        Event::HumanRequestEnded {
            tab: tab.0.clone(),
            request: id,
            reason: HumanRequestEnd::TakenOver,
        }
    );
    assert!(env.session().await.human_requests.is_empty());
    // While the person has the tab, there is nobody to ask.
    let err = env
        .agent
        .request_human(&tab, HumanReason::Login, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
    env.person.browser().hand_back(&tab).await.unwrap();

    env.agent
        .request_human(&tab, HumanReason::Captcha, None)
        .await
        .unwrap();
    env.agent.close_tab(&tab).await.unwrap();
    assert!(env.session().await.human_requests.is_empty());
    let err = env
        .agent
        .request_human(&tab, HumanReason::Login, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
}

#[tokio::test]
async fn an_open_request_keeps_the_session_from_settling() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let (asking, quiet) = (
        owner.create_workspace().await.unwrap(),
        owner.create_workspace().await.unwrap(),
    );
    for (grant, ask) in [(&asking, true), (&quiet, false)] {
        let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
        let tab = open(&mut agent).await;
        if ask {
            agent
                .request_human(&tab, HumanReason::Login, None)
                .await
                .unwrap();
        }
    }
    // The service notices the agents hang up a moment later.
    let mut sessions = Vec::new();
    for _ in 0..200 {
        sessions = owner.browser().list_sessions().await.unwrap();
        if sessions.iter().all(|s| s.agents == 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(sessions.iter().all(|s| s.agents == 0), "{sessions:?}");
    service
        .settle_once(Duration::ZERO, Duration::from_secs(3600))
        .await;
    let state = |id: &str, all: &[SessionInfo]| all.iter().find(|s| s.id == id).unwrap().state;
    let all = owner.browser().list_sessions().await.unwrap();
    assert_eq!(
        state(&asking.workspace, &all),
        SessionState::Active,
        "held by the request"
    );
    assert_eq!(state(&quiet.workspace, &all), SessionState::Settled);
}

/// #19: a tab waiting for the person keeps its whole session awake; the
/// fake engine reports every tab it is asked to freeze.
#[tokio::test]
async fn an_open_request_keeps_the_sessions_tabs_from_freezing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let (asking, quiet) = (
        owner.create_workspace().await.unwrap(),
        owner.create_workspace().await.unwrap(),
    );
    let mut asker = Client::connect(&socket, &asking.token).await.unwrap();
    let asked = open(&mut asker).await;
    open(&mut asker).await;
    let mut other = Client::connect(&socket, &quiet.token).await.unwrap();
    open(&mut other).await;

    asker
        .request_human(&asked, HumanReason::Login, None)
        .await
        .unwrap();
    let idle = Duration::ZERO;
    assert_eq!(
        service.freeze_idle_once(idle).await,
        1,
        "only the quiet tab"
    );
    asker.resolve_human(&asked).await.unwrap();
    assert_eq!(service.freeze_idle_once(idle).await, 3, "every tab");
}

#[tokio::test]
async fn a_bad_reason_or_detail_is_refused() {
    let mut env = start().await;
    let tab = open(&mut env.agent).await;
    let long = "x".repeat(clast_browser_sdk::HUMAN_DETAIL_MAX + 1);
    let err = env
        .agent
        .request_human(&tab, HumanReason::Other, Some(&long))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
    assert!(env.session().await.human_requests.is_empty());
}
