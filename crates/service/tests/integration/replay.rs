//! Saved workflows through the public socket with the logging fake engine:
//! save from the journal, replay without an agent, and the stops that must
//! happen before any input.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clast_browser_engine::fake::{KeyLog, LoggingEngine};
use clast_browser_sdk::settings::{self, Setting};
use clast_browser_sdk::{
    Client, Error, ErrorCode, Evidence, EvidenceKind, Gesture, Origin, SecretValue, Tab, Unit,
    UploadSource, WorkflowStep,
};
use clast_browser_service::{Config, Service};
use serde_json::{Value, json};

struct Running {
    socket: PathBuf,
    owner: Client,
    service: Arc<Service<LoggingEngine>>,
    log: KeyLog,
    state: tempfile::TempDir,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(toml: &str) -> Running {
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let settings: Vec<Setting> = settings::from_file(&settings::File::parse(toml).unwrap());
    let config = Config {
        files_dir: state.path().to_path_buf(),
        max_loaded_tabs: None,
        relaunch: None,
        settings,
    };
    let log = KeyLog::default();
    let (service, token) = Service::with_config(LoggingEngine(log.clone()), config);
    let task = tokio::spawn(service.clone().serve(listener));
    let owner = Client::connect(&socket, &token).await.unwrap();
    Running {
        socket,
        owner,
        service,
        log,
        state,
        task,
    }
}

impl Running {
    async fn agent(&mut self) -> (Client, String) {
        let grant = self.owner.create_workspace().await.unwrap();
        let agent = Client::connect(&self.socket, &grant.token).await.unwrap();
        (agent, grant.workspace)
    }

    fn logged(&self, prefix: &str) -> Vec<String> {
        let log = self.log.lock().unwrap();
        log.iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn workflows(&self) -> PathBuf {
        self.state.path().join("workflows")
    }

    /// Writes a saved file by hand.
    fn write(&self, name: &str, steps: Value, variables: &[&str], secrets: &[&str]) {
        let file = json!({
            "version": 1,
            "name": name,
            "source": {"session": "w1", "from": "a", "to": "b"},
            "variables": variables,
            "secrets": secrets,
            "steps": steps,
        });
        std::fs::create_dir_all(self.workflows()).unwrap();
        std::fs::write(
            self.workflows().join(format!("{name}.json")),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
    }
}

async fn save(
    owner: &mut Client,
    session: &str,
    from: &str,
    to: &str,
    name: &str,
) -> clast_browser_sdk::Result<clast_browser_sdk::SavedWorkflow> {
    owner
        .automation()
        .journal_save(session, from, to, name, false)
        .await
}

fn code(error: Error) -> ErrorCode {
    error.code().expect("a service error")
}

async fn tab(agent: &mut Client, url: &str) -> Tab {
    let tab = agent.open_tab(Some(url)).await.unwrap();
    agent.snapshot(&tab).await.unwrap();
    tab
}

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

#[tokio::test]
async fn saves_a_run_with_candidates_variables_and_post_conditions_then_replays_it() {
    let mut service = start("[journal]\nfull_urls = 'on'\n").await;
    let (mut agent, session) = service.agent().await;
    let first = tab(&mut agent, "https://fixture.test/start").await;
    agent
        .pointer(
            &first,
            "e1",
            Gesture::Click { x: 0.5, y: 0.25 },
            Origin::Border,
            Unit::Frac,
        )
        .await
        .unwrap();
    agent.select_option(&first, "e1", "Large").await.unwrap();
    agent
        .navigate(&first, "https://fixture.test/next")
        .await
        .unwrap();
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let ids: Vec<_> = events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(events.len(), 4, "{ids:?}");

    let saved = service
        .owner
        .automation()
        .journal_save(&session, ids[0], ids[3], "checkout", false)
        .await
        .unwrap();
    assert_eq!(saved.steps, 4);
    assert_eq!(saved.variables, ["value_1"]);
    assert!(saved.secrets.is_empty());
    assert_eq!(
        Path::new(&saved.path),
        service.workflows().join("checkout.json")
    );
    let file: Value = serde_json::from_slice(&std::fs::read(&saved.path).unwrap()).unwrap();
    let candidates = json!([
        {"test_id": "fake-button"},
        {"role": "button", "name": "Fake button"}
    ]);
    assert_eq!(
        file,
        json!({
            "version": 1,
            "name": "checkout",
            "source": {"session": session, "from": ids[0], "to": ids[3]},
            "variables": ["value_1"],
            "secrets": [],
            "steps": [
                {"step": "navigate", "url": "https://fixture.test/start",
                 "post": {"url": "https://fixture.test/start"}},
                {"step": "pointer", "candidates": candidates,
                 "gesture": {"kind": "click", "x": 0.5, "y": 0.25},
                 "origin": "border", "unit": "frac",
                 "post": {"url": "https://fixture.test/start"}},
                {"step": "select_option", "candidates": candidates, "option": "{value_1}"},
                {"step": "navigate", "url": "https://fixture.test/next"}
            ]
        })
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions();
        assert_eq!(mode(&service.workflows()).mode() & 0o777, 0o700);
        assert_eq!(mode(Path::new(&saved.path)).mode() & 0o777, 0o600);
    }
    assert!(
        !std::fs::read_to_string(&saved.path)
            .unwrap()
            .contains("Large")
    );

    // The same name is kept unless forced.
    let again = service
        .owner
        .automation()
        .journal_save(&session, ids[0], ids[3], "checkout", false)
        .await
        .unwrap_err();
    assert_eq!(code(again), ErrorCode::BadRequest);
    service
        .owner
        .automation()
        .journal_save(&session, ids[0], ids[3], "checkout", true)
        .await
        .unwrap();

    // Replayed on a fresh tab with another value, without an agent.
    service.log.lock().unwrap().clear();
    let second = tab(&mut agent, "about:blank").await;
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&second),
            "checkout",
            vars(&[("value_1", "Medium")]),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(report.passed, 4);
    assert_eq!(report.url.as_deref(), Some("https://fixture.test/next"));
    let log = service.logged("select_option");
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].ends_with(" Medium"), "{log:?}");
    assert_eq!(service.logged("pointer").len(), 1);

    // The replay is journaled as one event, under the saved name.
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let last = events.last().unwrap();
    assert_eq!(
        (last.op.as_str(), last.name.as_deref()),
        ("run_saved", Some("checkout"))
    );
}

#[tokio::test]
async fn save_refuses_what_it_cannot_replay_and_names_the_event() {
    let mut service = start("[journal]\nfull_urls = 'on'\n").await;
    let (mut agent, session) = service.agent().await;
    let first = tab(&mut agent, "https://fixture.test/start").await;
    agent.select_option(&first, "e1", "Large").await.unwrap();
    agent
        .upload(
            &first,
            "e1",
            &[UploadSource {
                name: "a.txt".into(),
                mime: "text/plain".into(),
                bytes: b"x".to_vec(),
            }],
        )
        .await
        .unwrap();
    agent.press(&first, None, "a").await.unwrap();
    agent.press(&first, None, "Tab").await.unwrap();
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let id = |op: &str, n: usize| {
        events
            .iter()
            .filter(|e| e.op == op)
            .nth(n)
            .unwrap()
            .id
            .clone()
    };
    let (open, select) = (id("open_tab", 0), id("select_option", 0));
    let (upload, plain, named) = (id("upload", 0), id("press", 0), id("press", 1));
    let refused = |error: Error| {
        let Error::Service(body) = error else {
            panic!("{error:?}")
        };
        assert_eq!(body.code, ErrorCode::BadRequest);
        body.message
    };
    let message = refused(
        save(&mut service.owner, &session, &open, &upload, "a")
            .await
            .unwrap_err(),
    );
    assert!(
        message.contains(&upload) && message.contains("upload"),
        "{message}"
    );
    let message = refused(
        save(&mut service.owner, &session, &plain, &plain, "a")
            .await
            .unwrap_err(),
    );
    assert!(
        message.contains(&plain) && message.contains("key"),
        "{message}"
    );
    // Out of order, unknown ids and bad names.
    for (from, to, name) in [
        (&select, &open, "a"),
        (&open, &"nope".to_owned(), "a"),
        (&open, &select, "../a"),
        (&open, &select, "A"),
        (&open, &select, "-a"),
        (&open, &select, ""),
    ] {
        let error = save(&mut service.owner, &session, from, to, name)
            .await
            .unwrap_err();
        assert_eq!(code(error), ErrorCode::BadRequest, "{from} {to} {name:?}");
    }
    assert!(!service.workflows().exists());
    // A named key and an option are fine.
    for (from, to, name) in [(&select, &select, "option"), (&named, &named, "named-key")] {
        save(&mut service.owner, &session, from, to, name)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_navigate_recorded_as_an_origin_is_saved_as_a_url_variable() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    tab(&mut agent, "https://fixture.test/start").await;
    agent
        .navigate(&Tab("t1".into()), "https://fixture.test/second")
        .await
        .unwrap();
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let (first, last) = (&events[0].id, &events.last().unwrap().id);
    let saved = save(&mut service.owner, &session, first, last, "origin")
        .await
        .unwrap();
    // The two navigations are of one origin: one variable.
    assert_eq!(saved.variables, ["url_1"]);
    let file: Value = serde_json::from_slice(&std::fs::read(&saved.path).unwrap()).unwrap();
    assert_eq!(
        file["steps"][0],
        json!({"step": "navigate", "url": "{url_1}"})
    );

    // A replay names the URL; without it the run stops at the step.
    let page = agent.open_tab(None).await.unwrap();
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "origin",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let failed = report.failed.expect("a missing url stops the run");
    assert_eq!((failed.step, failed.error.code), (1, ErrorCode::BadRequest));
    assert!(failed.error.message.contains("url_1"), "{failed:?}");
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "origin",
            vars(&[("url_1", "https://fixture.test/elsewhere")]),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(
        report.url.as_deref(),
        Some("https://fixture.test/elsewhere")
    );
}

#[tokio::test]
async fn secrets_are_references_and_replayed_values_stay_redacted() {
    let mut service = start("[journal]\nfull_urls = 'on'\n").await;
    let (mut agent, session) = service.agent().await;
    let first = tab(&mut agent, "https://fixture.test/start").await;
    let steps: Vec<WorkflowStep> =
        serde_json::from_value(json!([{"step": "paste", "secret": "pw"}])).unwrap();
    let secrets = [("pw".to_owned(), SecretValue("hunter2".into()))].into();
    let report = agent
        .automation()
        .workflow_with_secrets(&first, steps, secrets)
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let last = &events.last().unwrap().id;
    let saved = service
        .owner
        .automation()
        .journal_save(&session, last, last, "login", false)
        .await
        .unwrap();
    assert_eq!(saved.secrets, ["secret_1"]);
    let text = std::fs::read_to_string(&saved.path).unwrap();
    assert!(
        !text.contains("hunter2") && text.contains(r#""secret": "secret_1""#),
        "{text}"
    );

    service.log.lock().unwrap().clear();
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&first),
            "login",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    let failed = report.failed.expect("the missing secret stops the run");
    assert_eq!(failed.step, 1);
    assert_eq!(failed.error.code, ErrorCode::BadRequest);
    assert!(failed.error.message.contains("secret_1"), "{failed:?}");
    assert!(service.logged("paste").is_empty());

    let secrets = [("secret_1".to_owned(), SecretValue("s3cret-new".into()))].into();
    let report = service
        .owner
        .automation()
        .run_saved(&session, Some(&first), "login", BTreeMap::new(), secrets)
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(service.logged("paste"), ["paste t1 s3cret-new"]);
    service.service.flush_journal().await;
    let day = std::fs::read_dir(service.state.path().join("journal"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal = std::fs::read_to_string(day).unwrap();
    assert!(!journal.contains("s3cret-new") && !journal.contains("hunter2"));
}

#[tokio::test]
async fn candidates_that_disagree_or_match_wrongly_stop_the_step_before_any_input() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    let click = |candidates: Value| {
        json!([{"step": "pointer", "candidates": candidates,
                "gesture": {"kind": "click", "x": 1, "y": 1}}])
    };
    let cases = [
        // Two candidates that each match one element, but not the same.
        (
            "disagree",
            json!([{"css": "button"}, {"css": "twin"}]),
            ErrorCode::AmbiguousMatch,
            "disagree",
        ),
        (
            "role-disagrees",
            json!([{"role": "button", "name": "Fake button"}, {"css": "twin"}]),
            ErrorCode::AmbiguousMatch,
            "disagree",
        ),
        // A stronger locator now matches two elements while a weaker one
        // still matches one: the page changed, so nothing is clicked.
        (
            "stronger-ambiguous",
            json!([{"css": "twins"}, {"css": "button"}]),
            ErrorCode::AmbiguousMatch,
            "stronger saved locator",
        ),
        // The page changed: the selector now matches several elements.
        (
            "ambiguous",
            json!([{"css": "twins"}]),
            ErrorCode::AmbiguousMatch,
            "more than one",
        ),
        (
            "gone",
            json!([{"css": "nothing"}, {"role": "button", "name": "Renamed"}]),
            ErrorCode::NoMatch,
            "no element",
        ),
    ];
    for (name, candidates, expected, words) in cases {
        service.write(name, click(candidates), &[], &[]);
        let report = service
            .owner
            .automation()
            .run_saved(
                &session,
                Some(&page),
                name,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let failed = report
            .failed
            .clone()
            .unwrap_or_else(|| panic!("{name}: {report:?}"));
        assert_eq!(failed.step, 1, "{name}");
        assert_eq!(failed.error.code, expected, "{name}");
        assert!(failed.error.message.contains(words), "{name}: {failed:?}");
        assert_eq!(report.passed, 0, "{name}");
        assert!(
            !report.evidence.is_empty(),
            "{name}: the receipt keeps evidence"
        );
    }
    assert!(service.logged("pointer").is_empty(), "{:?}", service.log);

    // The candidates agree, or one is blind: it acts on the one element.
    service.write(
        "agree",
        click(json!([
            {"test_id": "no-such-id"},
            {"css": "button"},
            {"role": "button", "name": "Fake button"}
        ])),
        &[],
        &[],
    );
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "agree",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(service.logged("pointer").len(), 1);
}

#[tokio::test]
async fn a_missing_variable_stops_at_its_step_after_the_earlier_ones_ran() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    service.write(
        "pick",
        json!([
            {"step": "paste", "text": "first"},
            {"step": "select_option", "candidates": [{"css": "button"}], "option": "{value_1}"},
            {"step": "paste", "text": "last"}
        ]),
        &["value_1"],
        &[],
    );
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "pick",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(report.passed, 1);
    let failed = report.failed.unwrap();
    assert_eq!((failed.step, failed.error.code), (2, ErrorCode::BadRequest));
    assert!(failed.error.message.contains("value_1"), "{failed:?}");
    assert_eq!(report.not_executed, [3]);
    assert_eq!(service.logged("paste"), ["paste t1 first"]);
    assert!(service.logged("select_option").is_empty());

    // A name the file does not list is refused before anything runs.
    let error = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "pick",
            vars(&[("value_9", "x")]),
            BTreeMap::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(code(error), ErrorCode::BadRequest);
    assert_eq!(service.logged("paste").len(), 1);
}

#[tokio::test]
async fn files_are_decoded_strictly() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    std::fs::create_dir_all(service.workflows()).unwrap();
    let write = |name: &str, file: Value| {
        std::fs::write(
            service.workflows().join(format!("{name}.json")),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
    };
    let base = |steps: Value| {
        json!({"version": 1, "name": "x", "source": {"session": "w1", "from": "a", "to": "b"},
               "variables": [], "secrets": [], "steps": steps})
    };
    write("newer", json!({"version": 2, "name": "newer"}));
    write("extra", {
        let mut file = base(json!([{"step": "sleep", "ms": 1}]));
        file["surprise"] = json!(true);
        file
    });
    write(
        "no-candidates",
        base(json!([{"step": "click", "selector": "button"}])),
    );
    write(
        "unknown-field",
        base(json!([{"step": "sleep", "ms": 1, "ref": "e1"}])),
    );
    write(
        "held",
        base(
            json!([{"step": "pointer", "candidates": [{"css": "button"}],
                     "gesture": {"kind": "down", "x": 1, "y": 1}}]),
        ),
    );
    write(
        "odd-candidate",
        base(json!([{"step": "click", "candidates": [{"css": "a", "role": "b"}]}])),
    );
    for name in [
        "newer",
        "extra",
        "no-candidates",
        "unknown-field",
        "held",
        "odd-candidate",
        "missing",
        "Bad_Name",
        "../x",
    ] {
        let error = service
            .owner
            .automation()
            .run_saved(
                &session,
                Some(&page),
                name,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(code(error), ErrorCode::BadRequest, "{name}");
    }
    assert!(service.logged("pointer").is_empty());
}

#[tokio::test]
async fn only_the_owner_replays_a_saved_workflow() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    service.write("quiet", json!([{"step": "sleep", "ms": 1}]), &[], &[]);
    let refused = agent
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "quiet",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(code(refused), ErrorCode::Forbidden);
    // The refusal is save's too.
    let save = agent
        .automation()
        .journal_save(&session, "a", "b", "x", false)
        .await;
    assert_eq!(code(save.unwrap_err()), ErrorCode::Forbidden);
    // The owner runs it in the session, on a new tab when none is named.
    let report = service
        .owner
        .automation()
        .run_saved(&session, None, "quiet", BTreeMap::new(), BTreeMap::new())
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(report.tab.as_deref(), Some("t2"));
    let error = service
        .owner
        .automation()
        .run_saved("w99", None, "quiet", BTreeMap::new(), BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(code(error), ErrorCode::UnknownSession);
}

#[tokio::test]
async fn the_replay_event_scrubs_its_name_like_any_typed_value() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    service.write(
        "sample-input",
        json!([{"step": "paste", "text": "{value_1}"}]),
        &["value_1"],
        &[],
    );
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "sample-input",
            vars(&[("value_1", "sample-input")]),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    service.service.flush_journal().await;
    let day = std::fs::read_dir(service.state.path().join("journal"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal = std::fs::read_to_string(day).unwrap();
    let last: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!(last["op"], "run_saved");
    assert_eq!(last["name"], "{value_1}", "{journal}");
    assert!(!journal.contains("sample-input"), "{journal}");
}

#[tokio::test]
async fn a_repeated_key_in_a_saved_file_is_refused() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    std::fs::create_dir_all(service.workflows()).unwrap();
    for (name, step) in [
        ("twice", r#"{"step":"sleep","ms":1,"ms":2}"#),
        (
            "nested",
            r#"{"step":"click","candidates":[{"css":"a","css":"b"}]}"#,
        ),
    ] {
        let file = format!(
            r#"{{"version":1,"name":"{name}","source":{{"session":"w1","from":"a","to":"b"}},"variables":[],"secrets":[],"steps":[{step}]}}"#
        );
        std::fs::write(service.workflows().join(format!("{name}.json")), file).unwrap();
        let error = service
            .owner
            .automation()
            .run_saved(
                &session,
                Some(&page),
                name,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .await
            .unwrap_err();
        let Error::Service(body) = error else {
            panic!("{error:?}")
        };
        assert_eq!(body.code, ErrorCode::BadRequest, "{name}");
        assert!(body.message.contains("duplicate"), "{}", body.message);
    }
}

#[tokio::test]
async fn a_workflows_directory_that_is_a_symlink_is_neither_read_nor_written() {
    let mut service = start("[journal]\nfull_urls = 'on'\n").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    service.write("real", json!([{"step": "sleep", "ms": 1}]), &[], &[]);
    let elsewhere = service.state.path().join("elsewhere");
    std::fs::rename(service.workflows(), &elsewhere).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, service.workflows()).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&elsewhere, service.workflows()).unwrap();
    let error = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "real",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(code(error), ErrorCode::BadRequest);
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let id = &events[0].id;
    assert!(
        save(&mut service.owner, &session, id, id, "fresh")
            .await
            .is_err()
    );
    assert!(!elsewhere.join("fresh.json").exists());
}

#[tokio::test]
async fn the_last_saved_step_waits_for_where_the_next_retained_event_acts() {
    let mut service = start("[journal]\nfull_urls = 'on'\n").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    agent
        .pointer(
            &page,
            "e1",
            Gesture::Click { x: 1.0, y: 1.0 },
            Origin::Content,
            Unit::Px,
        )
        .await
        .unwrap();
    agent.select_option(&page, "e1", "Large").await.unwrap();
    service.service.flush_journal().await;
    let (events, _) = service
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let ids: Vec<_> = events.iter().map(|e| e.id.clone()).collect();
    let saved = save(&mut service.owner, &session, &ids[0], &ids[1], "head")
        .await
        .unwrap();
    let file: Value = serde_json::from_slice(&std::fs::read(&saved.path).unwrap()).unwrap();
    assert_eq!(
        file["steps"][1]["post"],
        json!({"url": "https://fixture.test/start"}),
        "{file}"
    );
}

#[tokio::test]
async fn the_owner_reads_a_failed_replays_snapshot_with_its_session() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    service.write(
        "absent",
        json!([{"step": "assert", "text": "Absent"}]),
        &[],
        &[],
    );
    let report = service
        .owner
        .automation()
        .run_saved(
            &session,
            Some(&page),
            "absent",
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_some(), "{report:?}");
    let handle = &report
        .evidence
        .iter()
        .find(|e| e.kind == EvidenceKind::Snapshot)
        .expect("a snapshot was captured")
        .handle;
    let Evidence::Snapshot(snapshot) = service
        .owner
        .automation()
        .session_evidence(&session, handle)
        .await
        .unwrap()
    else {
        panic!("not a snapshot")
    };
    assert!(snapshot.content.text.contains("Fake button"));
    // Without a session the owner has no workspace to read from, and a
    // workspace token may not name one.
    assert!(service.owner.automation().evidence(handle).await.is_err());
    let refused = agent
        .automation()
        .session_evidence(&session, handle)
        .await
        .unwrap_err();
    assert_eq!(code(refused), ErrorCode::Forbidden);
    // Its own evidence stays readable by the workspace.
    assert!(agent.automation().evidence(handle).await.is_ok());
}

#[tokio::test]
async fn a_read_includes_the_action_that_just_finished() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    let page = tab(&mut agent, "https://fixture.test/start").await;
    for n in 1..=25 {
        agent.select_option(&page, "e1", "x").await.unwrap();
        // No flush of the writer in between: the read does it.
        let (events, _) = service
            .owner
            .automation()
            .journal_show(&session, None)
            .await
            .unwrap();
        assert_eq!(events.len(), n + 1, "after action {n}");
    }
    let days = service.owner.automation().journal_list().await.unwrap();
    assert_eq!(days[0].events, 26);
}
