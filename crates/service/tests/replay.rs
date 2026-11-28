//! Saved workflows through the public socket with the logging fake engine:
//! save from the journal, replay without an agent, and the stops that must
//! happen before any input.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clast_browser_engine::fake::{KeyLog, LoggingEngine};
use clast_browser_sdk::settings::{self, Setting};
use clast_browser_sdk::{
    Client, Error, ErrorCode, Gesture, Origin, SecretValue, Tab, Unit, UploadSource, WorkflowStep,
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
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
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
    owner.journal_save(session, from, to, name, false).await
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
    let (events, _) = service.owner.journal_show(&session, None).await.unwrap();
    let ids: Vec<_> = events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(events.len(), 4, "{ids:?}");

    let saved = service
        .owner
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
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(mode(&service.workflows()).mode() & 0o777, 0o700);
    assert_eq!(mode(Path::new(&saved.path)).mode() & 0o777, 0o600);
    assert!(
        !std::fs::read_to_string(&saved.path)
            .unwrap()
            .contains("Large")
    );

    // The same name is kept unless forced.
    let again = service
        .owner
        .journal_save(&session, ids[0], ids[3], "checkout", false)
        .await
        .unwrap_err();
    assert_eq!(code(again), ErrorCode::BadRequest);
    service
        .owner
        .journal_save(&session, ids[0], ids[3], "checkout", true)
        .await
        .unwrap();

    // Replayed on a fresh tab with another value, without an agent.
    service.log.lock().unwrap().clear();
    let second = tab(&mut agent, "about:blank").await;
    let report = agent
        .run_saved(
            &second,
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
    let (events, _) = service.owner.journal_show(&session, None).await.unwrap();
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
    let (events, _) = service.owner.journal_show(&session, None).await.unwrap();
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
async fn a_navigate_recorded_as_an_origin_asks_for_full_urls() {
    let mut service = start("").await;
    let (mut agent, session) = service.agent().await;
    tab(&mut agent, "https://fixture.test/start").await;
    service.service.flush_journal().await;
    let (events, _) = service.owner.journal_show(&session, None).await.unwrap();
    let id = &events[0].id;
    let error = service
        .owner
        .journal_save(&session, id, id, "origin", false)
        .await
        .unwrap_err();
    let Error::Service(body) = error else {
        panic!("{error:?}")
    };
    assert!(
        body.message.contains("journal.full_urls") && body.message.contains(id),
        "{}",
        body.message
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
        .workflow_with_secrets(&first, steps, secrets)
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    service.service.flush_journal().await;
    let (events, _) = service.owner.journal_show(&session, None).await.unwrap();
    let last = &events.last().unwrap().id;
    let saved = service
        .owner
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
    let report = agent
        .run_saved(&first, "login", BTreeMap::new(), BTreeMap::new())
        .await
        .unwrap();
    let failed = report.failed.expect("the missing secret stops the run");
    assert_eq!(failed.step, 1);
    assert_eq!(failed.error.code, ErrorCode::BadRequest);
    assert!(failed.error.message.contains("secret_1"), "{failed:?}");
    assert!(service.logged("paste").is_empty());

    let secrets = [("secret_1".to_owned(), SecretValue("s3cret-new".into()))].into();
    let report = agent
        .run_saved(&first, "login", BTreeMap::new(), secrets)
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
    let (mut agent, _) = service.agent().await;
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
        let report = agent
            .run_saved(&page, name, BTreeMap::new(), BTreeMap::new())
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
    let report = agent
        .run_saved(&page, "agree", BTreeMap::new(), BTreeMap::new())
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(service.logged("pointer").len(), 1);
}

#[tokio::test]
async fn a_missing_variable_stops_at_its_step_after_the_earlier_ones_ran() {
    let mut service = start("").await;
    let (mut agent, _) = service.agent().await;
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
    let report = agent
        .run_saved(&page, "pick", BTreeMap::new(), BTreeMap::new())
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
    let error = agent
        .run_saved(&page, "pick", vars(&[("value_9", "x")]), BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(code(error), ErrorCode::BadRequest);
    assert_eq!(service.logged("paste").len(), 1);
}

#[tokio::test]
async fn files_are_decoded_strictly() {
    let mut service = start("").await;
    let (mut agent, _) = service.agent().await;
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
        let error = agent
            .run_saved(&page, name, BTreeMap::new(), BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(code(error), ErrorCode::BadRequest, "{name}");
    }
    assert!(service.logged("pointer").is_empty());
}
