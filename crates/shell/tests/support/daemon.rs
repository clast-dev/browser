use std::process::{Child, Command};
use std::time::Duration;

use clast_browser_sdk::Endpoint;
use tokio::time::{sleep, timeout};

#[path = "../../../../tests/support/build_daemon.rs"]
mod build;
pub use build::build_daemon;

/// The daemon and its state directory, which holds `browser.sock`.
pub struct Daemon(pub Child, pub tempfile::TempDir);

impl Drop for Daemon {
    fn drop(&mut self) {
        // Another process can have the number of one that a test ended.
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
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

#[allow(dead_code, reason = "each test binary uses one of the starts")]
pub async fn start() -> (Daemon, Endpoint) {
    start_with_settings(Some("[newtab]\nscan_ports = \"off\"\n")).await
}

/// [`start`] with a prompt for each agent that joins.
#[allow(dead_code, reason = "each test binary uses one of the starts")]
pub async fn start_asking() -> (Daemon, Endpoint) {
    let settings = "[newtab]\nscan_ports = \"off\"\n[sessions]\nauto_allow_join = \"off\"\n";
    start_with_settings(Some(settings)).await
}

pub async fn start_with_settings(settings: Option<&str>) -> (Daemon, Endpoint) {
    start_from(build_daemon(), settings).await
}

/// [`start_with_settings`] with the daemon binary `daemon`, such as the one
/// in a built app bundle.
pub async fn start_from(daemon: std::path::PathBuf, settings: Option<&str>) -> (Daemon, Endpoint) {
    let state = tempfile::tempdir().unwrap();
    if let Some(settings) = settings {
        std::fs::write(state.path().join("settings.toml"), settings).unwrap();
    }
    start_in(daemon, state).await
}

/// Starts `daemon` on `state`, which may hold what an earlier one kept.
pub async fn start_in(daemon: std::path::PathBuf, state: tempfile::TempDir) -> (Daemon, Endpoint) {
    let socket = state.path().join("browser.sock");
    // The same window on every machine: without one it follows the screen.
    let window = state.path().join("shell-window");
    if !window.exists() {
        std::fs::write(window, r#"{"size":[960,640]}"#).unwrap();
    }
    let mut daemon = Daemon(
        Command::new(daemon)
            // Discovery in a test window must never offer the developer's sites.
            .env("PORTLESS_ROUTES", state.path().join("routes.json"))
            // It would override the test's own settings file.
            .env_remove("CLAST_BROWSER_AUTO_ALLOW_JOIN")
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            // The same on every machine: unset, it follows the main screen.
            .args(["--window-size", "800x600"])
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
