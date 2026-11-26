use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use clast_browser_sdk::Endpoint;
use tokio::time::{sleep, timeout};

pub struct Daemon(pub Child, tempfile::TempDir);

impl Drop for Daemon {
    fn drop(&mut self) {
        // Let the daemon shut down Chromium and remove its temporary profile.
        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        for _ in 0..100 {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn build_daemon() -> PathBuf {
    // Cargo does not expose CARGO_BIN_EXE for a sibling package. Build the
    // real binary from this checkout, even for `cargo test -p clast-browser-shell`.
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

pub async fn start() -> (Daemon, Endpoint) {
    start_with_settings(None).await
}

pub async fn start_with_settings(settings: Option<&str>) -> (Daemon, Endpoint) {
    let daemon = build_daemon();
    let state = tempfile::tempdir().unwrap();
    if let Some(settings) = settings {
        std::fs::write(state.path().join("settings.toml"), settings).unwrap();
    }
    let socket = state.path().join("browser.sock");
    let mut daemon = Daemon(
        Command::new(daemon)
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .spawn()
            .unwrap(),
        state,
    );
    // The socket file appears at bind, before the daemon listens: wait
    // until a connection is accepted and the owner token is written.
    let owner = daemon.1.path().join("owner-token");
    timeout(Duration::from_secs(120), async {
        while !owner.exists() || tokio::net::UnixStream::connect(&socket).await.is_err() {
            assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let endpoint = Endpoint {
        socket,
        state_dir: Some(daemon.1.path().into()),
        token: None,
        host_token: None,
    };
    (daemon, endpoint)
}
