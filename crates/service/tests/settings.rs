//! #904: `clast-browserd` refuses to start on a bad `settings.toml` or a
//! bad setting variable, naming the key, before it touches Chromium.

use std::process::Command;

fn start(state_dir: &std::path::Path, env: &[(&str, &str)]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
        .arg("--socket")
        .arg(state_dir.join("browser.sock"))
        .arg("--state-dir")
        .arg(state_dir)
        // A start that got past the settings would fail here, not hang.
        .arg("--chrome")
        .arg(state_dir.join("no-chrome"))
        .env_remove("CLAST_BROWSER_UNLOAD_IDLE_AFTER")
        .env_remove("CLAST_BROWSER_EXIT_IDLE_AFTER")
        .env_remove("CLAST_BROWSER_MAX_LOADED_TABS")
        .env_remove("CLAST_BROWSER_SESSION_REAP_AFTER")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_bad_file_or_variable_refuses_the_start_naming_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.toml");
    for (text, key) in [
        ("[tabs]\nmax_loaded = 0\n", "tabs.max_loaded"),
        ("[tabs]\nunload_idle = \"1m\"\n", "tabs.unload_idle"),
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
    let (code, stderr) = start(dir.path(), &[("CLAST_BROWSER_EXIT_IDLE_AFTER", "1d")]);
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.starts_with("config_invalid: CLAST_BROWSER_EXIT_IDLE_AFTER: "),
        "{stderr}"
    );

    // A good file gets past the settings to the missing Chromium.
    let (code, stderr) = start(dir.path(), &[]);
    assert_eq!(code, 1, "{stderr}");
    assert!(!stderr.contains("config_invalid"), "{stderr}");
}
