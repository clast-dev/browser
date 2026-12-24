//! #628: at the service's session limit an unattended CLI run or MCP call
//! fails at once, or waits in line while `CLAST_BROWSER_SESSION_WAIT` says
//! so, and leaves the line when it is cancelled.

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{Endpoint, SessionState};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use super::workflow::processes;

struct Env {
    state: tempfile::TempDir,
    owner: Endpoint,
    daemon: Child,
}

fn command(state: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_clast-browser"));
    cmd.args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env("CLAST_BROWSER_AUTOSTART", "off")
        .envs(env.iter().copied())
        .kill_on_drop(true);
    cmd
}

async fn start() -> Env {
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let owner = Endpoint {
        socket: socket.clone(),
        state_dir: Some(state.path().to_owned()),
        token: None,
        host_token: None,
    };
    let mut daemon = command(
        state.path(),
        &["serve", "--max-sessions", "1", "--scan-ports", "off"],
        // The flag wins.
        &[("CLAST_BROWSER_MAX_SESSIONS", "5")],
    )
    .arg("--socket")
    .arg(&socket)
    .arg("--state-dir")
    .arg(state.path())
    .spawn()
    .unwrap();
    let started = Instant::now();
    while owner.list_sessions().await.is_err() {
        assert!(daemon.try_wait().unwrap().is_none(), "the daemon exited");
        assert!(started.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Env {
        state,
        owner,
        daemon,
    }
}

impl Env {
    fn workspace(&self, env: &[(&str, &str)]) -> Command {
        command(self.state.path(), &["workspace", "--unattended"], env)
    }

    async fn waiting(&self, count: usize) {
        let started = Instant::now();
        while self.owner.waiting_sessions().await.unwrap().len() != count {
            assert!(started.elapsed() < Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn text(out: &Output) -> (bool, String, String) {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (out.status.success(), text(&out.stdout), text(&out.stderr))
}

#[tokio::test]
async fn an_unattended_run_fails_fast_or_waits_and_says_why() {
    let env = start().await;
    let (ok, out, err) = text(&env.workspace(&[]).output().await.unwrap());
    assert!(
        ok && out.starts_with("export CLAST_BROWSER_TOKEN="),
        "{err}"
    );

    let (ok, out, err) = text(&env.workspace(&[]).output().await.unwrap());
    assert!(!ok && out.is_empty(), "{out}");
    assert!(
        err.contains("sessions running: 1 of at most 1; set CLAST_BROWSER_SESSION_WAIT=5m"),
        "{err}"
    );
    let bad = [("CLAST_BROWSER_SESSION_WAIT", "2h")];
    let (ok, _, err) = text(&env.workspace(&bad).output().await.unwrap());
    assert!(!ok && err.contains("wants a time up to 1h"), "{err}");

    let wait = [("CLAST_BROWSER_SESSION_WAIT", "60s")];
    let mut waits = env
        .workspace(&wait)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = String::new();
    BufReader::new(waits.stderr.as_mut().unwrap())
        .read_line(&mut said)
        .await
        .unwrap();
    let why = "requests in line: 1, the first held back by sessions running: 1 of at most 1";
    assert!(said.contains(why), "{said}");
    let list = ["sessions", "waiting"];
    let listed = command(env.state.path(), &list, &[]).output().await;
    let (_, out, _) = text(&listed.unwrap());
    assert!(
        out.ends_with("\tsessions running: 1 of at most 1\n"),
        "{out}"
    );

    // Ctrl-C: it leaves the line, and the next one gets the place.
    waits.kill().await.unwrap();
    env.waiting(0).await;
    let next = env.workspace(&wait).stdout(Stdio::piped()).spawn().unwrap();
    env.waiting(1).await;
    env.owner.end_session("w1").await.unwrap();
    let (ok, out, _) = text(&next.wait_with_output().await.unwrap());
    assert!(
        ok && out.starts_with("export CLAST_BROWSER_TOKEN="),
        "{out}"
    );
    let running = env.owner.list_sessions().await.unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].state, SessionState::Active);

    // A service that stops keeps nobody waiting.
    let last = env.workspace(&wait).stdout(Stdio::piped()).spawn().unwrap();
    env.waiting(1).await;
    processes::terminate(env.daemon.id().expect("the daemon runs"));
    let ended = tokio::time::timeout(Duration::from_secs(20), last.wait_with_output());
    let (ok, out, _) = text(&ended.await.expect("it still waits").unwrap());
    assert!(!ok && out.is_empty(), "{out}");
}

#[tokio::test]
async fn a_cancelled_mcp_call_leaves_the_line() {
    let env = start().await;
    assert!(env.workspace(&[]).status().await.unwrap().success());
    let mut mcp = command(
        env.state.path(),
        &["mcp", "--unattended"],
        &[("CLAST_BROWSER_SESSION_WAIT", "60s")],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .spawn()
    .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut send = async |message: serde_json::Value| {
        let line = format!("{message}\n");
        stdin.write_all(line.as_bytes()).await.unwrap();
    };
    send(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "cli-test", "version": "0"}
        }}),
    )
    .await;
    send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "tabs", "arguments": {}}}))
    .await;
    env.waiting(1).await;
    send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 2}}),
    )
    .await;
    env.waiting(0).await;
    assert_eq!(env.owner.list_sessions().await.unwrap().len(), 1);
}
