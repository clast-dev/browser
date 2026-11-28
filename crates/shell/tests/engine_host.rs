//! #23: a WebKit workspace against a real clast-browserd, which starts this
//! app windowless (`--engine-host`) from beside itself and hands it the
//! workspace. The page runs with no window the person sees.
#![cfg(target_os = "macos")]

use std::process::Command;
use std::time::Duration;

use clast_browser_sdk::Client;
use tokio::time::{sleep, timeout};

#[path = "support/daemon.rs"]
mod daemon;

/// Ends the engine host this test's daemon started: it runs in its own
/// process group and outlives the daemon.
struct EngineHost(String);

impl Drop for EngineHost {
    fn drop(&mut self) {
        let _ = Command::new("pkill").args(["-f", &self.0]).status();
    }
}

#[tokio::test]
async fn the_daemon_starts_the_app_windowless_and_its_page_runs() {
    let shell = env!("CARGO_BIN_EXE_clast-browser-shell");
    let (_daemon, endpoint) = daemon::start().await;
    // The daemon looks for the app beside itself.
    let beside = daemon::build_daemon().with_file_name("clast-browser-shell");
    assert_eq!(
        beside,
        std::path::Path::new(shell),
        "the app is built beside the daemon"
    );
    let _host = EngineHost(format!("^{shell} --engine-host"));

    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let grant = Client::connect(&endpoint.socket, &owner)
        .await
        .unwrap()
        .create_webkit_workspace()
        .await
        .unwrap();
    assert_eq!(grant.host_token, "", "no client hosts this workspace");

    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let page = "data:text/html,<title>hidden</title><p id=p>waiting</p>\
                <script>let n=0;setInterval(()=>{n++;if(n==5)p.textContent='ticked'},50)</script>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            let snapshot = agent.snapshot(&tab).await.unwrap();
            if snapshot.content.text.contains("ticked") {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the hidden page's timers ran");
}
