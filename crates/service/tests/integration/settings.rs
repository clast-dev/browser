//! #904: `clast-browserd` refuses to start on a bad `settings.toml` or a
//! bad setting variable, naming the key, before it touches Chromium.

use std::process::Command;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::{Client, ErrorCode, WorkspaceEngine, WorkspaceOptions};
use clast_browser_service::Service;

#[tokio::test]
async fn saved_agent_engine_applies_only_to_new_workspaces() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().to_owned());
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();

    let key = "a".repeat(64);
    let original = owner
        .create_keyed_workspace(&key, WorkspaceOptions::default())
        .await
        .unwrap();
    let file = dir.path().join("settings.toml");
    std::fs::write(&file, "[sessions]\nengine = 'firefox'\n").unwrap();

    let resumed = owner
        .create_keyed_workspace(&key, WorkspaceOptions::default())
        .await
        .unwrap();
    assert_eq!(resumed.workspace, original.workspace);
    let error = owner.create_workspace().await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert!(error.to_string().contains("Firefox"), "{error}");

    // Both explicit choices remain usable without a Firefox host.
    owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let error = owner
        .create_keyed_workspace(&"b".repeat(64), WorkspaceOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert_eq!(owner.browser().list_sessions().await.unwrap().len(), 3);

    std::fs::write(&file, "[sessions]\nengine = 'automatic'\n").unwrap();
    owner
        .create_workspace_on(WorkspaceOptions::default().auto_cleanup())
        .await
        .unwrap();
}

fn command(state_dir: &std::path::Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_clast-browserd"));
    command
        .arg("--socket")
        .arg(state_dir.join("browser.sock"))
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--chrome")
        .arg(state_dir.join("no-chrome"))
        .env_remove("CLAST_BROWSER_FREEZE_AFTER")
        .env_remove("CLAST_BROWSER_UNLOAD_IDLE_AFTER")
        .env_remove("CLAST_BROWSER_ENGINE_SLEEP_AFTER")
        .env_remove("CLAST_BROWSER_MAX_LOADED_TABS")
        .env_remove("CLAST_BROWSER_SESSION_SETTLE_AFTER")
        .env_remove("CLAST_BROWSER_SESSION_KEEP_SETTLED")
        .env_remove("CLAST_BROWSER_MAX_SESSIONS")
        .env_remove("CLAST_BROWSER_MAX_MEMORY")
        .envs(env.iter().copied());
    command
}

fn start(state_dir: &std::path::Path, env: &[(&str, &str)]) -> (i32, String) {
    let out = command(state_dir, env).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The old name's note (#928, deprecated.rs) comes before the daemon's own.
    let stderr = stderr.split_once('\n').map_or("", |(_, rest)| rest);
    (out.status.code().unwrap(), stderr.to_owned())
}

#[test]
fn a_bad_file_or_variable_refuses_the_start_naming_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.toml");
    for (text, key) in [
        ("[tabs]\nmax_loaded = 0\n", "tabs.max_loaded"),
        ("[tabs]\nunload_idle = \"1m\"\n", "tabs.unload_idle"),
        (
            "[search]\nengine = \"https://x.example/\"\n",
            "search.engine",
        ),
        ("[search]\nsuggest = \"yes\"\n", "search.suggest"),
        (
            "[history]\nrecord_agents = \"all\"\n",
            "history.record_agents",
        ),
        ("[history]\nretention = \"forever\"\n", "history.retention"),
    ] {
        std::fs::write(&file, text).unwrap();
        let (code, stderr) = start(dir.path(), &[]);
        assert_eq!(code, 2, "{stderr}");
        assert!(
            stderr.starts_with(&format!("config_invalid: {key}: ")),
            "{stderr}"
        );
    }

    for (text, key) in [
        ("[sessions]\nmax_active = 0\n", "sessions.max_active"),
        ("[sessions]\nmax_memory = \"4GB\"\n", "sessions.max_memory"),
    ] {
        std::fs::write(&file, text).unwrap();
        let (code, stderr) = start(dir.path(), &[]);
        assert_eq!(code, 2, "{stderr}");
        assert!(
            stderr.starts_with(&format!("config_invalid: {key}: wants a")),
            "{stderr}"
        );
    }

    std::fs::write(&file, "[tabs]\nmax_loaded = 3\n").unwrap();
    let (code, stderr) = start(dir.path(), &[("CLAST_BROWSER_ENGINE_SLEEP_AFTER", "1w")]);
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.starts_with("config_invalid: CLAST_BROWSER_ENGINE_SLEEP_AFTER: "),
        "{stderr}"
    );

    for (name, text) in [
        ("CLAST_BROWSER_MAX_SESSIONS", "0"),
        ("CLAST_BROWSER_MAX_MEMORY", "4GB"),
    ] {
        let (code, stderr) = start(dir.path(), &[(name, text)]);
        assert_eq!(code, 2, "{stderr}");
        assert!(
            stderr.starts_with(&format!("config_invalid: {name}: wants a")),
            "{stderr}"
        );
    }

    // A good file gets past the settings: the daemon listens, even with no
    // Chromium, which it only needs for a call (#924).
    let socket = dir.path().join("browser.sock");
    let mut daemon = command(dir.path(), &[]).spawn().unwrap();
    let started = std::time::Instant::now();
    while !clast_browser_os::local::answers(&socket) {
        assert!(daemon.try_wait().unwrap().is_none(), "the daemon exited");
        assert!(started.elapsed().as_secs() < 5, "the daemon never listened");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
}
