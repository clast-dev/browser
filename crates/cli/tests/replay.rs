//! `journal save` and `run` against a running service: a recorded workflow
//! is saved from the journal and replayed from the shell.

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::settings;
use clast_browser_sdk::{Client, WorkflowStep};
use clast_browser_service::{Config, Service};
use serde_json::json;

/// Runs the CLI against `state_dir` as the workspace `token`: exit code,
/// stdout, stderr.
async fn run(state_dir: &std::path::Path, token: &str, args: &[&str]) -> (i32, String, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state_dir)
        .env("CLAST_BROWSER_TOKEN", token)
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test]
async fn a_saved_run_replays_from_the_shell_and_a_failed_step_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let config = Config {
        files_dir: state.to_owned(),
        max_loaded_tabs: None,
        relaunch: None,
        settings: settings::from_file(
            &settings::File::parse("[journal]\nfull_urls = 'on'\n").unwrap(),
        ),
    };
    let (service, token) = Service::with_config(FakeEngine, config);
    std::fs::write(state.join("owner-token"), &token).unwrap();
    let socket = state.join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(service.clone().serve(listener));
    let mut owner = Client::connect(&socket, &token).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    let steps: Vec<WorkflowStep> = serde_json::from_value(json!([
        {"step": "navigate", "url": "https://fixture.test/shop"},
        {"step": "assert", "text": "Fake"}
    ]))
    .unwrap();
    assert!(agent.workflow(&tab, steps).await.unwrap().failed.is_none());
    service.flush_journal().await;
    let (events, _) = owner.journal_show(&grant.workspace, None).await.unwrap();
    let id = &events.last().unwrap().id;

    let (code, out, err) = run(
        state,
        &token,
        &[
            "journal",
            "save",
            &grant.workspace,
            "--from",
            id,
            "--to",
            id,
            "--name",
            "smoke",
        ],
    )
    .await;
    assert_eq!(code, 0, "{err}");
    let path = state.join("workflows/smoke.json");
    assert_eq!(out, format!("{}\nsteps\t2\n", path.display()));

    let (code, out, err) = run(
        state,
        &token,
        &["run", "smoke", "--session", &grant.workspace],
    )
    .await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("passed: 2\n") && out.contains("url: https://fixture.test/shop\n"),
        "{out}"
    );

    // A step that fails exits 1 with the page's snapshot.
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["steps"][1]["text"] = json!("Absent");
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    let (code, out, err) = run(
        state,
        &token,
        &[
            "run",
            "smoke",
            "--session",
            &grant.workspace,
            "--tab",
            &tab.0,
        ],
    )
    .await;
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("step 2 failed: assertion_failed"), "{err}");
    assert!(
        out.contains("passed: 1\n")
            && out.contains("evidence: Snapshot ")
            && out.contains("snapshot at ")
            && out.contains("untrusted-page-content")
            && out.contains("Fake button"),
        "{out}"
    );

    // An unknown variable is refused before anything runs.
    let (code, _, err) = run(
        state,
        &token,
        &[
            "run",
            "smoke",
            "--session",
            &grant.workspace,
            "--var",
            "value_9=x",
        ],
    )
    .await;
    assert_eq!(code, 1);
    assert!(err.contains("no variable value_9"), "{err}");
}
