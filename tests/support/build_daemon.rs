use std::path::PathBuf;
use std::process::Command;

/// Builds `clast-browserd` from this checkout and returns its path. Cargo
/// does not expose `CARGO_BIN_EXE` for a sibling package, so a test of
/// another crate (`cargo test -p clast-browser-cli`) builds it here.
pub fn build_daemon() -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "-p",
            "clast-browser-service",
            "--bin",
            "clast-browserd",
            "--message-format=json-render-diagnostics",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon build failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|message| {
            (message["target"]["name"] == "clast-browserd")
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .expect("Cargo reports the daemon executable")
}
