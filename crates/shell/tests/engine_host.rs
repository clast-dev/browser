//! #23: a WebKit workspace against a real clast-browserd, which starts this
//! app windowless (`--engine-host`) from beside itself and hands it the
//! workspace. The page runs at full speed with no window the person sees.
#![cfg(target_os = "macos")]

use std::path::Path;
use std::time::{Duration, Instant};

use clast_browser_sdk::{Client, Tab};
use tokio::time::{sleep, timeout};

#[path = "support/daemon.rs"]
mod daemon;

/// Ends the engine host this test's daemon started, by the process id
/// behind its instance socket: it runs in its own process group and
/// outlives the daemon. Other sessions' apps are never touched.
struct EngineHost(i32);

impl EngineHost {
    /// The app listening on `instance`.
    async fn listening_on(instance: &Path) -> Self {
        let stream = tokio::net::UnixStream::connect(instance).await.unwrap();
        let pid = stream.peer_cred().unwrap().pid().expect("the app's pid");
        Self(pid)
    }
}

impl Drop for EngineHost {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .arg(self.0.to_string())
            .status();
    }
}

/// The page's tick count, read from its paragraph.
async fn ticks(agent: &mut Client, tab: &Tab) -> Option<u64> {
    let snapshot = agent.snapshot(tab).await.unwrap();
    let text = &snapshot.content.text;
    let at = text.find("count ")? + "count ".len();
    text[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[tokio::test]
async fn the_daemon_starts_the_app_windowless_and_its_page_runs_at_full_speed() {
    let shell = env!("CARGO_BIN_EXE_clast-browser-shell");
    let (_daemon, endpoint) = daemon::start().await;
    // The daemon looks for the app beside itself.
    let beside = daemon::build_daemon().with_file_name("clast-browser-shell");
    assert_eq!(
        beside,
        Path::new(shell),
        "the app is built beside the daemon"
    );

    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let grant = Client::connect(&endpoint.socket, &owner)
        .await
        .unwrap()
        .create_webkit_workspace()
        .await
        .unwrap();
    let _host = EngineHost::listening_on(&endpoint.socket.with_extension("shell.sock")).await;
    assert_eq!(grant.host_token, "", "no client hosts this workspace");

    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    // Counts animation frames. Timers keep running in a view in no window
    // (the unthrottle switches), but frames stop there
    // (`docs/view-hosting.md`, "Hidden WebKit tabs"): only a parked view
    // draws.
    let page = "data:text/html,<title>hidden</title><p id=p>count 0</p>\
                <script>let n=0;const f=()=>{p.textContent='count '+(++n);requestAnimationFrame(f)};\
                requestAnimationFrame(f)</script>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let first = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(n) = ticks(&mut agent, &tab).await.filter(|n| *n > 0) {
                return (n, Instant::now());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the hidden page drew a frame");
    sleep(Duration::from_secs(3)).await;
    let last = ticks(&mut agent, &tab).await.unwrap();
    let rate = (last - first.0) as f64 / first.1.elapsed().as_secs_f64();
    assert!(
        rate >= 20.0,
        "{rate:.1} frames/s; a parked page holds 20 or more"
    );
}
