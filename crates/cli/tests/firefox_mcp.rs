//! `clast-browser mcp --engine firefox` (issue #16): an agent drives a page
//! in Firefox over MCP stdio, against a real `clast-browser serve` that
//! starts the pinned Firefox (downloaded on first run). Linux only.
//!
//! Keeps its own test pool so real Firefox startup cannot delay CLI contract tests.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};

/// Longest wait for one reply: the first call may download Firefox.
const REPLY_TIMEOUT: Duration = Duration::from_secs(180);

/// A running service in a short temporary state directory (socket paths are
/// short); stopped with SIGTERM so it stops its Firefox host.
struct Service {
    child: Child,
    state: tempfile::TempDir,
}

impl Service {
    async fn start() -> Self {
        let state = tempfile::Builder::new()
            .prefix("cbff")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = state.path().join("browser.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
            .arg("serve")
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut service = Self { child, state };
        let deadline = Instant::now() + Duration::from_secs(30);
        while clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
        {
            if let Some(status) = service.child.try_wait().unwrap() {
                panic!("clast-browser serve exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "the service did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        service
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `clast-browser mcp` for the service in `state`, in a harness session.
fn mcp_command(state: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"));
    cmd.arg("mcp")
        .env_remove("CLAST_BROWSER_TOKEN")
        .env_remove("CLAST_BROWSER_ENGINE")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env("CLAST_BROWSER_SOCKET", state.join("browser.sock"))
        .env("T3CODE_THREAD_ID", "firefox-mcp-test")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// One MCP server process, spoken to over its stdio.
struct Mcp {
    _child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    lines: Lines<BufReader<tokio::process::ChildStdout>>,
    next_id: u64,
}

impl Mcp {
    async fn start(mut cmd: tokio::process::Command) -> Self {
        let mut child = cmd.spawn().unwrap();
        let mut mcp = Self {
            stdin: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            _child: child,
            next_id: 1,
        };
        let init = mcp
            .rpc("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }))
            .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
        let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        mcp.stdin
            .write_all(format!("{ready}\n").as_bytes())
            .await
            .unwrap();
        mcp
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = tokio::time::timeout(REPLY_TIMEOUT, self.lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("no reply to {method} within {REPLY_TIMEOUT:?}"))
            .unwrap()
            .expect("server closed stdout");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    /// A tool call: (is_error, its text, the reply's identity line).
    async fn tool(&mut self, name: &str, args: Value) -> (bool, String, String) {
        let reply = self
            .rpc("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        assert!(reply.get("error").is_none(), "{name}: {reply}");
        let result = &reply["result"];
        let mut texts: Vec<String> = result["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str().map(str::to_owned))
            .collect();
        let identity = texts
            .pop_if(|t| t.starts_with("browser: "))
            .unwrap_or_default();
        (result["isError"] == true, texts.join("\n"), identity)
    }

    /// A tool that must succeed, in Firefox; returns its text.
    async fn ok(&mut self, name: &str, args: Value) -> String {
        let (err, text, identity) = self.tool(name, args).await;
        assert!(!err, "{name} failed: {text}");
        assert!(
            identity.starts_with("browser: firefox"),
            "{name}: {identity:?}"
        );
        text
    }
}

/// Serves `fixtures/` on 127.0.0.1; returns the base URL.
async fn fixtures() -> String {
    let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let dir = dir.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let name = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/');
                let page = (!name.is_empty() && !name.contains(['/', '\\', '?']))
                    .then(|| std::fs::read_to_string(dir.join(name)).ok())
                    .flatten();
                let (status, body) = match page {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", String::new()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

/// The ref on the snapshot line that contains `needle`.
fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in\n{snapshot}"));
    let start = line.find("[ref=").expect("line has a ref") + 5;
    line[start..].split(']').next().unwrap().to_owned()
}

/// The tab id in "opened tab t1".
fn tab_of(opened: &str) -> String {
    let id = opened.split_whitespace().nth(2);
    id.unwrap_or_else(|| panic!("no tab in {opened:?}"))
        .to_owned()
}

#[tokio::test]
async fn an_agent_drives_firefox_over_mcp() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut cmd = mcp_command(service.state.path());
    cmd.args(["--engine", "firefox"]);
    let mut mcp = Mcp::start(cmd).await;

    let opened = mcp
        .ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    let counter = tab_of(&opened);
    let page = mcp.ok("snapshot", json!({ "tab": counter })).await;
    assert!(page.contains("Count: 0"), "{page}");
    mcp.ok(
        "click",
        json!({ "tab": counter, "ref": ref_of(&page, "Add one") }),
    )
    .await;
    let page = mcp.ok("snapshot", json!({ "tab": counter })).await;
    assert!(page.contains("Count: 1"), "{page}");

    let opened = mcp
        .ok("open", json!({ "url": format!("{base}/form.html") }))
        .await;
    let form = tab_of(&opened);
    let page = mcp.ok("snapshot", json!({ "tab": form })).await;
    let name = ref_of(&page, "Name");
    mcp.ok("fill", json!({ "tab": form, "ref": name, "text": "Ada" }))
        .await;
    let page = mcp.ok("snapshot", json!({ "tab": form })).await;
    assert!(page.contains("Hello Ada"), "{page}");

    // What Firefox lacks is a readable tool error, and the server goes on.
    let gesture = json!({ "kind": "click", "x": 1, "y": 1 });
    let (err, text, _) = mcp
        .tool(
            "pointer",
            json!({ "tab": form, "ref": name, "gesture": gesture }),
        )
        .await;
    assert!(err && text.starts_with("unsupported: "), "{text}");
    mcp.ok("snapshot", json!({ "tab": form })).await;
}

#[tokio::test]
async fn the_engine_variable_picks_firefox_and_an_explicit_token_wins() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut cmd = mcp_command(service.state.path());
    cmd.env("CLAST_BROWSER_ENGINE", "firefox");
    let mut mcp = Mcp::start(cmd).await;
    let opened = mcp
        .ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    assert!(opened.starts_with("opened tab"), "{opened}");
    drop(mcp);

    // A token names its workspace: the engine choice is ignored, said once.
    let mut cmd = mcp_command(service.state.path());
    cmd.args(["--engine", "firefox"])
        .env("CLAST_BROWSER_TOKEN", "not-a-token")
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().await.unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("engine choice is ignored"), "{stderr}");
}

#[test]
fn an_unknown_engine_fails_at_start() {
    for (args, var) in [(&["--engine", "unknown"][..], None), (&[], Some("unknown"))] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clast-browser"));
        cmd.arg("mcp").args(args).env_remove("CLAST_BROWSER_ENGINE");
        if let Some(var) = var {
            cmd.env("CLAST_BROWSER_ENGINE", var);
        }
        let out = cmd.stdin(Stdio::null()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("unknown engine \"unknown\"") && stderr.contains("firefox"),
            "{stderr}"
        );
    }
}
