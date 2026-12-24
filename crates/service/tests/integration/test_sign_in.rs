//! #619 where a real browser cannot be made to fail: who may save and
//! restore a test sign-in, and what is left of a workspace whose restore
//! broke off.

use std::time::Duration;

use clast_browser_engine_fake::{CookieEngine, FAKE_BLOCKING_URL, FakeJars};
use clast_browser_sdk::{
    Client, ErrorCode, JoinRole, WorkspaceEngine, WorkspaceGrant, WorkspaceOptions,
};
use clast_browser_service::Service;

struct Env {
    socket: std::path::PathBuf,
    owner: Client,
    jars: FakeJars,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let jars = FakeJars::default();
    let (service, owner) = Service::new(CookieEngine(jars.clone()), dir.path().join("files"));
    tokio::spawn(service.serve(listener));
    let owner = Client::connect(&socket, &owner).await.unwrap();
    Env {
        socket,
        owner,
        jars,
        _dir: dir,
    }
}

impl Env {
    async fn private(&mut self) -> (Client, WorkspaceGrant) {
        let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
        let grant = self.owner.create_workspace_on(options).await.unwrap();
        (self.client(&grant.token).await, grant)
    }

    async fn client(&self, token: &str) -> Client {
        Client::connect(&self.socket, token).await.unwrap()
    }
}

const ORIGIN: [&str; 1] = ["http://a.test"];

#[tokio::test]
async fn only_the_workspaces_own_agent_saves_and_restores() {
    let mut env = start().await;
    let (mut agent, grant) = env.private().await;
    let saved = agent.automation().save_test_sign_in(ORIGIN).await.unwrap();
    assert!(!format!("{saved:?}").contains(&saved.id.0), "{saved:?}");

    let mut others = vec![env.client(&grant.host_token).await];
    for role in [JoinRole::Feature, JoinRole::App] {
        let issue = env.owner.browser();
        let issued = issue.issue_grant(&grant.workspace, "helper", role).await;
        others.push(env.client(&issued.unwrap().token).await);
    }
    for mut other in others {
        let id = &saved.id.0;
        for refused in [
            other.automation().save_test_sign_in(ORIGIN).await.map(drop),
            other.automation().restore_test_sign_in(id).await.map(drop),
            other.automation().delete_test_sign_in(id).await,
        ] {
            assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Forbidden));
        }
    }
    let (mut agent, _) = env.private().await;
    let restored = agent.automation().restore_test_sign_in(&saved.id.0).await;
    assert_eq!(restored.unwrap(), saved);
}

#[tokio::test]
async fn a_workspace_with_a_part_of_a_sign_in_can_only_end() {
    let mut env = start().await;
    let (mut source, _) = env.private().await;
    let saved = source.automation().save_test_sign_in(ORIGIN).await.unwrap();
    env.jars.refuse("sid");
    let (mut half, grant) = env.private().await;
    let failed = half.automation().restore_test_sign_in(&saved.id.0).await;
    assert_eq!(failed.unwrap_err().code(), Some(ErrorCode::Engine));

    let opened = half.open_tab(Some("http://a.test")).await;
    let e = opened.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::BadRequest));
    assert!(e.to_string().contains("end it"), "{e}");
    let ended = env.owner.browser().end_session(&grant.workspace).await;
    ended.unwrap();
    source.open_tab(None).await.unwrap();
}

/// They come while the restore still runs, so its end decides for them.
#[tokio::test]
async fn calls_that_wait_for_a_restore_do_not_use_what_it_left() {
    let mut env = start().await;
    let (mut source, _) = env.private().await;
    let saved = source.automation().save_test_sign_in(ORIGIN).await.unwrap();
    env.jars.refuse("sid");
    let (mut half, grant) = env.private().await;
    let (mut opens, mut saves) = (
        env.client(&grant.token).await,
        env.client(&grant.token).await,
    );

    let gate = env.jars.written().hold().await;
    let id = saved.id.0.clone();
    let restore = tokio::spawn(async move {
        let restored = half.automation().restore_test_sign_in(&id).await;
        restored.map(drop)
    });
    env.jars.written().reached().await;
    let open = tokio::spawn(async move { opens.open_tab(None).await.map(drop) });
    let save =
        tokio::spawn(async move { saves.automation().save_test_sign_in(ORIGIN).await.map(drop) });
    // Both reach the service before the restore ends.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!open.is_finished() && !save.is_finished());
    drop(gate);

    let failed = restore.await.unwrap().unwrap_err();
    assert_eq!(failed.code(), Some(ErrorCode::Engine));
    for waited in [open.await.unwrap(), save.await.unwrap()] {
        assert_eq!(waited.unwrap_err().code(), Some(ErrorCode::BadRequest));
    }
}

/// An open that starts the browser takes as long as the browser does.
#[tokio::test]
async fn a_restore_does_not_wait_for_a_browser_that_starts() {
    let mut env = start().await;
    let (mut source, _) = env.private().await;
    let saved = source.automation().save_test_sign_in(ORIGIN).await.unwrap();
    let (mut target, grant) = env.private().await;
    let mut opens = env.client(&grant.token).await;
    let gate = env.jars.creating().hold().await;
    let open = tokio::spawn(async move { opens.open_tab(None).await.map(drop) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!open.is_finished());

    let restore = target.automation();
    let restore = restore.restore_test_sign_in(&saved.id.0);
    let refused = tokio::time::timeout(Duration::from_secs(5), restore).await;
    let refused = refused.expect("it waited for the browser");
    assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Busy));
    drop(gate);
    open.await.unwrap().unwrap();
}

/// An open that comes while the restore starts the browser waits for it.
#[tokio::test]
async fn a_restore_that_starts_the_browser_keeps_its_place() {
    let mut env = start().await;
    let (mut source, _) = env.private().await;
    let saved = source.automation().save_test_sign_in(ORIGIN).await.unwrap();
    let (mut target, grant) = env.private().await;
    let mut opens = env.client(&grant.token).await;
    let gate = env.jars.creating().hold().await;
    let restore = tokio::spawn(async move {
        let restored = target.automation().restore_test_sign_in(&saved.id.0).await;
        restored.map(drop)
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let open = tokio::spawn(async move { opens.open_tab(None).await.map(drop) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!restore.is_finished() && !open.is_finished());
    drop(gate);
    restore.await.unwrap().unwrap();
    open.await.unwrap().unwrap();
}

/// Else every later call would wait for the page as well.
#[tokio::test]
async fn a_restore_does_not_wait_for_a_page_that_loads() {
    let mut env = start().await;
    let (mut source, _) = env.private().await;
    let saved = source.automation().save_test_sign_in(ORIGIN).await.unwrap();
    let (mut target, grant) = env.private().await;
    let mut opens = env.client(&grant.token).await;
    let open = tokio::spawn(async move { opens.open_tab(Some(FAKE_BLOCKING_URL)).await.map(drop) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!open.is_finished());

    let calls = async {
        let refused = target.automation().restore_test_sign_in(&saved.id.0).await;
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Busy));
        target.open_tab(None).await.unwrap();
        target.automation().save_test_sign_in(ORIGIN).await.unwrap();
    };
    let in_time = tokio::time::timeout(Duration::from_secs(5), calls).await;
    in_time.expect("a call waited for the page");
    open.abort();
}
