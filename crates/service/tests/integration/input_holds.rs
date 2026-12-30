//! #813: input ownership over the socket with the fake engine. An agent
//! leaves keys down and owns the tab's input; a second connection (another
//! agent) is refused before dispatch; a takeover, a picker, a disconnect or
//! the deadline ends the hold. What the engine saw is read from its key log.

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine_fake::{KeyLog, LoggingEngine};
use clast_browser_sdk::{
    Client, DialogKind, Error, ErrorCode, Event, Subscription, Tab, UploadSource, WorkflowStep,
    WorkspaceGrant,
};
use clast_browser_service::Service;
use serde_json::json;

struct Env {
    service: Arc<Service>,
    log: KeyLog,
    token: String,
    grant: WorkspaceGrant,
    socket: std::path::PathBuf,
    /// The tab the tests hold keys in.
    tab: Tab,
    /// A tab whose pick never ends by itself.
    pending: Tab,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let log = KeyLog::default();
    let (service, owner) = Service::new(LoggingEngine(log.clone()), dir.path().join("files"));
    service.set_auto_allow_join(false);
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let token = grant.token.clone();
    let mut setup = Client::connect(&socket, &token).await.unwrap();
    let tab = setup.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let pending = setup
        .open_tab(Some("http://fixture.test/pending"))
        .await
        .unwrap();
    Env {
        service,
        log,
        token,
        grant,
        socket,
        tab,
        pending,
        _dir: dir,
    }
}

impl Env {
    async fn client(&self) -> Client {
        Client::connect(&self.socket, &self.token).await.unwrap()
    }

    /// A connection with the workspace's host token: the person's app.
    async fn host(&self) -> Client {
        Client::connect(&self.socket, &self.grant.host_token)
            .await
            .unwrap()
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// Waits until the engine's log has `line`.
    async fn saw(&self, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.log().iter().any(|l| l == line) {
            assert!(
                Instant::now() < deadline,
                "the engine never saw {line:?}: {:?}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn code<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) -> Option<ErrorCode> {
    result.expect_err("the call ran").code()
}

fn steps(json: serde_json::Value) -> Vec<WorkflowStep> {
    serde_json::from_value(json).unwrap()
}

/// The next event `wanted` accepts.
async fn event(events: &mut Subscription, wanted: impl Fn(&Event) -> bool) -> Event {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .expect("an event in time")
            .unwrap()
            .expect("the stream is open");
        if wanted(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn a_hold_blocks_other_connections_input_but_not_reads_or_the_holders() {
    let env = start().await;
    let (mut holder, mut other) = (env.client().await, env.client().await);
    holder.key_down(&env.tab, "Shift").await.unwrap();
    holder.key_down(&env.tab, "a").await.unwrap();

    assert_eq!(
        code(other.key_down(&env.tab, "b").await),
        Some(ErrorCode::InputBusy)
    );
    assert_eq!(
        code(other.key_up(&env.tab, "Shift").await),
        Some(ErrorCode::InputBusy)
    );
    // Workflow input steps are refused per step; the fake has no input, so
    // the holder's own step gets as far as `unsupported`.
    let step = json!([{ "step": "click", "ref": "e1" }]);
    let failed = other
        .automation()
        .workflow(&env.tab, steps(step.clone()))
        .await;
    let failed = failed.unwrap().failed.expect("the step was refused");
    assert_eq!((failed.step, failed.error.code), (1, ErrorCode::InputBusy));
    let own = holder
        .automation()
        .workflow(&env.tab, steps(step))
        .await
        .unwrap();
    assert_eq!(own.failed.unwrap().error.code, ErrorCode::Unsupported);
    let read = json!([{ "step": "assert", "text": "Fake" }]);
    assert!(
        other
            .automation()
            .workflow(&env.tab, steps(read))
            .await
            .unwrap()
            .failed
            .is_none()
    );
    // Reads and other tabs are free.
    assert!(other.snapshot(&env.tab).await.is_ok());
    assert!(other.key_down(&env.pending, "b").await.is_ok());

    // The holder's own keys: a repeat and an unheld release are refused.
    assert_eq!(
        code(holder.key_down(&env.tab, "Shift").await),
        Some(ErrorCode::BadRequest)
    );
    assert_eq!(
        code(holder.key_up(&env.tab, "b").await),
        Some(ErrorCode::BadRequest)
    );
    assert_eq!(
        code(holder.key_down(&env.tab, "nope").await),
        Some(ErrorCode::BadRequest)
    );

    // The tab frees when the last key goes up.
    holder.key_up(&env.tab, "a").await.unwrap();
    assert_eq!(
        code(other.key_down(&env.tab, "b").await),
        Some(ErrorCode::InputBusy)
    );
    holder.key_up(&env.tab, "Shift").await.unwrap();
    other.key_down(&env.tab, "b").await.unwrap();
    let engine: Vec<_> = env.log().into_iter().filter(|l| l.contains("t1")).collect();
    assert_eq!(
        engine,
        [
            "key_down t1 ShiftLeft",
            "key_down t1 KeyA",
            "key_up t1 KeyA",
            "key_up t1 ShiftLeft",
            "key_down t1 KeyB",
        ]
    );
}

/// #820: choosing an option and pasting are input like any other.
#[tokio::test]
async fn a_hold_refuses_other_connections_select_option_and_paste() {
    let env = start().await;
    let (mut holder, mut other) = (env.client().await, env.client().await);
    holder.key_down(&env.tab, "Shift").await.unwrap();
    assert_eq!(
        code(other.select_option(&env.tab, "e1", "m").await),
        Some(ErrorCode::InputBusy)
    );
    assert_eq!(
        code(other.paste(&env.tab, None, "x").await),
        Some(ErrorCode::InputBusy)
    );
    holder.select_option(&env.tab, "e1", "m").await.unwrap();
    holder.paste(&env.tab, None, "x").await.unwrap();
    holder.key_up(&env.tab, "Shift").await.unwrap();
    other.paste(&env.tab, Some("e1"), "y").await.unwrap();
    let engine: Vec<_> = env.log().into_iter().filter(|l| l.contains("t1")).collect();
    assert_eq!(
        engine,
        [
            "key_down t1 ShiftLeft",
            "select_option t1 e1 m",
            "paste t1 x",
            "key_up t1 ShiftLeft",
            "paste t1 y",
        ]
    );
}

/// #820: a refused commit keeps its files staged in the service, and the
/// SDK discards them, so the workspace's 100 MB of staging is free again.
#[tokio::test]
async fn a_refused_upload_frees_its_staging() {
    let env = start().await;
    // Staging 100 MB can outlast the usual 30 s hold on a loaded machine.
    env.service.set_hold_timeout(Duration::from_secs(600));
    let (mut holder, mut other) = (env.client().await, env.client().await);
    let full = |name: &str| UploadSource {
        name: name.into(),
        mime: String::new(),
        bytes: vec![b'x'; clast_browser_sdk::MAX_UPLOAD_BYTES as usize],
    };
    holder.key_down(&env.tab, "Shift").await.unwrap();
    let two = [full("a.bin"), full("b.bin")];
    assert_eq!(
        code(other.upload(&env.tab, "e1", &two).await),
        Some(ErrorCode::InputBusy)
    );
    holder.key_up(&env.tab, "Shift").await.unwrap();
    other
        .upload(&env.tab, "e1", &[full("c.bin")])
        .await
        .unwrap();
}

/// #820: an upload is input too, and its contents arrive whole across
/// chunks: 1.2 MB is three of them.
#[tokio::test]
async fn a_hold_refuses_other_connections_upload_and_chunks_arrive_whole() {
    let env = start().await;
    let (mut holder, mut other) = (env.client().await, env.client().await);
    let text: String = (0..1_200_000)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let file = |name: &str, text: &str| UploadSource {
        name: name.into(),
        mime: "text/plain".into(),
        bytes: text.as_bytes().to_vec(),
    };
    holder.key_down(&env.tab, "Shift").await.unwrap();
    assert_eq!(
        code(other.upload(&env.tab, "e1", &[file("a.txt", "a")]).await),
        Some(ErrorCode::InputBusy)
    );
    holder
        .upload(&env.tab, "e1", &[file("big.txt", &text)])
        .await
        .unwrap();
    holder.key_up(&env.tab, "Shift").await.unwrap();
    let two = [file("a.txt", "a"), file("b.txt", "b")];
    // The action id goes with the commit, not the staging calls before it.
    let action = clast_browser_sdk::new_action_id();
    other.set_action(action.clone());
    other.upload(&env.tab, "e1", &two).await.unwrap();
    let receipt = holder.automation().receipt(&action).await.unwrap();
    assert_eq!(receipt.state, clast_browser_sdk::ReceiptState::Done);
    // An upload refused locally sends nothing, and its id goes with it
    // instead of riding on the next request.
    let refused = clast_browser_sdk::new_action_id();
    other.set_action(refused.clone());
    let many: Vec<_> = (0..=clast_browser_protocol::MAX_UPLOAD_FILES)
        .map(|i| file(&format!("{i}.txt"), "x"))
        .collect();
    assert!(other.upload(&env.tab, "e1", &many).await.is_err());
    let receipt = other.automation().receipt(&refused).await.unwrap();
    assert_eq!(receipt.state, clast_browser_sdk::ReceiptState::NotFound);
    let engine: Vec<_> = env.log().into_iter().filter(|l| l.contains("t1")).collect();
    assert_eq!(
        engine,
        [
            "key_down t1 ShiftLeft".to_owned(),
            format!("upload t1 e1 big.txt:text/plain:{text}"),
            "key_up t1 ShiftLeft".to_owned(),
            "upload t1 e1 a.txt:text/plain:a,b.txt:text/plain:b".to_owned(),
        ]
    );
}

/// #820: a dialog refuses every connection's changes, and only its answer
/// gets through; the answer still obeys a hold.
#[tokio::test]
async fn a_dialog_refuses_changes_but_not_its_answer() {
    let env = start().await;
    let (mut opener, mut other) = (env.client().await, env.client().await);
    // The fake's page at this URL opens an alert on Enter.
    let tab = opener
        .open_tab(Some("http://fixture.test/dialog"))
        .await
        .unwrap();
    let Err(Error::DialogOpened(dialog)) = opener.press(&tab, None, "Enter").await else {
        panic!("the press opened a dialog")
    };
    assert_eq!(dialog.kind, DialogKind::Alert);
    assert_eq!(dialog.message.text, "pressed Enter");

    // Nobody changes the tab meanwhile, whoever opened it.
    for refused in [
        code(other.press(&tab, None, "a").await),
        code(opener.press(&tab, None, "a").await),
        code(other.paste(&tab, None, "x").await),
        code(other.select_option(&tab, "e1", "m").await),
        code(other.navigate(&tab, "http://fixture.test/b").await),
        code(other.key_down(&tab, "Shift").await),
        code(
            other
                .automation()
                .workflow(&tab, steps(json!([{ "step": "press", "key": "a" }])))
                .await,
        ),
    ] {
        assert_eq!(refused, Some(ErrorCode::DialogOpen));
    }
    let err = other.press(&tab, None, "a").await.unwrap_err();
    assert!(err.to_string().contains("pressed Enter"), "{err}");
    // Reads and other tabs are untouched.
    other.snapshot(&tab).await.unwrap();
    other.paste(&env.tab, None, "elsewhere").await.unwrap();

    other.answer_dialog(&tab, false, None).await.unwrap();
    assert_eq!(
        code(other.answer_dialog(&tab, true, None).await),
        Some(ErrorCode::NoDialog)
    );
    opener.press(&tab, None, "b").await.unwrap();
    let engine: Vec<_> = env.log().into_iter().filter(|l| l.contains("t3")).collect();
    assert_eq!(
        engine,
        ["press t3 Enter", "answer_dialog t3 dismiss", "press t3 b"]
    );
}

/// The answer is input like the rest: another connection's hold refuses it.
#[tokio::test]
async fn a_hold_refuses_another_connections_answer_to_a_dialog() {
    let env = start().await;
    let (mut holder, mut other) = (env.client().await, env.client().await);
    let tab = holder
        .open_tab(Some("http://fixture.test/dialog"))
        .await
        .unwrap();
    holder.key_down(&tab, "Shift").await.unwrap();
    // A hold cannot start under a dialog, so the holder's own press opens it.
    holder.press(&tab, None, "Enter").await.unwrap_err();
    assert_eq!(
        code(other.answer_dialog(&tab, true, Some("ok")).await),
        Some(ErrorCode::InputBusy)
    );
    holder.answer_dialog(&tab, true, Some("ok")).await.unwrap();
    assert!(
        env.log().contains(&"answer_dialog t3 accept ok".to_owned()),
        "{:?}",
        env.log()
    );
}

/// #819: the newer input steps, waits and reads in one workflow; an
/// optional step that fails is skipped, and the steps after a failure are
/// listed as not run.
#[tokio::test]
async fn a_workflow_skips_optional_steps_and_names_the_ones_it_never_ran() {
    let env = start().await;
    let mut ws = env.client().await;
    let tab = &env.tab;
    let report = ws
        .automation()
        .workflow(
            tab,
            steps(json!([
                { "step": "select_option", "selector": "button", "option": "red" },
                { "step": "paste", "text": "hi" },
                { "step": "press", "selector": "#banner-close", "key": "Enter", "optional": true },
                { "step": "extract", "selector": "button" },
                { "step": "wait", "url": "fixture.test/a", "timeout_ms": 1000 },
                { "step": "assert", "gone": { "selector": "#banner-close" } },
                { "step": "sleep", "ms": 10 },
                { "step": "assert", "url": "elsewhere" },
                { "step": "paste", "text": "never" },
            ])),
        )
        .await
        .unwrap();
    assert_eq!(report.passed, 6, "{report:?}");
    let [skipped] = &report.skipped[..] else {
        panic!("{report:?}")
    };
    assert_eq!((skipped.step, skipped.error.code), (3, ErrorCode::NoMatch));
    let failed = report.failed.clone().expect("the url assertion fails");
    assert_eq!(
        (failed.step, failed.error.code),
        (8, ErrorCode::AssertionFailed)
    );
    assert_eq!(report.not_executed, [9]);
    let [read] = &report.extracted[..] else {
        panic!("{report:?}")
    };
    assert_eq!((read.step, read.text.text.as_str()), (4, "Fake button"));
    assert_eq!(read.text.origin, "http://fixture.test");
    let engine: Vec<_> = env
        .log()
        .into_iter()
        .filter(|l| l.contains(&format!(" {} ", tab.0)))
        .collect();
    assert_eq!(
        engine.len(),
        2,
        "select and paste ran, the last paste did not: {engine:?}"
    );
    assert!(engine[0].starts_with("select_option ") && engine[0].ends_with(" red"));
    assert_eq!(engine[1], format!("paste {} hi", tab.0));

    // A sleep over the cap makes the whole workflow a bad request.
    let long = steps(json!([
        { "step": "paste", "text": "x" },
        { "step": "sleep", "ms": 5001 },
    ]));
    let err = ws.automation().workflow(tab, long).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
    assert!(!env.log().iter().any(|l| l.ends_with(" x")));
}

/// #819, #812 R18: a step sends a secret's value to the engine, and the
/// report, the dialog it opened, its event and the evidence fetched later
/// show `[secret]` where the page echoed it.
#[tokio::test]
async fn a_workflow_never_shows_its_secrets() {
    use clast_browser_sdk::{Evidence, EvidenceKind, SecretValue};
    let env = start().await;
    let mut events = env.client().await.subscribe().await.unwrap();
    let mut ws = env.client().await;
    let secrets = |value: &str| {
        [("pw".to_owned(), SecretValue(value.to_owned()))]
            .into_iter()
            .collect()
    };
    // The fake page shows "Fake button" and its dialog says "pressed Enter":
    // with those as the secrets, the page echoes them.
    let report = ws
        .automation()
        .workflow_with_secrets(
            &env.tab,
            steps(json!([
                { "step": "paste", "secret": "pw" },
                { "step": "extract", "selector": "button" },
                { "step": "assert", "text": "nowhere" },
            ])),
            secrets("Fake button"),
        )
        .await
        .unwrap();
    assert!(
        env.log()
            .contains(&format!("paste {} Fake button", env.tab.0))
    );
    assert_eq!(report.extracted[0].text.text, "[secret]");
    assert!(
        report
            .evidence
            .iter()
            .all(|e| e.kind == EvidenceKind::Snapshot),
        "no screenshot: {report:?}"
    );
    let Evidence::Snapshot(snap) = ws
        .automation()
        .evidence(&report.evidence[0].handle)
        .await
        .unwrap()
    else {
        panic!("a snapshot")
    };
    assert!(
        snap.content.text.contains("[secret]") && !snap.content.text.contains("Fake button"),
        "{}",
        snap.content.text
    );
    assert!(!format!("{report:?}").contains("Fake button"), "{report:?}");

    let tab = ws
        .open_tab(Some("http://fixture.test/dialog"))
        .await
        .unwrap();
    let action = clast_browser_sdk::new_action_id();
    ws.set_action(action.clone());
    let report = ws
        .automation()
        .workflow_with_secrets(
            &tab,
            steps(json!([{ "step": "press", "key": "Enter" }])),
            secrets("pressed Enter"),
        )
        .await
        .unwrap();
    let failed = report.failed.expect("stopped at the dialog");
    assert_eq!(failed.error.code, ErrorCode::DialogOpen);
    assert!(
        failed.error.message.contains("[secret]") && !failed.error.message.contains("pressed"),
        "{}",
        failed.error.message
    );
    // Its receipt keeps the step's error as redacted, and a step that
    // opened a dialog is no refusal before dispatch.
    let receipt = env
        .client()
        .await
        .automation()
        .receipt(&action)
        .await
        .unwrap();
    assert_eq!(receipt.state, clast_browser_sdk::ReceiptState::Failed);
    assert!(
        receipt.dialog_open && !receipt.before_dispatch,
        "{receipt:?}"
    );
    assert_eq!(receipt.error.as_ref(), Some(&failed.error));
    let Event::DialogOpened { dialog, .. } =
        event(&mut events, |e| matches!(e, Event::DialogOpened { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(dialog.message.text, "[secret]");
    // A retry while the dialog is open is refused before any step runs,
    // and the refusal names the dialog without the value.
    let err = ws
        .automation()
        .workflow_with_secrets(
            &tab,
            steps(json!([{ "step": "press", "key": "a" }])),
            secrets("pressed Enter"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("[secret]") && !message.contains("pressed Enter"),
        "{message}"
    );

    // A step naming a secret the workflow lacks runs nothing.
    let err = ws
        .automation()
        .workflow_with_secrets(
            &env.tab,
            steps(json!([{ "step": "fill", "selector": "button", "secret": "other" }])),
            secrets("x"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
}

/// #820: a workflow stops at the step that opens a dialog and reports it.
#[tokio::test]
async fn a_workflow_stops_at_a_step_that_opens_a_dialog() {
    let env = start().await;
    let mut ws = env.client().await;
    let tab = ws
        .open_tab(Some("http://fixture.test/dialog"))
        .await
        .unwrap();
    let report = ws
        .automation()
        .workflow(
            &tab,
            steps(json!([
                { "step": "press", "key": "a" },
                { "step": "press", "key": "Enter" },
                { "step": "press", "key": "b" },
            ])),
        )
        .await
        .unwrap();
    assert_eq!(report.passed, 1);
    let failed = report.failed.expect("stopped at the dialog");
    assert_eq!((failed.step, failed.error.code), (2, ErrorCode::DialogOpen));
    assert!(failed.error.message.contains("pressed Enter"), "{failed:?}");
    let engine: Vec<_> = env.log().into_iter().filter(|l| l.contains("t3")).collect();
    assert_eq!(engine, ["press t3 a", "press t3 Enter"]);
}

#[tokio::test]
async fn a_held_modifier_makes_a_clipboard_chord_a_bad_request() {
    let env = start().await;
    let mut holder = env.client().await;
    holder.key_down(&env.tab, "Meta").await.unwrap();
    assert_eq!(
        code(holder.key_down(&env.tab, "c").await),
        Some(ErrorCode::BadRequest)
    );
    holder.key_down(&env.tab, "a").await.unwrap();
    holder.key_up(&env.tab, "Meta").await.unwrap();
    holder.key_up(&env.tab, "a").await.unwrap();
    assert!(!env.log().iter().any(|l| l.contains("KeyC")));
}

#[tokio::test]
async fn a_hold_ends_after_its_holders_last_key_input() {
    let env = start().await;
    env.service.set_hold_timeout(Duration::from_millis(800));
    let (mut holder, mut other) = (env.client().await, env.client().await);
    holder.key_down(&env.tab, "Shift").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Measured from the last input, not the first: 1 s after the first key,
    // 500 ms after the second.
    holder.key_down(&env.tab, "a").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        code(other.key_down(&env.tab, "b").await),
        Some(ErrorCode::InputBusy)
    );
    env.saw("release_keys t1 KeyA ShiftLeft").await;
    other.key_down(&env.tab, "b").await.unwrap();
}

#[tokio::test]
async fn a_disconnect_releases_the_holders_keys() {
    let env = start().await;
    let mut other = env.client().await;
    let mut holder = env.client().await;
    holder.key_down(&env.tab, "Control").await.unwrap();
    drop(holder);
    env.saw("release_keys t1 ControlLeft").await;
    other.key_down(&env.tab, "b").await.unwrap();
}

#[tokio::test]
async fn revoking_a_grant_releases_the_keys_its_connection_holds() {
    let env = start().await;
    let mut requests = Client::connect(&env.socket, &env.grant.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut host = Client::connect(&env.socket, &env.grant.host_token)
        .await
        .unwrap();
    host.browser()
        .set_joinable(Some("Clast Browser"))
        .await
        .unwrap();
    let (socket, workspace) = (env.socket.clone(), env.grant.workspace.clone());
    let asking = tokio::spawn(async move {
        Client::pair(&socket)
            .await?
            .request_join(&workspace, "agent")
            .await
    });
    let request = match event(&mut requests, |e| matches!(e, Event::JoinRequested { .. })).await {
        Event::JoinRequested { request, .. } => request,
        _ => unreachable!(),
    };
    host.browser().answer_join(request, true).await.unwrap();
    let joined = asking.await.unwrap().unwrap();
    let mut agent = Client::connect(&env.socket, &joined.token).await.unwrap();
    agent.key_down(&env.tab, "Shift").await.unwrap();
    let mut other = env.client().await;
    assert_eq!(
        code(other.key_down(&env.tab, "b").await),
        Some(ErrorCode::InputBusy)
    );

    host.browser()
        .revoke_grant(None, &joined.grant)
        .await
        .unwrap();
    env.saw("release_keys t1 ShiftLeft").await;
    other.key_down(&env.tab, "b").await.unwrap();
}

#[tokio::test]
async fn a_takeover_releases_held_keys_before_the_lease_starts() {
    let env = start().await;
    let mut events = env.client().await.subscribe().await.unwrap();
    let (mut holder, mut person) = (env.client().await, env.host().await);
    holder.key_down(&env.tab, "Shift").await.unwrap();
    holder.key_down(&env.tab, "a").await.unwrap();

    person.browser().take_over(&env.tab).await.unwrap();
    let taken = event(&mut events, |e| matches!(e, Event::TakenOver { .. })).await;
    assert_eq!(
        taken,
        Event::TakenOver {
            tab: env.tab.0.clone()
        }
    );
    // The event is sent after the release: the log has it by now.
    let log = env.log();
    assert_eq!(log.last().unwrap(), "release_keys t1 KeyA ShiftLeft");
    // The holder's keys are gone, and the person owns the tab.
    assert_eq!(
        code(holder.key_up(&env.tab, "a").await),
        Some(ErrorCode::UnderHumanControl)
    );
    person.browser().hand_back(&env.tab).await.unwrap();
    holder.key_down(&env.tab, "b").await.unwrap();
}

#[tokio::test]
async fn an_armed_picker_releases_holds_and_refuses_agent_input_until_it_ends() {
    let env = start().await;
    let mut events = env.client().await.subscribe().await.unwrap();
    let (mut agent, mut person) = (env.client().await, env.client().await);
    agent.key_down(&env.pending, "Shift").await.unwrap();

    person.pick_start(&env.pending).await.unwrap();
    assert_eq!(env.log().last().unwrap(), "release_keys t2 ShiftLeft");
    assert_eq!(
        code(agent.key_down(&env.pending, "a").await),
        Some(ErrorCode::PickerActive)
    );
    let step = json!([{ "step": "type", "ref": "e1", "text": "x" }]);
    let report = agent
        .automation()
        .workflow(&env.pending, steps(step))
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::PickerActive);
    // Reads work, and the person who armed it keeps their own input.
    assert!(agent.snapshot(&env.pending).await.is_ok());
    person.key_down(&env.pending, "b").await.unwrap();
    person.key_up(&env.pending, "b").await.unwrap();

    person.pick_cancel(&env.pending).await.unwrap();
    event(&mut events, |e| matches!(e, Event::PickCancelled { .. })).await;
    agent.key_down(&env.pending, "a").await.unwrap();

    // A pick that completes ends the refusal too; the fake picks at once.
    person.pick_start(&env.tab).await.unwrap();
    event(&mut events, |e| matches!(e, Event::Picked { .. })).await;
    agent.key_down(&env.tab, "a").await.unwrap();
}

#[tokio::test]
async fn a_refused_second_pick_does_not_take_the_first_ones_ownership() {
    let env = start().await;
    let (mut first, mut second) = (env.client().await, env.client().await);
    first.pick_start(&env.pending).await.unwrap();
    let busy = second.pick_start(&env.pending).await;
    assert_eq!(code(busy), Some(ErrorCode::Busy));

    // The first still owns the picker: its input runs, the second's does not.
    first.key_down(&env.pending, "b").await.unwrap();
    assert_eq!(
        code(second.key_up(&env.pending, "b").await),
        Some(ErrorCode::PickerActive)
    );
    first.key_up(&env.pending, "b").await.unwrap();
    assert_eq!(
        code(second.key_down(&env.pending, "a").await),
        Some(ErrorCode::PickerActive)
    );
}

/// An expiry that comes while the holder's next key is still on its way to
/// the engine waits for it, and then releases it too.
#[tokio::test]
async fn an_expiry_never_leaves_an_in_flight_key_down_untracked() {
    let env = start().await;
    env.service.set_hold_timeout(Duration::from_millis(150));
    let (mut holder, mut other) = (env.client().await, env.client().await);
    holder.key_down(&env.tab, "Shift").await.unwrap();
    other
        .navigate(&env.tab, "http://fixture.test/stall")
        .await
        .unwrap();
    let tab = env.tab.clone();
    let pressing = tokio::spawn(async move { holder.key_down(&tab, "a").await });

    // Long past the deadline, the press is still stuck in the engine and the
    // expiry has not released anything under it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!pressing.is_finished());
    assert!(!env.log().iter().any(|l| l.starts_with("release_keys")));

    other
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    pressing.await.unwrap().unwrap();
    env.saw("release_keys t1 KeyA ShiftLeft").await;
    assert_eq!(
        env.log(),
        [
            "key_down t1 ShiftLeft",
            "key_down t1 KeyA",
            "release_keys t1 KeyA ShiftLeft",
        ]
    );
}

/// The log's lines that are not key holds or releases.
fn presses(env: &Env) -> Vec<String> {
    env.log()
        .into_iter()
        .filter(|l| l.starts_with("press"))
        .collect()
}

#[tokio::test]
async fn a_held_modifier_cannot_turn_a_press_into_a_refused_chord() {
    let env = start().await;
    let mut agent = env.client().await;
    let press = |key: &'static str| steps(json!([{ "step": "press", "key": key }]));

    agent.key_down(&env.tab, "Control").await.unwrap();
    assert_eq!(
        code(agent.press(&env.tab, None, "v").await),
        Some(ErrorCode::BadRequest)
    );
    agent.key_up(&env.tab, "Control").await.unwrap();

    agent.key_down(&env.tab, "Shift").await.unwrap();
    for refused in ["Delete", "1"] {
        assert_eq!(
            code(agent.press(&env.tab, None, refused).await),
            Some(ErrorCode::BadRequest),
            "{refused}"
        );
    }
    agent.key_up(&env.tab, "Shift").await.unwrap();

    // The same through a workflow step, which fails before dispatch.
    agent.key_down(&env.tab, "Meta").await.unwrap();
    let report = agent
        .automation()
        .workflow(&env.tab, press("c"))
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::BadRequest);
    // Chords that stay legal with the modifier still go through.
    agent.press(&env.tab, None, "a").await.unwrap();
    assert_eq!(presses(&env), ["press t1 a"], "nothing else was dispatched");
}

#[tokio::test]
async fn a_press_of_a_key_the_holder_holds_is_refused() {
    let env = start().await;
    let mut agent = env.client().await;
    agent.key_down(&env.tab, "ArrowDown").await.unwrap();
    assert_eq!(
        code(agent.press(&env.tab, None, "ArrowDown").await),
        Some(ErrorCode::BadRequest)
    );
    agent.press(&env.tab, None, "ArrowUp").await.unwrap();
    assert_eq!(presses(&env), ["press t1 ArrowUp"]);
}

/// A key press that waits on the tab's gate while a takeover runs finds the
/// lease when it gets in, and presses nothing.
#[tokio::test]
async fn a_key_down_queued_behind_a_takeover_does_not_hold_the_tab() {
    let env = start().await;
    let (mut person, mut agent, mut other) =
        (env.host().await, env.client().await, env.client().await);
    other
        .navigate(&env.tab, "http://fixture.test/slowlist")
        .await
        .unwrap();
    let tab = env.tab.clone();
    let taking =
        tokio::spawn(async move { person.browser().take_over(&tab).await.map(|()| person) });
    // The takeover is stuck listing tabs, with the gate held.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let tab = env.tab.clone();
    let pressing = tokio::spawn(async move { agent.key_down(&tab, "a").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!taking.is_finished() && !pressing.is_finished());

    other
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    let _person = taking.await.unwrap().unwrap();
    assert_eq!(
        code(pressing.await.unwrap()),
        Some(ErrorCode::UnderHumanControl)
    );
    assert!(env.log().is_empty(), "{:?}", env.log());
}

/// Direct input that waits on the tab's gate while a takeover runs finds the
/// lease when it gets in, and dispatches nothing.
#[tokio::test]
async fn a_press_queued_behind_a_takeover_presses_nothing() {
    let env = start().await;
    let (mut person, mut agent, mut other) =
        (env.host().await, env.client().await, env.client().await);
    other
        .navigate(&env.tab, "http://fixture.test/slowlist")
        .await
        .unwrap();
    let tab = env.tab.clone();
    let taking =
        tokio::spawn(async move { person.browser().take_over(&tab).await.map(|()| person) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let tab = env.tab.clone();
    agent.set_action("press");
    let pressing = tokio::spawn(async move { agent.press(&tab, None, "a").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!taking.is_finished() && !pressing.is_finished());

    other
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    let _person = taking.await.unwrap().unwrap();
    assert_eq!(
        code(pressing.await.unwrap()),
        Some(ErrorCode::UnderHumanControl)
    );
    assert!(presses(&env).is_empty(), "{:?}", env.log());
    let receipt = other.automation().receipt("press").await.unwrap();
    assert!(receipt.before_dispatch, "{receipt:?}");
}

/// A pick start that waits on the tab's gate while a takeover runs finds the
/// lease when it gets in, and starts nothing.
#[tokio::test]
async fn a_pick_start_queued_behind_a_takeover_starts_nothing() {
    let env = start().await;
    let (mut person, mut agent, mut other) =
        (env.host().await, env.client().await, env.client().await);
    other
        .navigate(&env.pending, "http://fixture.test/pending-slowlist")
        .await
        .unwrap();
    let tab = env.pending.clone();
    let taking =
        tokio::spawn(async move { person.browser().take_over(&tab).await.map(|()| person) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let tab = env.pending.clone();
    agent.set_action("pick");
    let picking = tokio::spawn(async move { agent.pick_start(&tab).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!taking.is_finished() && !picking.is_finished());

    other
        .navigate(&env.pending, "http://fixture.test/pending")
        .await
        .unwrap();
    let mut person = taking.await.unwrap().unwrap();
    assert_eq!(
        code(picking.await.unwrap()),
        Some(ErrorCode::UnderHumanControl)
    );
    // It could have stopped a drag before it waited.
    let receipt = other.automation().receipt("pick").await.unwrap();
    assert!(!receipt.before_dispatch, "{receipt:?}");
    // No pick runs: the person can start their own.
    person.pick_start(&env.pending).await.unwrap();
}

/// A second pick start is refused before it releases anyone's keys: the
/// picker's owner keeps its hold.
#[tokio::test]
async fn a_refused_second_pick_leaves_the_owners_keys_down() {
    let env = start().await;
    let (mut first, mut second) = (env.client().await, env.client().await);
    first.pick_start(&env.pending).await.unwrap();
    first.key_down(&env.pending, "Shift").await.unwrap();
    assert_eq!(
        code(second.pick_start(&env.pending).await),
        Some(ErrorCode::Busy)
    );
    assert_eq!(env.log(), ["key_down t2 ShiftLeft"], "nothing was released");
    first.key_up(&env.pending, "Shift").await.unwrap();
}

/// A workflow press whose target resolves slowly runs its check and its
/// dispatch together: a key hold claimed meanwhile waits for it.
#[tokio::test]
async fn a_slow_workflow_press_is_not_merged_with_a_hold_claimed_meanwhile() {
    let env = start().await;
    let (mut agent, mut other, mut mover) =
        (env.client().await, env.client().await, env.client().await);
    mover
        .navigate(&env.tab, "http://fixture.test/slowlocate")
        .await
        .unwrap();
    let tab = env.tab.clone();
    let running = tokio::spawn(async move {
        let step = json!([{ "step": "press", "selector": "button", "key": "v" }]);
        agent.automation().workflow(&tab, steps(step)).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let tab = env.tab.clone();
    let claiming = tokio::spawn(async move { other.key_down(&tab, "Control").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!running.is_finished() && !claiming.is_finished());
    assert!(env.log().is_empty(), "{:?}", env.log());

    mover
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    let report = running.await.unwrap().unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    claiming.await.unwrap().unwrap();
    // The press went first, with nothing held; Control came after it.
    assert_eq!(env.log(), ["press t1 v", "key_down t1 ControlLeft"]);
}

/// A pick whose requester disconnects mid-start, and then fails to start,
/// leaves the tab free of the picker.
#[tokio::test]
async fn a_pick_start_dropped_midway_and_failed_leaves_no_picker() {
    let env = start().await;
    let (mut mover, mut agent) = (env.client().await, env.client().await);
    mover
        .navigate(&env.tab, "http://fixture.test/slowpick")
        .await
        .unwrap();
    let (tab, mut person) = (env.tab.clone(), env.client().await);
    let starting = tokio::spawn(async move { person.pick_start(&tab).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    starting.abort();
    let _ = starting.await;
    mover
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Err(e) = agent.key_down(&env.tab, "a").await {
        assert_eq!(e.code(), Some(ErrorCode::PickerActive), "{e}");
        assert!(Instant::now() < deadline, "the tab stayed picker_active");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The connection that armed a picker is its owner: when it goes, the pick
/// is cancelled and agent input is allowed again.
#[tokio::test]
async fn a_pick_ends_with_the_connection_that_armed_it() {
    let env = start().await;
    let (mut person, mut agent) = (env.client().await, env.client().await);
    let mut events = env.client().await.subscribe().await.unwrap();
    person.pick_start(&env.pending).await.unwrap();
    assert_eq!(
        code(agent.key_down(&env.pending, "a").await),
        Some(ErrorCode::PickerActive)
    );
    drop(person);
    event(&mut events, |e| matches!(e, Event::PickCancelled { .. })).await;
    agent.key_down(&env.pending, "a").await.unwrap();
}

/// Taking a tab its connection already holds again keeps that connection's
/// keys down.
#[tokio::test]
async fn retaking_a_held_tab_keeps_the_holders_keys_down() {
    let env = start().await;
    let mut person = env.host().await;
    person.browser().take_over(&env.tab).await.unwrap();
    person.key_down(&env.tab, "Shift").await.unwrap();
    person.browser().take_over(&env.tab).await.unwrap();
    assert_eq!(env.log(), ["key_down t1 ShiftLeft"], "nothing was released");
    person.key_up(&env.tab, "Shift").await.unwrap();
}

/// A refused takeover does not interrupt the lease holder's keys.
#[tokio::test]
async fn a_refused_takeover_leaves_the_lease_holders_keys_down() {
    let env = start().await;
    // Two host connections: only a host may take over, and the second is
    // refused because the first holds the lease.
    let (mut person, mut other) = (env.host().await, env.host().await);
    person.browser().take_over(&env.tab).await.unwrap();
    person.key_down(&env.tab, "Shift").await.unwrap();
    assert_eq!(
        code(other.browser().take_over(&env.tab).await),
        Some(ErrorCode::UnderHumanControl)
    );
    assert_eq!(env.log(), ["key_down t1 ShiftLeft"], "nothing was released");
    person.key_up(&env.tab, "Shift").await.unwrap();
}

/// A drag along `points` x positions (y 0) on `e1`, as a gesture.
fn drag(points: impl IntoIterator<Item = f64>) -> clast_browser_sdk::Gesture {
    clast_browser_sdk::Gesture::Drag {
        path: points.into_iter().map(|x| [x, 0.0]).collect(),
    }
}

/// The pointer lines of the engine's log, in order.
fn pointer_lines(env: &Env) -> Vec<String> {
    env.log()
        .into_iter()
        .filter(|l| l.starts_with("pointer"))
        .collect()
}

/// #817: a takeover stops a drag after the event in flight, the button
/// goes up before the person's lease starts, and the drag answers
/// `interrupted`; the rest of its path never runs.
#[tokio::test]
async fn a_takeover_mid_drag_releases_the_button_before_the_lease() {
    let env = start().await;
    let mut events = env.client().await.subscribe().await.unwrap();
    let (mut agent, mut person) = (env.client().await, env.host().await);
    let tab = env.tab.clone();
    let dragging = tokio::spawn(async move {
        let gesture = drag((0..200).map(f64::from));
        agent
            .pointer(&tab, "e1", gesture, Default::default(), Default::default())
            .await
    });
    env.saw("pointer_move t1 2,0").await;

    person.browser().take_over(&env.tab).await.unwrap();
    // The event is sent once the lease starts: the release is logged by now.
    event(&mut events, |e| matches!(e, Event::TakenOver { .. })).await;
    let lines = pointer_lines(&env);
    let up = lines
        .iter()
        .position(|l| l.starts_with("pointer_up"))
        .unwrap();
    assert_eq!(
        up,
        lines.len() - 1,
        "nothing ran after the release: {lines:?}"
    );
    assert!(lines.len() < 100, "most of the path never ran: {lines:?}");
    let moved = lines[up - 1].trim_start_matches("pointer_move t1 ");
    assert_eq!(
        lines[up],
        format!("pointer_up t1 {moved}"),
        "released where it was"
    );

    let err = dragging.await.unwrap().expect_err("the drag was stopped");
    assert_eq!(err.code(), Some(ErrorCode::Interrupted), "{err}");
}

/// Arming the picker stops a drag the same way.
#[tokio::test]
async fn a_pick_mid_drag_stops_it_and_a_workflow_drag_too() {
    let env = start().await;
    let (mut agent, mut person) = (env.client().await, env.host().await);
    let tab = env.pending.clone();
    let path: Vec<[f64; 2]> = (0..200).map(|x| [f64::from(x), 0.0]).collect();
    let workflow = steps(json!([
        { "step": "pointer", "ref": "e1", "gesture": { "kind": "drag", "path": path } },
        { "step": "type", "ref": "e1", "text": "never" },
    ]));
    let running = tokio::spawn(async move { agent.automation().workflow(&tab, workflow).await });
    env.saw("pointer_move t2 2,0").await;

    person.pick_start(&env.pending).await.unwrap();
    let report = running.await.unwrap().unwrap();
    let failed = report.failed.expect("the drag step failed");
    assert_eq!(
        (failed.step, failed.error.code),
        (1, ErrorCode::Interrupted)
    );
    let lines = pointer_lines(&env);
    assert!(
        lines.last().unwrap().starts_with("pointer_up t2"),
        "{lines:?}"
    );
    assert!(lines.len() < 100, "{lines:?}");
}

/// A drag that a refused takeover or a second pick start would stop runs
/// to its end, and a drag that ends on its own answers as it always did.
#[tokio::test]
async fn only_a_takeover_or_pick_that_goes_ahead_stops_a_drag() {
    let env = start().await;
    let (mut person, mut other) = (env.host().await, env.host().await);
    person.browser().take_over(&env.tab).await.unwrap();
    let tab = env.tab.clone();
    let dragging = tokio::spawn(async move {
        let gesture = drag((0..20).map(|x| f64::from(x) * 10.0));
        let done = person
            .pointer(&tab, "e1", gesture, Default::default(), Default::default())
            .await;
        // The person stays connected: a disconnect would end the lease.
        (done, person)
    });
    env.saw("pointer_move t1 10,0").await;
    assert_eq!(
        code(other.browser().take_over(&env.tab).await),
        Some(ErrorCode::UnderHumanControl)
    );
    // An agent's pick waits for the gate behind the drag, then is refused.
    let tab = env.tab.clone();
    let mut agent = env.client().await;
    let picking = tokio::spawn(async move { agent.pick_start(&tab).await });
    let (done, _person) = dragging.await.unwrap();
    done.unwrap();
    assert_eq!(
        code(picking.await.unwrap()),
        Some(ErrorCode::UnderHumanControl)
    );
    let lines = pointer_lines(&env);
    assert_eq!(lines.len(), 21, "the whole path ran: {lines:?}");
    assert_eq!(lines.last().unwrap(), "pointer_up t1 190,0");
}

/// A pointer gesture at (x, 0) on `e1`.
async fn at(
    client: &mut Client,
    tab: &Tab,
    r: &str,
    gesture: fn(f64, f64) -> clast_browser_sdk::Gesture,
    x: f64,
) -> clast_browser_sdk::Result<clast_browser_sdk::InputPath> {
    client
        .pointer(
            tab,
            r,
            gesture(x, 0.0),
            Default::default(),
            Default::default(),
        )
        .await
}

fn down(x: f64, y: f64) -> clast_browser_sdk::Gesture {
    clast_browser_sdk::Gesture::Down { x, y }
}
fn mv(x: f64, y: f64) -> clast_browser_sdk::Gesture {
    clast_browser_sdk::Gesture::Move { x, y }
}
fn up(x: f64, y: f64) -> clast_browser_sdk::Gesture {
    clast_browser_sdk::Gesture::Up { x, y }
}
fn click(x: f64, y: f64) -> clast_browser_sdk::Gesture {
    clast_browser_sdk::Gesture::Click { x, y }
}

/// #817: the button stays down across calls (moves may name another ref),
/// the holder owns the tab, and up ends the hold.
#[tokio::test]
async fn a_button_held_across_calls_owns_the_tab_until_it_goes_up() {
    let env = start().await;
    let (mut holder, mut other) = (env.client().await, env.client().await);
    // A move with no button held is a plain move and holds nothing.
    at(&mut holder, &env.tab, "e1", mv, 1.0).await.unwrap();
    other.key_down(&env.tab, "b").await.unwrap();
    other.key_up(&env.tab, "b").await.unwrap();

    at(&mut holder, &env.tab, "e1", down, 2.0).await.unwrap();
    at(&mut holder, &env.tab, "e1", mv, 5.0).await.unwrap();
    // Another connection is refused before dispatch, whatever it sends.
    assert_eq!(
        code(at(&mut other, &env.tab, "e1", mv, 9.0).await),
        Some(ErrorCode::InputBusy)
    );
    assert_eq!(
        code(at(&mut other, &env.tab, "e1", down, 9.0).await),
        Some(ErrorCode::InputBusy)
    );
    assert_eq!(
        code(other.key_down(&env.tab, "b").await),
        Some(ErrorCode::InputBusy)
    );
    assert!(other.snapshot(&env.tab).await.is_ok(), "reads still work");
    // The holder's own click would press again, and a second down too.
    for gesture in [down, click] {
        assert_eq!(
            code(at(&mut holder, &env.tab, "e1", gesture, 3.0).await),
            Some(ErrorCode::BadRequest)
        );
    }
    at(&mut holder, &env.tab, "e2", up, 7.0).await.unwrap();
    assert_eq!(
        pointer_lines(&env),
        [
            "pointer_move t1 1,0",
            "pointer_down t1 e1 2,0",
            "pointer_move t1 5,0",
            "pointer_up t1 7,0",
        ]
    );
    other.key_down(&env.tab, "b").await.unwrap();
}

#[tokio::test]
async fn an_up_with_no_button_down_is_a_bad_request() {
    let env = start().await;
    let mut agent = env.client().await;
    assert_eq!(
        code(at(&mut agent, &env.tab, "e1", up, 1.0).await),
        Some(ErrorCode::BadRequest)
    );
    assert!(pointer_lines(&env).is_empty(), "nothing reached the engine");
    // A button another connection holds is refused as busy, not as a stray up.
    let mut other = env.client().await;
    at(&mut other, &env.tab, "e1", down, 1.0).await.unwrap();
    assert_eq!(
        code(at(&mut agent, &env.tab, "e1", up, 1.0).await),
        Some(ErrorCode::InputBusy)
    );
}

#[tokio::test]
async fn a_held_modifier_reaches_the_buttons_events() {
    let env = start().await;
    let mut agent = env.client().await;
    agent.key_down(&env.tab, "Shift").await.unwrap();
    at(&mut agent, &env.tab, "e1", down, 1.0).await.unwrap();
    at(&mut agent, &env.tab, "e1", up, 2.0).await.unwrap();
    assert_eq!(
        pointer_lines(&env),
        [
            "pointer_down t1 e1 1,0 keys=ShiftLeft",
            "pointer_up t1 2,0 keys=ShiftLeft"
        ]
    );
}

#[tokio::test]
async fn a_button_held_alone_expires_after_the_deadline_and_input_restarts_it() {
    let env = start().await;
    env.service.set_hold_timeout(Duration::from_millis(800));
    let (mut holder, mut other) = (env.client().await, env.client().await);
    at(&mut holder, &env.tab, "e1", down, 4.0).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    at(&mut holder, &env.tab, "e1", mv, 6.0).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        code(at(&mut other, &env.tab, "e1", mv, 1.0).await),
        Some(ErrorCode::InputBusy),
        "measured from the move"
    );
    env.saw("pointer_up t1 6,0").await;
    at(&mut other, &env.tab, "e1", mv, 1.0).await.unwrap();
}

#[tokio::test]
async fn a_disconnect_releases_the_button_with_the_keys() {
    let env = start().await;
    let mut other = env.client().await;
    let mut holder = env.client().await;
    holder.key_down(&env.tab, "Shift").await.unwrap();
    at(&mut holder, &env.tab, "e1", down, 4.0).await.unwrap();
    drop(holder);
    env.saw("release_keys t1 ShiftLeft").await;
    let log = env.log();
    let at_up = log.iter().position(|l| l == "pointer_up t1 4,0").unwrap();
    assert_eq!(log[at_up + 1], "release_keys t1 ShiftLeft", "{log:?}");
    at(&mut other, &env.tab, "e1", down, 1.0).await.unwrap();
}

#[tokio::test]
async fn a_takeover_releases_the_button_before_the_lease_starts() {
    let env = start().await;
    let mut events = env.client().await.subscribe().await.unwrap();
    let (mut holder, mut person) = (env.client().await, env.host().await);
    at(&mut holder, &env.tab, "e1", down, 2.0).await.unwrap();
    at(&mut holder, &env.tab, "e1", mv, 3.0).await.unwrap();

    person.browser().take_over(&env.tab).await.unwrap();
    event(&mut events, |e| matches!(e, Event::TakenOver { .. })).await;
    // The event is sent after the release: the log has it by now.
    assert_eq!(
        pointer_lines(&env).last().unwrap(),
        "pointer_up t1 3,0",
        "released where the pointer was"
    );
    assert_eq!(
        code(at(&mut holder, &env.tab, "e1", up, 3.0).await),
        Some(ErrorCode::UnderHumanControl)
    );
    person.browser().hand_back(&env.tab).await.unwrap();
    // The hold is gone: an up has nothing to release.
    assert_eq!(
        code(at(&mut holder, &env.tab, "e1", up, 3.0).await),
        Some(ErrorCode::BadRequest)
    );
}

#[tokio::test]
async fn a_pick_start_releases_the_button_before_the_picker_arms() {
    let env = start().await;
    let (mut agent, mut person) = (env.client().await, env.client().await);
    at(&mut agent, &env.pending, "e1", down, 2.0).await.unwrap();

    person.pick_start(&env.pending).await.unwrap();
    assert_eq!(
        env.log().iter().rev().nth(1).unwrap(),
        "pointer_up t2 2,0",
        "{:?}",
        env.log()
    );
    assert_eq!(
        code(at(&mut agent, &env.pending, "e1", mv, 3.0).await),
        Some(ErrorCode::PickerActive)
    );
}

#[tokio::test]
async fn a_workflow_refuses_held_gestures_before_any_step_runs() {
    let env = start().await;
    let mut agent = env.client().await;
    for gesture in [
        json!({ "kind": "down", "x": 1, "y": 1 }),
        json!({ "kind": "move", "x": 1, "y": 1 }),
        json!({ "kind": "up", "x": 1, "y": 1 }),
    ] {
        let workflow = steps(json!([
            { "step": "assert", "text": "Fake" },
            { "step": "pointer", "ref": "e1", "gesture": gesture },
        ]));
        assert_eq!(
            code(agent.automation().workflow(&env.tab, workflow).await),
            Some(ErrorCode::BadRequest)
        );
    }
    assert!(pointer_lines(&env).is_empty());
}

/// A click or hover step in a workflow would press or move the held button.
#[tokio::test]
async fn a_click_while_the_button_is_down_is_refused_in_calls_and_workflows() {
    let env = start().await;
    let mut agent = env.client().await;
    at(&mut agent, &env.tab, "e1", down, 2.0).await.unwrap();
    for step in [
        json!([{ "step": "click", "ref": "e1" }]),
        json!([{ "step": "pointer", "ref": "e1", "gesture": { "kind": "hover", "x": 1, "y": 1 } }]),
    ] {
        let report = agent
            .automation()
            .workflow(&env.tab, steps(step))
            .await
            .unwrap();
        let failed = report.failed.expect("the step was refused");
        assert_eq!((failed.step, failed.error.code), (1, ErrorCode::BadRequest));
    }
    at(&mut agent, &env.tab, "e1", up, 3.0).await.unwrap();
    assert_eq!(
        pointer_lines(&env),
        ["pointer_down t1 e1 2,0", "pointer_up t1 3,0"]
    );
}
