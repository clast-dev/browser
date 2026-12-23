//! Agent audit records through the public socket, with a real journal directory.

use std::fs::{self, File, FileTimes};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use clast_browser_engine::fake::LoggingEngine;
use clast_browser_sdk::settings::{self, Setting};
use clast_browser_sdk::{
    Client, ErrorCode, JournalAgent, JournalEvent, UploadSource, WorkflowStep,
};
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
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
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

/// #193: agents that share a session under one name.
#[tokio::test]
async fn events_name_the_joined_agent_that_acted_and_keep_it_past_its_grant() {
    let state = tempfile::tempdir().unwrap();
    let mut service = start(state.path(), vec![]).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let connect = |token: &str| {
        let (socket, token) = (service.socket.clone(), token.to_owned());
        async move { Client::connect(&socket, &token).await.unwrap() }
    };
    let _requests = connect(&grant.host_token).await.subscribe().await.unwrap();
    let mut host = connect(&grant.host_token).await;
    host.browser().set_joinable(Some("window")).await.unwrap();
    let mut own = connect(&grant.token).await;
    own.open_tab(Some("https://fixture.test/")).await.unwrap();
    let mut joined = Vec::new();
    for _ in 0..2 {
        let mut pairing = Client::pair(&service.socket).await.unwrap();
        let join = pairing.request_join(&grant.workspace, "Claude Code").await;
        let join = join.unwrap();
        let mut agent = connect(&join.token).await;
        agent.open_tab(Some("https://fixture.test/")).await.unwrap();
        joined.push(join);
    }
    host.browser()
        .revoke_grant(None, &joined[0].grant)
        .await
        .unwrap();

    service.service.flush_journal().await;
    let shown = service
        .owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await;
    let (events, _) = shown.unwrap();
    let agents: Vec<_> = events.iter().map(|e| e.agent.clone()).collect();
    let named = |i: usize| {
        Some(JournalAgent {
            grant: joined[i].grant.clone(),
            name: "Claude Code".into(),
            role: None,
        })
    };
    assert_eq!(agents, [None, named(0), named(1)]);
    assert_ne!(joined[0].grant, joined[1].grant);

    let file = fs::read_dir(state.path().join("journal"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let written = fs::read_to_string(&file).unwrap();
    assert!(joined.iter().all(|j| !written.contains(&j.token)));

    // Journal files from before events named their agent still load.
    let old: String = written
        .lines()
        .map(|line| {
            let mut event: serde_json::Value = serde_json::from_str(line).unwrap();
            event.as_object_mut().unwrap().remove("agent");
            format!("{event}\n")
        })
        .collect();
    fs::write(&file, old).unwrap();
    let shown = service
        .owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await;
    let (events, _) = shown.unwrap();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e.agent.is_none()));
}

/// An agent chooses its name, which can be a secret it passes later.
#[tokio::test]
async fn a_secret_in_an_agents_name_is_not_stored() {
    const SECRET: &str = "workflow-password";
    let state = tempfile::tempdir().unwrap();
    let mut service = start(state.path(), vec![]).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let host = Client::connect(&service.socket, &grant.host_token).await;
    let _requests = host.unwrap().subscribe().await.unwrap();
    let host = Client::connect(&service.socket, &grant.host_token).await;
    let mut host = host.unwrap();
    host.browser().set_joinable(Some("window")).await.unwrap();
    let tab = host.open_tab(Some("https://fixture.test/")).await.unwrap();
    let mut pairing = Client::pair(&service.socket).await.unwrap();
    let join = pairing.request_join(&grant.workspace, SECRET).await;
    let join = join.unwrap();
    let agent = Client::connect(&service.socket, &join.token).await;
    let steps: Vec<WorkflowStep> =
        serde_json::from_value(json!([{"step":"paste", "secret":"pw"}])).unwrap();
    let secrets = [("pw".into(), clast_browser_sdk::SecretValue(SECRET.into()))].into();
    let mut agent = agent.unwrap();
    let report = agent
        .automation()
        .workflow_with_secrets(&tab, steps, secrets)
        .await;
    assert!(report.unwrap().failed.is_none());

    service.service.flush_journal().await;
    let shown = service
        .owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await;
    let (events, _) = shown.unwrap();
    let agent = events[0].agent.as_ref().unwrap();
    assert_eq!(agent.grant, join.grant);
    assert!(!format!("{events:?}").contains(SECRET), "{agent:?}");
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
        .automation()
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
    let days = service.owner.automation().journal_list().await.unwrap();
    assert_eq!(days.len(), 1);
    assert_eq!(days[0].session, grant.workspace);
    assert_eq!(days[0].events, 4);
    let (events, next) = service
        .owner
        .automation()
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
        agent.automation().journal_list().await.unwrap_err().code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        host.automation()
            .journal_show(&grant.workspace, None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        service
            .owner
            .automation()
            .journal_show("../w1", None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::BadRequest)
    );

    let dir = state.path().join("journal");
    let file = dir.join(format!("{}-{}.jsonl", days[0].day, days[0].session));
    #[cfg(unix)]
    {
        let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
    }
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
        .automation()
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
        .automation()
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
    let days = service.owner.automation().journal_list().await.unwrap();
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
            .automation()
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
    #[cfg(unix)]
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
    assert!(
        service
            .owner
            .automation()
            .journal_list()
            .await
            .unwrap()
            .is_empty()
    );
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
        service
            .owner
            .automation()
            .journal_list()
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Engine)
    );
}

#[tokio::test]
async fn replay_fields_record_keys_options_gestures_and_conditions_without_input() {
    use clast_browser_sdk::{Gesture, Origin, Unit};

    let state = tempfile::tempdir().unwrap();
    let mut service = start(state.path(), vec![]).await;
    let grant = service.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some("https://fixture.test/path?q=journal-private-input"))
        .await
        .unwrap();
    agent.snapshot(&tab).await.unwrap();
    const PLAIN: &str = "journal-private-input";
    const SECRET: &str = "workflow-password";
    agent.paste(&tab, None, PLAIN).await.unwrap();
    for key in ["Enter", "Ctrl+A", "a", "Shift+a", "Space", "nonsense"] {
        agent.press(&tab, None, key).await.unwrap_or(());
    }
    agent.key_down(&tab, "Control").await.unwrap();
    agent.key_up(&tab, "Control").await.unwrap();
    agent.key_down(&tab, "b").await.unwrap();
    agent.key_up(&tab, "b").await.unwrap();
    agent.select_option(&tab, "e1", PLAIN).await.unwrap();
    agent
        .pointer(
            &tab,
            "e1",
            Gesture::Click { x: 0.5, y: 0.25 },
            Origin::Border,
            Unit::Frac,
        )
        .await
        .unwrap();
    let steps: Vec<WorkflowStep> = serde_json::from_value(json!([
        {"step":"press", "key":"Tab"},
        {"step":"press", "key":"x"},
        {"step":"select_option", "ref":"e1", "option":PLAIN},
        {"step":"pointer", "ref":"e1", "gesture":{"kind":"hover","x":1.0,"y":2.0}},
        {"step":"sleep", "ms":5},
        {"step":"wait", "url":format!("q={PLAIN}"), "timeout_ms":1000},
        {"step":"assert", "text":"Fake"},
        {"step":"assert", "visible":{"ref":"e1"}}
    ]))
    .unwrap();
    let report = agent.automation().workflow(&tab, steps).await.unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    agent
        .navigate(&tab, &format!("https://fixture.test/path?q={SECRET}"))
        .await
        .unwrap();
    let steps: Vec<WorkflowStep> =
        serde_json::from_value(json!([{"step":"assert", "url":SECRET}])).unwrap();
    let secrets = [("pw".into(), clast_browser_sdk::SecretValue(SECRET.into()))].into();
    let report = agent
        .automation()
        .workflow_with_secrets(&tab, steps, secrets)
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    let ops = |op: &str| events.iter().filter(|e| e.op == op).collect::<Vec<_>>();
    let keys = |op: &str| ops(op).iter().map(|e| e.key.clone()).collect::<Vec<_>>();
    assert_eq!(
        keys("press"),
        [
            Some("Enter".into()),
            Some("Ctrl+A".into()),
            None,
            None,
            None
        ],
        "named keys and Control chords only"
    );
    assert_eq!(keys("key_down"), [Some("Control".into()), None]);
    assert_eq!(keys("key_up"), [Some("Control".into()), None]);
    let paste = ops("paste")[0].value.clone();
    assert_eq!(paste.as_deref(), Some("{value_1}"));
    assert_eq!(ops("select_option")[0].option, paste);
    let pointer = ops("pointer")[0];
    assert_eq!(pointer.gesture, Some(Gesture::Click { x: 0.5, y: 0.25 }));
    assert_eq!(pointer.origin, Some(Origin::Border));
    assert_eq!(pointer.unit, Some(Unit::Frac));
    let workflows = ops("workflow");
    let steps = workflows[0].steps.as_ref().unwrap();
    let names: Vec<_> = steps.iter().map(|s| s.step.as_str()).collect();
    assert_eq!(
        names,
        [
            "press",
            "press",
            "select_option",
            "pointer",
            "sleep",
            "wait",
            "assert",
            "assert"
        ]
    );
    assert_eq!(steps[0].key.as_deref(), Some("Tab"));
    assert_eq!(steps[1].key, None);
    assert_eq!(steps[2].option, paste);
    assert_eq!(steps[3].gesture, Some(Gesture::Hover { x: 1.0, y: 2.0 }));
    assert_eq!(steps[3].origin, Some(Origin::Content));
    assert_eq!(steps[4].ms, Some(5));
    assert_eq!(steps[5].timeout_ms, Some(1000));
    let until = |i: usize| steps[i].until.as_ref().unwrap();
    assert_eq!(until(5).kind, "url");
    assert_eq!(until(5).text.as_deref(), Some("q={value_1}"));
    assert_eq!(
        (until(6).kind.as_str(), until(6).text.as_deref()),
        ("text", Some("Fake"))
    );
    assert_eq!(until(7).kind, "visible");
    assert!(steps[7].target.is_some());
    let secret = workflows[1].steps.as_ref().unwrap();
    assert_eq!(
        secret[0].until.as_ref().unwrap().text.as_deref(),
        Some("[secret]")
    );
    drop(agent);
    let file = fs::read_dir(state.path().join("journal"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let lines = fs::read_to_string(file.path()).unwrap();
    assert!(!lines.contains(PLAIN) && !lines.contains(SECRET), "{lines}");
}

#[test]
fn a_line_written_before_the_replay_fields_still_decodes() {
    let line = r##"{"id":"a","at":1,"session":"w1","op":"workflow","steps":[{"step":"wait","target":{"css":"#x"}}],"outcome":"done","duration_ms":2}"##;
    let event: JournalEvent = serde_json::from_str(line).unwrap();
    let step = &event.steps.unwrap()[0];
    assert!(event.key.is_none() && step.until.is_none() && step.ms.is_none());
}
