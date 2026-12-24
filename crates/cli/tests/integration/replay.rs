//! `journal save` and `run` against a running service: a recorded workflow
//! is saved from the journal and replayed from the shell.

use clast_browser_engine_fake::FakeEngine;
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
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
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
    assert!(
        agent
            .automation()
            .workflow(&tab, steps)
            .await
            .unwrap()
            .failed
            .is_none()
    );
    service.flush_journal().await;
    let (events, _) = owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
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
    let path = state.join("workflows").join("smoke.json");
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

#[tokio::test]
async fn run_without_a_session_uses_a_workspace_of_its_own_and_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, token) = Service::new(FakeEngine, state.to_owned());
    std::fs::write(state.join("owner-token"), &token).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    std::fs::create_dir_all(state.join("workflows")).unwrap();
    let write = |name: &str, step: serde_json::Value| {
        let file = json!({"version": 1, "name": name,
            "source": {"session": "w1", "from": "a", "to": "b"},
            "variables": [], "secrets": [], "steps": [step]});
        std::fs::write(
            state.join(format!("workflows/{name}.json")),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
    };
    write("fine", json!({"step": "assert", "text": "Fake"}));
    write("broken", json!({"step": "assert", "text": "Absent"}));

    let (code, out, err) = run(state, &token, &["run", "fine"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("tab: t1\n") && out.contains("passed: 1\n"),
        "{out}"
    );
    let (code, out, err) = run(state, &token, &["run", "broken"]).await;
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("step 1 failed: assertion_failed"), "{err}");
    assert!(
        out.contains("snapshot at ") && out.contains("Fake button"),
        "{out}"
    );
    // Both throwaway workspaces are ending.
    let (code, out, _) = run(state, &token, &["sessions", "list"]).await;
    assert_eq!(code, 0);
    assert_eq!(
        out.lines().filter(|l| l.contains("\tending\t")).count(),
        2,
        "{out}"
    );
    // Also with a full disk behind its output.
    #[cfg(target_os = "linux")]
    {
        let full = std::fs::File::options().write(true).open("/dev/full");
        let status = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
            .args(["run", "fine"])
            .env_clear()
            .env("CLAST_BROWSER_STATE_DIR", state)
            .env("CLAST_BROWSER_TOKEN", &token)
            .stdout(full.unwrap())
            .status();
        assert_eq!(status.await.unwrap().code(), Some(1));
        let (_, out, _) = run(state, &token, &["sessions", "list"]).await;
        let ending = out.lines().filter(|l| l.contains("\tending\t")).count();
        assert_eq!(ending, 3, "{out}");
    }
    // A tab names a workspace that exists.
    let (code, _, _) = run(state, &token, &["run", "fine", "--tab", "t1"]).await;
    assert_eq!(code, 2);
}
