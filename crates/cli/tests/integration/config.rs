//! #904: `config list|get|set` show each setting's effective value and its
//! source, with and without a running service, and `set` leaves the file
//! unchanged on a bad value.

use clast_browser_engine::Engine as _;
use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::Client;
use clast_browser_sdk::settings::{Setting, Source};
use clast_browser_service::{Config, Service};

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
async fn list_shows_the_file_and_defaults_without_a_service() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();

    let (code, out, err) = run(state, &["config", "list"]).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "tabs.freeze_after\t60s\tdefault\n\
         tabs.unload_idle_after\t10m\tdefault\n\
         tabs.engine_sleep_after\t2m\tdefault\n\
         tabs.max_loaded\toff\tdefault\n\
         sessions.settle_after\t60m\tdefault\n\
         sessions.keep_settled\t24h\tdefault\n\
         sessions.max_active\toff\tdefault\n\
         sessions.max_memory\toff\tdefault\n\
         newtab.scan_ports\ton\tdefault\n\
         newtab.port_range\t3000-9999\tdefault\n\
         service.exit_idle_after\t30m\tdefault\n\
         view.agent_open\tshow_inactive\tdefault\n\
         newtab.engine\tautomatic\tdefault\n\
         sessions.engine\tautomatic\tdefault\n\
         view.cursor_ref_actions\ton\tdefault\n\
         view.watch_fps\t5\tdefault\n\
         view.drive_fps\t60\tdefault\n\
         journal.record\tall\tdefault\n\
         journal.retention\t7d\tdefault\n\
         journal.max_size\t512MiB\tdefault\n\
         journal.full_urls\toff\tdefault\n\
         sessions.auto_allow_join\ton\tdefault\n\
         sessions.update_agents\ton\tdefault\n\
         search.engine\tgoogle\tdefault\n\
         search.suggest\ton\tdefault\n\
         history.record_agents\toff\tdefault\n\
         history.retention\t90d\tdefault\n"
    );
    assert!(err.contains("no service"), "{err}");

    for (key, value) in [
        ("sessions.max_active", "4"),
        ("sessions.max_memory", "4GiB"),
    ] {
        let (code, _, err) = run(state, &["config", "set", key, value]).await;
        assert_eq!(code, 0, "{err}");
        let (_, out, _) = run(state, &["config", "get", key]).await;
        assert_eq!(out, format!("{value}\tfile\n"));
        let (code, _, err) = run(state, &["config", "set", key, "0"]).await;
        assert_ne!(code, 0);
        assert!(err.contains(key), "{err}");
    }

    for engine in [
        "google",
        "duckduckgo",
        "bing",
        "brave",
        "kagi",
        "ecosia",
        "https://search.example/?q=%s",
    ] {
        let (code, _, err) = run(state, &["config", "set", "search.engine", engine]).await;
        assert_eq!(code, 0, "{engine}: {err}");
        let (_, out, _) = run(state, &["config", "get", "search.engine"]).await;
        assert_eq!(out, format!("{engine}\tfile\n"));
    }
    for (key, value) in [
        ("search.suggest", "off"),
        ("history.record_agents", "on"),
        ("history.retention", "off"),
    ] {
        let (code, _, err) = run(state, &["config", "set", key, value]).await;
        assert_eq!(code, 0, "{key}: {err}");
    }

    let key = "sessions.auto_allow_join";
    let (code, out, _) = run(state, &["config", "get", key]).await;
    assert_eq!((code, out.as_str()), (0, "on\tdefault\n"));
    let (code, _, err) = run(state, &["config", "set", key, "off"]).await;
    assert_eq!(code, 0, "{err}");
    let (code, out, _) = run(state, &["config", "get", key]).await;
    assert_eq!((code, out.as_str()), (0, "off\tfile\n"));

    let (code, out, err) = run(state, &["config", "set", "tabs.max_loaded", "4"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("next clast-browserd start"), "{out}");
    let (code, out, _) = run(state, &["config", "get", "tabs.max_loaded"]).await;
    assert_eq!((code, out.as_str()), (0, "4\tfile\n"));

    let before = std::fs::read(state.join("settings.toml")).unwrap();
    for (args, named) in [
        (
            &["config", "set", "tabs.max_loaded", "0"][..],
            "tabs.max_loaded",
        ),
        (&["config", "set", "tabs.colour", "red"], "tabs.colour"),
        (
            &[
                "config",
                "set",
                "search.engine",
                "https://search.example/?q=",
            ],
            "search.engine",
        ),
        (&["config", "get", "tabs.colour"], "tabs.colour"),
    ] {
        let (code, _, err) = run(state, args).await;
        assert_eq!(code, 1, "{args:?}: {err}");
        assert!(
            err.starts_with(&format!("clast-browser: config_invalid: {named}: ")),
            "{args:?}: {err}"
        );
    }
    assert_eq!(std::fs::read(state.join("settings.toml")).unwrap(), before);
}

#[tokio::test]
async fn workspace_engine_flag_and_environment_override_the_saved_default() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::unstarted(
        FakeEngine.name(),
        FakeEngine.capabilities(),
        Config {
            files_dir: state.to_owned(),
            max_loaded_tabs: None,
            relaunch: None,
            settings: Vec::new(),
        },
    );
    std::fs::write(state.join("owner-token"), owner).unwrap();
    let listener = clast_browser_os::local::Listener::bind(state.join("browser.sock")).unwrap();
    tokio::spawn(service.serve(listener));

    let command = |engine: Option<&str>| {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"));
        cmd.env_clear()
            .env("CLAST_BROWSER_STATE_DIR", state)
            .env("CLAST_BROWSER_AUTOSTART", "off");
        if let Some(engine) = engine {
            cmd.env("CLAST_BROWSER_ENGINE", engine);
        }
        cmd
    };
    let (code, out, err) = run(state, &["config", "set", "sessions.engine", "chromium"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("the next agent workspace"), "{out}");

    let out = command(Some("firefox"))
        .arg("workspace")
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Unsupported: Firefox"), "{stderr}");

    let (code, _, err) = run(state, &["config", "set", "sessions.engine", "firefox"]).await;
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run(state, &["workspace"]).await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("Unsupported: Firefox"), "{err}");

    for (args, env) in [
        (&["workspace"][..], "chromium"),
        (&["workspace", "--engine", "chromium"][..], "firefox"),
    ] {
        let out = command(Some(env)).args(args).output().await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.starts_with(b"export CLAST_BROWSER_TOKEN="));
    }

    let out = command(Some("firefox"))
        .args(["workspace", "--engine", "auto"])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if cfg!(target_os = "macos") {
        assert!(
            stderr.contains("Unsupported: WebKit unavailable"),
            "{stderr}"
        );
    } else {
        assert!(out.status.success(), "{stderr}");
    }

    let (code, _, err) = run(state, &["config", "set", "sessions.engine", "chromium"]).await;
    assert_eq!(code, 0, "{err}");
    let out = command(Some("firefox"))
        .args(["run", "missing"])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Unsupported: Firefox"), "{stderr}");
}

#[tokio::test]
async fn list_asks_a_running_service_for_its_effective_values() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    // The file says 4, but the service started with a flag that says 2.
    std::fs::write(
        state.join("settings.toml"),
        "[tabs]\nmax_loaded = 4\n[sessions]\nengine = 'chromium'\n",
    )
    .unwrap();
    let setting = |key: &str, value: &str, source| Setting {
        key: key.into(),
        value: value.into(),
        source,
    };
    let config = Config {
        files_dir: state.to_path_buf(),
        // The fake engine has no tab cap; the service only reports these.
        max_loaded_tabs: None,
        relaunch: None,
        settings: vec![
            setting("tabs.unload_idle_after", "90s", Source::Env),
            setting("tabs.engine_sleep_after", "2m", Source::Default),
            setting("tabs.max_loaded", "2", Source::Flag),
            setting("sessions.settle_after", "60m", Source::Default),
            setting("sessions.keep_settled", "24h", Source::Default),
        ],
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    std::fs::write(state.join("owner-token"), owner).unwrap();
    let listener = clast_browser_os::local::Listener::bind(state.join("browser.sock")).unwrap();
    tokio::spawn(service.serve(listener));

    let (code, out, err) = run(state, &["config", "list"]).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "tabs.unload_idle_after\t90s\tenv\n\
         tabs.engine_sleep_after\t2m\tdefault\n\
         tabs.max_loaded\t2\tflag\n\
         sessions.settle_after\t60m\tdefault\n\
         sessions.keep_settled\t24h\tdefault\n\
         view.agent_open\tshow_inactive\tdefault\n\
         newtab.engine\tautomatic\tdefault\n\
         sessions.engine\tchromium\tfile\n\
         view.cursor_ref_actions\ton\tdefault\n\
         view.watch_fps\t5\tdefault\n\
         view.drive_fps\t60\tdefault\n\
         sessions.auto_allow_join\ton\tdefault\n\
         sessions.update_agents\ton\tdefault\n\
         search.engine\tgoogle\tdefault\n\
         search.suggest\ton\tdefault\n\
         history.record_agents\toff\tdefault\n\
         history.retention\t90d\tdefault\n"
    );
    assert!(err.is_empty(), "{err}");
    let (code, out, _) = run(state, &["config", "get", "tabs.max_loaded"]).await;
    assert_eq!((code, out.as_str()), (0, "2\tflag\n"));
    let key = "view.cursor_ref_actions";
    let (code, out, err) = run(state, &["config", "set", key, "off"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("next hosted ref action"), "{out}");
    let (code, out, _) = run(state, &["config", "get", key]).await;
    assert_eq!((code, out.as_str()), (0, "off\tfile\n"));

    // Only the owner reads them; an agent's workspace token cannot.
    let socket = state.join("browser.sock");
    let owner = std::fs::read_to_string(state.join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let token = owner.create_workspace().await.unwrap().token;
    let mut agent = Client::connect(&socket, &token).await.unwrap();
    assert!(agent.browser().settings().await.is_err());
}
