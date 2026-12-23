//! Browsing history (#97) through the public socket: who each commit
//! belongs to, `history.record_agents`, the owner-only ops and retention.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::host::{Host, HostEvent, HostOp, HostResult};
use clast_browser_sdk::settings::{self, Setting};
use clast_browser_sdk::{
    Client, ErrorCode, HistoryEntry, Initiator, WorkspaceEngine, WorkspaceOptions,
};
use clast_browser_service::{Config, Service};

struct Running {
    socket: PathBuf,
    owner: Client,
    _service: Arc<Service<FakeEngine>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(state: &Path, toml: &str) -> Running {
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = Config {
        files_dir: state.to_path_buf(),
        max_loaded_tabs: None,
        relaunch: None,
        settings: settings(toml),
    };
    let (service, token) = Service::with_config(FakeEngine, config);
    let task = tokio::spawn(service.clone().serve(listener));
    let owner = Client::connect(&socket, &token).await.unwrap();
    Running {
        socket,
        owner,
        _service: service,
        task,
    }
}

fn settings(toml: &str) -> Vec<Setting> {
    settings::from_file(&settings::File::parse(toml).unwrap())
}

/// Each entry's URL and agent, newest first.
fn visits(entries: &[HistoryEntry]) -> Vec<(&str, Option<&str>)> {
    entries
        .iter()
        .map(|e| (e.url.as_str(), e.agent.as_deref()))
        .collect()
}

/// The history once it holds `url`: commits reach it through the event
/// stream, a little after the call that caused them answers.
async fn history_with(owner: &mut Client, url: &str) -> Vec<HistoryEntry> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entries = owner.browser().history(None, None).await.unwrap();
        if entries.iter().any(|e| e.url == url) {
            return entries;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no {url} in {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn the_persons_browsing_is_kept_and_an_agents_only_when_recorded() {
    for (toml, expected) in [
        ("", vec![("http://person.test/c", None)]),
        (
            "[history]\nrecord_agents = \"on\"\n",
            vec![
                ("http://person.test/c", None),
                ("http://agent.test/b", Some("w1")),
                ("http://agent.test/a", Some("w1")),
            ],
        ),
    ] {
        let state = tempfile::tempdir().unwrap();
        let mut service = start(state.path(), toml).await;
        let grant = service.owner.create_workspace().await.unwrap();
        let mut agent = Client::connect(&service.socket, &grant.token)
            .await
            .unwrap();
        let mut app = Client::connect(&service.socket, &grant.host_token)
            .await
            .unwrap();
        let tab = agent.open_tab(Some("http://agent.test/a")).await.unwrap();
        agent.navigate(&tab, "http://agent.test/b").await.unwrap();
        // The person's app navigates the agent's tab: the person's.
        app.navigate(&tab, "http://person.test/c").await.unwrap();

        let entries = history_with(&mut service.owner, "http://person.test/c").await;
        assert_eq!(visits(&entries), expected, "{toml:?}");
        assert_eq!(entries[0].title, "Fake page");

        let found = service
            .owner
            .browser()
            .history(Some("PERSON"), None)
            .await
            .unwrap();
        assert_eq!(visits(&found), [("http://person.test/c", None)]);
        service
            .owner
            .browser()
            .history_delete(&[entries[0].id.clone()])
            .await
            .unwrap();
        let left = service.owner.browser().history(None, None).await.unwrap();
        assert_eq!(left.len(), expected.len() - 1);
        service
            .owner
            .browser()
            .history_clear(Some(0))
            .await
            .unwrap();
        assert!(
            service
                .owner
                .browser()
                .history(None, None)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn workspace_tokens_cannot_read_or_clear_the_history() {
    let state = tempfile::tempdir().unwrap();
    let mut service = start(state.path(), "").await;
    let grant = service.owner.create_workspace().await.unwrap();
    for token in [&grant.token, &grant.host_token] {
        let mut client = Client::connect(&service.socket, token).await.unwrap();
        let code = |r: clast_browser_sdk::Result<()>| r.unwrap_err().code();
        assert_eq!(
            client
                .browser()
                .history(None, None)
                .await
                .unwrap_err()
                .code(),
            Some(ErrorCode::Forbidden)
        );
        let ids = ["h1".to_owned()];
        assert_eq!(
            code(client.browser().history_delete(&ids).await),
            Some(ErrorCode::Forbidden)
        );
        assert_eq!(
            code(client.browser().history_clear(None).await),
            Some(ErrorCode::Forbidden)
        );
    }
}

#[tokio::test]
async fn entries_older_than_the_retention_are_removed() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let day = 24 * 3600 * 1000;
    let kept = format!(
        "{{\"id\":\"hold\",\"url\":\"http://old.test/\",\"at\":{}}}\n\
         {{\"id\":\"hnew\",\"url\":\"http://new.test/\",\"at\":{}}}\n",
        now - 91 * day,
        now - day
    );
    for (toml, expected) in [
        ("", vec!["http://new.test/"]),
        (
            "[history]\nretention = \"off\"\n",
            vec!["http://new.test/", "http://old.test/"],
        ),
    ] {
        let state = tempfile::tempdir().unwrap();
        let file = state.path().join("history.jsonl");
        std::fs::write(&file, &kept).unwrap();
        let mut service = start(state.path(), toml).await;
        let entries = service.owner.browser().history(None, None).await.unwrap();
        let urls: Vec<_> = entries.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(urls, expected, "{toml:?}");
        let on_disk = std::fs::read_to_string(&file).unwrap();
        assert_eq!(on_disk.contains("old.test"), expected.len() == 2);
    }
}

/// The host marks a navigation it started: the person's, although an
/// agent's call on the tab is running.
#[tokio::test]
async fn a_host_navigation_is_the_persons_during_an_agent_call() {
    let state = tempfile::tempdir().unwrap();
    let mut service = start(state.path(), "[history]\nrecord_agents = \"on\"\n").await;
    let grant = service
        .owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let (mut calls, sender) = Host::connect(
        &service.socket,
        &grant.host_token,
        "webkit",
        &["open", "navigate"],
    )
    .await
    .unwrap();
    let host = tokio::spawn(async move {
        let mut revision = 0;
        while let Ok(Some(call)) = calls.next_call().await {
            let committed = |url: &str, revision, initiator| HostEvent::Committed {
                url: url.into(),
                revision_hint: revision,
                can_go_back: false,
                can_go_forward: false,
                initiator,
            };
            match &call.call {
                HostOp::OpenTab { url: Some(url) } | HostOp::Navigate { url } => {
                    if matches!(call.call, HostOp::Navigate { .. }) {
                        // The person used the address bar before the
                        // agent's navigation landed.
                        revision += 1;
                        let event =
                            committed("http://person.test/", revision, Some(Initiator::Person));
                        sender.event(&call.tab, event).await.unwrap();
                    }
                    revision += 1;
                    let event = committed(url, revision, None);
                    sender.event(&call.tab, event).await.unwrap();
                }
                _ => {}
            }
            sender
                .reply(call.id, revision, Ok(HostResult::Done))
                .await
                .unwrap();
        }
    });
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some("http://agent.test/a")).await.unwrap();
    agent.navigate(&tab, "http://agent.test/b").await.unwrap();

    let entries = history_with(&mut service.owner, "http://agent.test/b").await;
    assert_eq!(
        visits(&entries),
        [
            ("http://agent.test/b", Some("w1")),
            ("http://person.test/", None),
            ("http://agent.test/a", Some("w1")),
        ]
    );
    host.abort();
}
