//! #905, #906: `sessions list|end|cancel-end|revive` use the owner token
//! from the state directory, against a running service.

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::{Client, WorkspaceOptions};
use clast_browser_service::Service;

/// Runs the CLI against `state_dir`: exit code, stdout, stderr.
async fn run(state_dir: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state_dir)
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
async fn journal_lists_and_shows_events_as_owner_in_text_and_json() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, token) = Service::new(FakeEngine, state.to_owned());
    std::fs::write(state.join("owner-token"), &token).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.clone().serve(listener));
    let mut owner = Client::connect(&socket, &token).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    agent
        .open_tab(Some("https://fixture.test/private?query=1"))
        .await
        .unwrap();
    service.flush_journal().await;
    let (code, out, err) = run(state, &["journal", "list"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with(&format!("{}\t", grant.workspace)) && out.ends_with("\t1\n"),
        "{out}"
    );
    let (code, out, err) = run(state, &["journal", "show", &grant.workspace]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("\tt1\topen_tab\tdone\t") && out.contains(r#"url="https://fixture.test""#),
        "{out}"
    );
    let (code, out, err) = run(state, &["journal", "show", &grant.workspace, "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let events: Vec<clast_browser_sdk::JournalEvent> = serde_json::from_str(&out).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].op, "open_tab");
    assert_eq!(events[0].url.as_deref(), Some("https://fixture.test"));
    let (code, out, err) = run(state, &["journal", "list", "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let days: Vec<clast_browser_sdk::JournalDay> = serde_json::from_str(&out).unwrap();
    assert_eq!(days[0].events, 1);
}

#[tokio::test]
async fn list_end_and_cancel_end_reach_the_running_service() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    service.set_end_grace(std::time::Duration::from_secs(60));
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));

    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    owner.create_workspace().await.unwrap();
    let auto = owner
        .create_workspace_on(WorkspaceOptions::default().auto_cleanup())
        .await
        .unwrap();
    let mut agent = Client::connect(&socket, &auto.token).await.unwrap();
    agent.open_tab(None).await.unwrap();

    let (code, out, err) = run(state, &["sessions", "list"]).await;
    assert_eq!(code, 0, "{err}");
    let rows: Vec<Vec<&str>> = out.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(rows.len(), 2, "{out}");
    assert_eq!(rows[0][..5], ["w1", "active", "explicit", "0", "0"]);
    assert_eq!(rows[0][6], "-", "no agent call yet");
    assert_eq!(rows[1][..5], ["w2", "active", "mcp_auto", "1", "1"]);
    assert!(rows[1][5].parse::<u64>().is_ok(), "{out}");
    assert!(rows[1][6].parse::<u64>().is_ok(), "{out}");

    let (code, _, err) = run(state, &["sessions", "end", "w2"]).await;
    assert_eq!(code, 0, "{err}");
    let (_, out, _) = run(state, &["sessions", "list"]).await;
    assert!(out.contains("w2\tending\t"), "{out}");
    let (code, _, err) = run(state, &["sessions", "cancel-end", "w2"]).await;
    assert_eq!(code, 0, "{err}");
    let (_, out, _) = run(state, &["sessions", "list"]).await;
    assert!(out.contains("w2\tactive\t"), "{out}");

    let (code, _, err) = run(state, &["sessions", "end", "w9"]).await;
    assert_eq!(code, 1);
    assert!(err.contains("no workspace has that id"), "{err}");
    let (code, _, err) = run(state, &["sessions", "end"]).await;
    assert_eq!(code, 2, "{err}");
}

/// #12: `stats` prints the browser's processes, its total, then each
/// session and its tabs, and labels its estimates.
#[tokio::test]
async fn stats_prints_processes_sessions_and_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    agent.open_tab(None).await.unwrap();

    let (code, out, err) = run(state, &["stats"]).await;
    assert_eq!(code, 0, "{err}");
    let heap = clast_browser_engine::fake::FAKE_TAB_HEAP;
    assert_eq!(
        out,
        format!(
            "process\t1\tbrowser\t2.5\t{heap}\n\
             browser\tfake\t2.5\t{heap}\n\
             session\tw1\t1\t1\t{heap}\n\
             tab\tw1\tt1\tloaded\t{heap}\t{}\n",
            2 * heap
        )
    );
    assert!(err.contains("estimates"), "{err}");
    assert!(
        err.contains(&format!("service PID {}", std::process::id())),
        "{err}"
    );
    assert!(err.contains("measured total"), "{err}");
    let (code, _, _) = run(state, &["stats", "--json"]).await;
    assert_eq!(code, 2, "no options");
}

#[tokio::test]
async fn revive_makes_a_settled_session_active() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.clone().serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    owner.create_workspace().await.unwrap();

    let hour = std::time::Duration::from_secs(3600);
    service.settle_once(std::time::Duration::ZERO, hour).await;
    let (_, out, _) = run(state, &["sessions", "list"]).await;
    assert!(out.starts_with("w1\tsettled\t"), "{out}");
    let (code, _, err) = run(state, &["sessions", "revive", "w1"]).await;
    assert_eq!(code, 0, "{err}");
    let (_, out, _) = run(state, &["sessions", "list"]).await;
    assert!(out.starts_with("w1\tactive\t"), "{out}");
    let (code, _, err) = run(state, &["sessions", "revive", "w1"]).await;
    assert_eq!(code, 1);
    assert!(err.contains("not settled"), "{err}");
}

/// #911: `request-human` prints the request id, `sessions list` shows it in
/// its last column until `request-human TAB --resolved`.
#[tokio::test]
async fn request_human_shows_in_the_session_list_until_resolved() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = agent.open_tab(None).await.unwrap();

    let as_agent = |args: &'static [&'static str]| {
        let (state, token) = (state.to_owned(), grant.token.clone());
        async move {
            let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
                .args(args)
                .env_clear()
                .env("CLAST_BROWSER_STATE_DIR", state)
                .env("CLAST_BROWSER_TOKEN", token)
                .output()
                .await
                .unwrap();
            let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
            (
                out.status.code().unwrap(),
                text(out.stdout),
                text(out.stderr),
            )
        }
    };
    assert_eq!(tab.0, "t1");
    let (code, out, err) = as_agent(&["request-human", "t1", "login", "sign in"]).await;
    assert_eq!((code, out.as_str()), (0, "h1\n"), "{err}");
    let (_, out, _) = run(state, &["sessions", "list"]).await;
    assert!(out.trim_end().ends_with("\tt1:login"), "{out}");

    let (code, _, err) = as_agent(&["request-human", "t1", "--resolved"]).await;
    assert_eq!(code, 0, "{err}");
    let (_, out, _) = run(state, &["sessions", "list"]).await;
    assert!(out.trim_end().ends_with("\t-"), "{out}");

    let (code, _, _) = as_agent(&["request-human", "t1", "payment"]).await;
    assert_eq!(code, 2, "an unknown reason prints usage");
}
