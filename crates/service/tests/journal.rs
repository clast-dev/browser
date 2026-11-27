//! Agent audit records through the public socket, with a real journal directory.

use std::fs::{self, File, FileTimes};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use clast_browser_engine::fake::LoggingEngine;
use clast_browser_sdk::settings::{self, Setting};
use clast_browser_sdk::{Client, ErrorCode, JournalEvent, UploadSource, WorkflowStep};
use clast_browser_service::{Config, Service};
use serde_json::json;

struct Running {
    socket: PathBuf,
    owner: Client,
    service: Arc<Service<LoggingEngine>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(state: &std::path::Path, settings: Vec<Setting>) -> Running {
    let socket = state.join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let config = Config {
        files_dir: state.to_path_buf(),
        max_loaded_tabs: None,
        relaunch: None,
        settings,
    };
    let (service, token) = Service::with_config(LoggingEngine(Default::default()), config);
    let task = tokio::spawn(service.clone().serve(listener));
    let owner = Client::connect(&socket, &token).await.unwrap();
    Running {
        socket,
        owner,
        service,
        task,
    }
}

fn settings(toml: &str) -> Vec<Setting> {
    settings::from_file(&settings::File::parse(toml).unwrap())
}

#[tokio::test]
async fn only_done_agent_changes_are_recorded_and_only_the_owner_reads_them() {
    let state = tempfile::tempdir().unwrap();
    let mut service = start(state.path(), vec![]).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let tab = host
        .open_tab(Some("https://fixture.test/dialog"))
        .await
        .unwrap();
    agent.snapshot(&tab).await.unwrap();
    assert!(
        agent
            .navigate(
                &clast_browser_sdk::Tab("t999".into()),
                "https://fixture.test/"
            )
            .await
            .is_err()
    );
    let failed = agent
        .workflow(
            &tab,
            [clast_browser_sdk::Step::Click {
                target: clast_browser_sdk::Target::Ref("e999".into()),
            }],
        )
        .await
        .unwrap();
    assert!(failed.failed.is_some());
    agent.set_action("opened-dialog");
    let error = agent.press(&tab, None, "Enter").await.unwrap_err();
    assert!(matches!(error, clast_browser_sdk::Error::DialogOpened(_)));
    agent
        .answer_dialog(&tab, true, Some("private answer"))
        .await
        .unwrap();
    agent
        .upload(
            &tab,
            "e1",
            &[UploadSource {
                name: "private-filename.txt".into(),
                mime: "text/plain".into(),
                bytes: b"private file bytes".to_vec(),
            }],
        )
        .await
        .unwrap();
    agent
        .navigate(
            &tab,
            "https://user:password@fixture.test:8443/private?query=1#fragment",
        )
        .await
        .unwrap();

    service.service.flush_journal().await;
    let days = service.owner.journal_list().await.unwrap();
    assert_eq!(days.len(), 1);
    assert_eq!(days[0].session, grant.workspace);
    assert_eq!(days[0].events, 4);
    let (events, next) = service
        .owner
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    assert!(next.is_none());
    assert_eq!(
        events.iter().map(|e| e.op.as_str()).collect::<Vec<_>>(),
        ["press", "answer_dialog", "upload", "navigate"]
    );
    assert_eq!(events[0].action.as_deref(), Some("opened-dialog"));
    assert!(events[0].at <= events[3].at);
    assert_eq!(events[1].value.as_deref(), Some("{value_1}"));
    assert_eq!(events[2].file_count, Some(1));
    // #967: the engine's description of the target fills its locators.
    let upload = events[2].target.as_ref().unwrap();
    assert_eq!(upload.test_id.as_deref(), Some("fake-button"));
    assert_eq!(upload.text.as_deref(), Some("Fake button"));
    assert_eq!(events[3].url.as_deref(), Some("https://fixture.test:8443"));
    assert_eq!(
        agent.journal_list().await.unwrap_err().code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        host.journal_show(&grant.workspace, None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        service
            .owner
            .journal_show("../w1", None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::BadRequest)
    );

    let dir = state.path().join("journal");
    let file = dir.join(format!("{}-{}.jsonl", days[0].day, days[0].session));
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let lines = fs::read_to_string(file).unwrap();
    let answer: serde_json::Value = serde_json::from_str(lines.lines().nth(1).unwrap()).unwrap();
    assert_eq!(answer["accept"], true);
    assert!(!lines.lines().next().unwrap().contains("\"accept\""));
    assert!(events[0].revision.is_none());
    for forbidden in [
        "private answer",
        "private-filename",
        "private file bytes",
        "password",
    ] {
        assert!(!lines.contains(forbidden), "{lines}");
    }
}

#[tokio::test]
async fn full_urls_and_workflows_do_not_store_input_or_secret_parameters() {
    let state = tempfile::tempdir().unwrap();
    let config = settings("[journal]\nfull_urls = 'on'\n");
    let mut service = start(state.path(), config).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some("https://fixture.test/path?keep=1"))
        .await
        .unwrap();
    const PLAIN: &str = "journal-private-input";
    const SECRET: &str = "workflow-password";
    agent.paste(&tab, None, PLAIN).await.unwrap();
    let steps: Vec<WorkflowStep> = serde_json::from_value(json!([
        {"step":"paste", "secret":"pw"},
        {"step":"click", "selector":format!("[data-secret='{SECRET}']"), "optional":true},
        {"step":"assert", "text":"Fake"},
        {"step":"assert", "gone":{"selector":format!("[data-secret='{SECRET}']")}},
        {"step":"navigate", "url":format!("https://fixture.test/path?q={SECRET}")}
    ]))
    .unwrap();
    let secrets = [("pw".into(), clast_browser_sdk::SecretValue(SECRET.into()))].into();
    let report = agent
        .workflow_with_secrets(&tab, steps, secrets)
        .await
        .unwrap();
    assert!(report.failed.is_none());
    assert_eq!(report.skipped.len(), 1);
    agent
        .navigate(&tab, &format!("https://fixture.test/path?q={PLAIN}&keep=1"))
        .await
        .unwrap();
    agent
        .navigate(&tab, &format!("https://fixture.test/path?q={SECRET}"))
        .await
        .unwrap();
    agent.paste(&tab, None, PLAIN).await.unwrap();
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    assert_eq!(events.len(), 6);
    assert_eq!(
        events[0].url.as_deref(),
        Some("https://fixture.test/path?keep=1")
    );
    assert_eq!(events[1].value.as_deref(), Some("{value_1}"));
    let steps = events[2].steps.as_ref().unwrap();
    assert_eq!(
        steps.iter().map(|s| s.step.as_str()).collect::<Vec<_>>(),
        ["paste", "assert", "assert", "navigate"]
    );
    assert_eq!(steps[0].value.as_deref(), Some("[secret]"));
    assert_eq!(
        steps[2].target.as_ref().unwrap().css.as_deref(),
        Some("[secret]")
    );
    assert_eq!(
        events[3].url.as_deref(),
        Some("https://fixture.test/path?q={value_1}&keep=1")
    );
    assert_eq!(events[4].url.as_deref(), Some("[secret]"));
    assert_eq!(events[5].value, events[1].value);

    let file = fs::read_dir(state.path().join("journal"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let lines = fs::read_to_string(file.path()).unwrap();
    let workflow: serde_json::Value = serde_json::from_str(lines.lines().nth(2).unwrap()).unwrap();
    assert_eq!(workflow["steps"][3]["url"], "[secret]");
    assert!(workflow["steps"][0].get("url").is_none());
    assert!(events[3].revision.is_none());
    assert!(!lines.contains(SECRET) && !lines.contains(PLAIN), "{lines}");
    assert_eq!(lines.lines().count(), 6);
    assert!(
        lines
            .lines()
            .all(|line| serde_json::from_str::<JournalEvent>(line).is_ok())
    );
}

#[tokio::test]
async fn startup_expires_old_files_and_growing_past_the_cap_evicts_the_oldest() {
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("journal");
    fs::create_dir(&dir).unwrap();
    let expired = dir.join("2026-11-25-w1.jsonl");
    let over_cap = dir.join("2026-11-26-w2.jsonl");
    for (path, age) in [(&expired, 120), (&over_cap, 30)] {
        fs::write(path, vec![b' '; 240]).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(age)))
            .unwrap();
    }
    let config = settings("[journal]\nretention = '1m'\nmax_size = 300\n");
    let mut service = start(state.path(), config).await;
    service.service.flush_journal().await;
    assert!(!expired.exists());
    assert!(over_cap.exists());
    let grant = service.owner.create_workspace().await.unwrap();
    assert_eq!(
        grant.workspace, "w3",
        "retained records reserve their session ids"
    );
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    agent.open_tab(None).await.unwrap();
    service.service.flush_journal().await;
    let days = service.owner.journal_list().await.unwrap();
    assert_eq!(days.len(), 1);
    assert_eq!(days[0].session, grant.workspace);
    assert!(!over_cap.exists());
}

#[tokio::test]
async fn the_size_cap_keeps_the_latest_events_in_the_only_day_file() {
    let state = tempfile::tempdir().unwrap();
    let config = settings("[journal]\nmax_size = 1024\n");
    let mut service = start(state.path(), config).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    for i in 0..20 {
        let action = format!("navigate-{i}");
        agent.set_action(&action);
        agent.navigate(&tab, "https://fixture.test/").await.unwrap();
        service.service.flush_journal().await;
        let (events, _) = service
            .owner
            .journal_show(&grant.workspace, None)
            .await
            .unwrap();
        assert_eq!(
            events.last().and_then(|event| event.action.as_deref()),
            Some(action.as_str())
        );
    }
    let dir = state.path().join("journal");
    let files = fs::read_dir(dir)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(files.len(), 1);
    let meta = files[0].metadata().unwrap();
    assert!(meta.len() <= 1024);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn record_off_never_creates_a_journal_directory() {
    let state = tempfile::tempdir().unwrap();
    let config = settings("[journal]\nrecord = 'off'\n");
    let mut service = start(state.path(), config).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    agent.open_tab(None).await.unwrap();
    assert!(service.owner.journal_list().await.unwrap().is_empty());
    assert!(!state.path().join("journal").exists());
}

#[tokio::test]
async fn an_unwritable_journal_does_not_fail_the_agent_action() {
    let state = tempfile::tempdir().unwrap();
    fs::write(state.path().join("journal"), "not a directory").unwrap();
    let mut service = start(state.path(), vec![]).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    agent.navigate(&tab, "https://fixture.test/").await.unwrap();
    assert_eq!(
        service.owner.journal_list().await.unwrap_err().code(),
        Some(ErrorCode::Engine)
    );
}
