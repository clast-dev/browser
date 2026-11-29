//! #904: `clast-browserd` refuses to start on a bad `settings.toml` or a
//! bad setting variable, naming the key, before it touches Chromium.

use std::process::Command;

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

    std::fs::write(&file, "[tabs]\nmax_loaded = 3\n").unwrap();
    let (code, stderr) = start(dir.path(), &[("CLAST_BROWSER_ENGINE_SLEEP_AFTER", "1w")]);
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.starts_with("config_invalid: CLAST_BROWSER_ENGINE_SLEEP_AFTER: "),
        "{stderr}"
    );

    // A good file gets past the settings: the daemon listens, even with no
    // Chromium, which it only needs for a call (#924).
    let socket = dir.path().join("browser.sock");
    let mut daemon = command(dir.path(), &[]).spawn().unwrap();
    let started = std::time::Instant::now();
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(daemon.try_wait().unwrap().is_none(), "the daemon exited");
        assert!(started.elapsed().as_secs() < 5, "the daemon never listened");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
}
