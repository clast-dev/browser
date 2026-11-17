//! #611 contract: each MCP tool, driven over stdio on the real
//! `clast-browser-mcp` binary, against a real service and Chromium running in
//! this test process and the pages in `browser/fixtures/`.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{Capability, Engine};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use clast_browser_service::{Config, Service};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Longest wait for one reply. Navigations time out on their own well before.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// The test's handle on the one Chromium, shared with the service so the
/// test can count its pages.
struct Shared(Arc<Chromium>);

impl Engine for Shared {
    type Context = <Chromium as Engine>::Context;

    fn capabilities(&self) -> &'static [Capability] {
        self.0.capabilities()
    }

    async fn create_context(&self) -> clast_browser_engine::Result<Self::Context> {
        self.0.create_context().await
    }

    fn exited(&self) -> bool {
        self.0.exited()
    }
}

/// A service with real Chromium on a socket in a temporary state dir that
/// holds `owner-token`, the layout `clast-browserd` writes.
struct Browser {
    chromium: Arc<Chromium>,
    state: tempfile::TempDir,
}

impl Browser {
    async fn pages(&self) -> usize {
        self.chromium.page_count().await.unwrap()
    }
}

async fn browser() -> Browser {
    browser_with(None).await
}

/// `max_loaded_tabs` caps loaded tabs per workspace, so tests can make the
/// service unload one.
async fn browser_with(max_loaded_tabs: Option<usize>) -> Browser {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    let state = tempfile::tempdir().unwrap();
    let chromium = Arc::new(Chromium::launch(&exe, &opts).await.unwrap());
    let config = Config {
        files_dir: state.path().join("files"),
        max_loaded_tabs,
        relaunch: None,
    };
    let (service, owner) = Service::with_config(Shared(Arc::clone(&chromium)), config);
    std::fs::write(state.path().join("owner-token"), owner).unwrap();
    let listener = tokio::net::UnixListener::bind(state.path().join("browser.sock")).unwrap();
    tokio::spawn(service.serve(listener));
    Browser { chromium, state }
}

/// One `clast-browser-mcp` process, spoken to over its stdio.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Mcp {
    async fn start(state_dir: &Path) -> Self {
        Self::start_with(|cmd| {
            cmd.env_remove("CLAST_BROWSER_TOKEN")
                .env_remove("CLAST_BROWSER_SOCKET")
                .env("CLAST_BROWSER_STATE_DIR", state_dir);
        })
        .await
    }

    async fn start_with(configure: impl FnOnce(&mut Command)) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clast-browser-mcp"));
        configure(&mut cmd);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut mcp = Self {
            stdin: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            next_id: 1,
        };
        let init = mcp
            .rpc("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }))
            .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "{init}");
        mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        mcp
    }

    async fn send(&mut self, msg: Value) {
        let mut line = msg.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
    }

    /// Sends a request; returns its id without waiting.
    async fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        id
    }

    /// The next message, failing the test instead of hanging when the
    /// server stays silent.
    async fn recv(&mut self, waiting_for: &str) -> Value {
        let line = tokio::time::timeout(REPLY_TIMEOUT, self.lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("no reply within {REPLY_TIMEOUT:?} to {waiting_for}"))
            .unwrap()
            .expect("server closed stdout");
        serde_json::from_str(&line).unwrap()
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params).await;
        let reply = self.recv(&format!("{method} (id {id})")).await;
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    /// Calls a tool; returns (is_error, its content items).
    async fn tool(&mut self, name: &str, args: Value) -> (bool, Vec<Value>) {
        let reply = self
            .rpc("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        // A protocol error is never a tool result, failed or not.
        assert!(
            reply.get("error").is_none(),
            "{name}: protocol error {reply}"
        );
        let result = &reply["result"];
        let content = result["content"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: no content array in {reply}"))
            .clone();
        (result["isError"] == true, content)
    }

    /// A tool that must succeed; returns its text.
    async fn ok(&mut self, name: &str, args: Value) -> String {
        let (err, content) = self.tool(name, args).await;
        let text = text(&content);
        assert!(!err, "{name} failed: {text}");
        text
    }

    /// A tool that must fail; returns its error text.
    async fn err(&mut self, name: &str, args: Value) -> String {
        let (err, content) = self.tool(name, args).await;
        let text = text(&content);
        assert!(err, "{name} succeeded: {text}");
        text
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn text(content: &[Value]) -> String {
    content
        .iter()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn fixture_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures"))
}

/// Serves `browser/fixtures/` on 127.0.0.1; returns the base URL.
async fn fixtures() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let name = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/');
                if name == "slow" {
                    // Never answers, so a navigation here stays in flight.
                    return std::future::pending::<()>().await;
                }
                let body = (!name.is_empty() && !name.contains(['/', '\\']))
                    .then(|| std::fs::read_to_string(fixture_dir().join(name)).ok())
                    .flatten();
                let (status, body) = match body {
                    Some(b) => ("200 OK", b),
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

#[tokio::test]
async fn lists_the_tools() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    let reply = mcp.rpc("tools/list", json!({})).await;
    let names: Vec<&str> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "open",
            "navigate",
            "snapshot",
            "click",
            "type",
            "screenshot",
            "tabs",
            "close"
        ]
    );
}

#[tokio::test]
async fn open_snapshot_and_click_change_the_page() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;

    let opened = mcp
        .ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    assert!(opened.starts_with("opened tab t1\ntab t1 at "), "{opened}");
    assert!(opened.contains("Counter"), "{opened}");

    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    assert!(snap.contains("<<<untrusted-page-content"), "{snap}");
    let button = ref_of(&snap, r#"button "Add one""#);

    let clicked = mcp.ok("click", json!({ "tab": "t1", "ref": button })).await;
    assert!(clicked.contains("take a snapshot"), "{clicked}");
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    assert!(snap.contains(r#"heading "Count: 1""#), "{snap}");
}

#[tokio::test]
async fn type_navigate_and_screenshot() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/form.html") }))
        .await;

    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    let name = ref_of(&snap, r#"textbox "Name""#);
    mcp.ok("type", json!({ "tab": "t1", "ref": name, "text": "Ada" }))
        .await;
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    assert!(snap.contains("Hello Ada"), "{snap}");

    let moved = mcp
        .ok(
            "navigate",
            json!({ "tab": "t1", "url": format!("{base}/other.html") }),
        )
        .await;
    assert!(
        moved.contains("/other.html") && moved.contains("Other"),
        "{moved}"
    );
    // The old ref belonged to the form page.
    let stale = mcp
        .err("type", json!({ "tab": "t1", "ref": name, "text": "x" }))
        .await;
    assert!(stale.starts_with("stale_ref: "), "{stale}");

    let (err, content) = mcp.tool("screenshot", json!({ "tab": "t1" })).await;
    assert!(!err);
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/png");
    let data = content[0]["data"].as_str().unwrap();
    assert!(data.starts_with("iVBORw0KGgo"), "not a PNG");
}

#[tokio::test]
async fn tabs_lists_and_close_removes() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    mcp.ok("open", json!({})).await;

    let tabs = mcp.ok("tabs", json!({})).await;
    assert!(
        tabs.contains("tab t1 at ") && tabs.contains("tab t2 at about:blank"),
        "{tabs}"
    );

    assert_eq!(
        mcp.ok("close", json!({ "tab": "t1" })).await,
        "closed tab t1"
    );
    let tabs = mcp.ok("tabs", json!({})).await;
    assert!(
        !tabs.contains("tab t1") && tabs.contains("tab t2"),
        "{tabs}"
    );
    let gone = mcp.err("snapshot", json!({ "tab": "t1" })).await;
    assert!(gone.starts_with("unknown_tab: "), "{gone}");
}

#[tokio::test]
async fn bad_calls_are_tool_errors() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    let missing = mcp.err("snapshot", json!({})).await;
    assert!(missing.starts_with("bad_request: "), "{missing}");
    // An unknown tool is a protocol error, not a tool result.
    let reply = mcp
        .rpc("tools/call", json!({ "name": "teleport", "arguments": {} }))
        .await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    let reply = mcp.rpc("resources/list", json!({})).await;
    assert_eq!(reply["error"]["code"], -32601, "{reply}");
}

#[tokio::test]
async fn two_clients_share_one_browser_but_not_tabs() {
    let (browser, base) = (browser().await, fixtures().await);
    let pages = browser.pages().await;
    let mut first = Mcp::start(browser.state.path()).await;
    let mut second = Mcp::start(browser.state.path()).await;

    let (a, b) = tokio::join!(
        first.ok("open", json!({ "url": format!("{base}/counter.html") })),
        second.ok("open", json!({ "url": format!("{base}/other.html") })),
    );
    assert!(a.contains("Counter") && b.contains("Other"), "{a}\n{b}");

    // Both tabs are pages of the one browser this test started.
    assert_eq!(browser.pages().await, pages + 2);
    // Each client sees only its own workspace's tab.
    let mine = first.ok("tabs", json!({})).await;
    assert!(
        mine.contains("counter.html") && !mine.contains("other.html"),
        "{mine}"
    );
    let theirs = second.ok("tabs", json!({})).await;
    assert!(
        theirs.contains("other.html") && !theirs.contains("counter.html"),
        "{theirs}"
    );
    // Closing "t1" in the second client closes its own tab, never the first's.
    second.ok("close", json!({ "tab": "t1" })).await;
    first.ok("snapshot", json!({ "tab": "t1" })).await;
}

#[tokio::test]
async fn malformed_messages_get_invalid_request() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    for bad in [
        json!(42),
        json!([]),
        json!({}),
        json!({ "jsonrpc": "1.0", "id": 1, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": { "x": 1 }, "method": "tools/call", "params": { "name": "open" } }),
    ] {
        mcp.send(bad.clone()).await;
        let reply = mcp.recv(&bad.to_string()).await;
        assert_eq!(reply["error"]["code"], -32600, "{bad} -> {reply}");
    }
    // None of them opened a tab.
    assert_eq!(mcp.ok("tabs", json!({})).await, "no open tabs");
}

#[tokio::test]
async fn arguments_of_the_wrong_type_are_refused() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    for args in [
        json!({ "url": 123 }),
        json!({ "url": null }),
        json!({ "link": "x" }),
    ] {
        let err = mcp.err("open", args.clone()).await;
        assert!(err.starts_with("bad_request: "), "{args}: {err}");
    }
    assert_eq!(mcp.ok("tabs", json!({})).await, "no open tabs");
}

#[tokio::test]
async fn a_slow_call_still_answers_ping_and_can_be_cancelled() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({})).await;

    let slow = mcp
        .request(
            "tools/call",
            json!({ "name": "navigate", "arguments": { "tab": "t1", "url": format!("{base}/slow") } }),
        )
        .await;
    let ping = mcp.rpc("ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    mcp.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": slow },
    }))
    .await;
    // The next call runs on a new connection to the same workspace, and the
    // cancelled request never gets a reply.
    let tabs = mcp.ok("tabs", json!({})).await;
    assert!(tabs.contains("tab t1 at "), "{tabs}");
}

#[tokio::test]
async fn bad_calls_never_reach_the_service() {
    // No daemon and no owner token: a call that connected would fail with a
    // connection error, so bad_request proves it was refused first.
    let empty = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::start(empty.path()).await;
    for (tool, args) in [
        ("snapshot", json!({})),
        ("open", json!({ "url": 1 })),
        ("type", json!({ "tab": "t1", "ref": "e1" })),
    ] {
        let err = mcp.err(tool, args.clone()).await;
        assert!(err.starts_with("bad_request: "), "{tool} {args}: {err}");
    }
}

#[tokio::test]
async fn an_explicit_socket_and_token_need_no_home() {
    let browser = browser().await;
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let grant = clast_browser_sdk::Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    assert_eq!(mcp.ok("tabs", json!({})).await, "no open tabs");
}

#[tokio::test]
async fn an_oversized_line_is_refused_and_the_server_carries_on() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    let huge = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(2 << 20));
    mcp.stdin.write_all(huge.as_bytes()).await.unwrap();
    let reply = mcp.recv("the oversized line").await;
    assert_eq!(reply["error"]["code"], -32600, "{reply}");
    assert_eq!(mcp.rpc("ping", json!({})).await["result"], json!({}));
}

#[tokio::test]
async fn cancelling_the_first_call_keeps_its_workspace() {
    let (browser, base) = (browser().await, fixtures().await);
    let pages = browser.pages().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    let first = mcp
        .request(
            "tools/call",
            json!({ "name": "open", "arguments": { "url": format!("{base}/slow") } }),
        )
        .await;
    // The page exists once the workspace was minted and the open is in flight.
    let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
    while browser.pages().await == pages {
        assert!(std::time::Instant::now() < deadline, "open never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Without the owner token, only the already-minted workspace is reachable.
    std::fs::remove_file(browser.state.path().join("owner-token")).unwrap();
    mcp.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": first },
    }))
    .await;
    mcp.ok("tabs", json!({})).await;
}

#[tokio::test]
async fn calls_beyond_the_queue_limit_are_refused() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({})).await;
    let slow = mcp
        .request(
            "tools/call",
            json!({ "name": "navigate", "arguments": { "tab": "t1", "url": format!("{base}/slow") } }),
        )
        .await;
    let mut waiting = Vec::new();
    for _ in 0..32 {
        waiting.push(
            mcp.request("tools/call", json!({ "name": "tabs", "arguments": {} }))
                .await,
        );
    }
    let refused = mcp
        .rpc("tools/call", json!({ "name": "tabs", "arguments": {} }))
        .await;
    assert_eq!(refused["error"]["code"], -32000, "{refused}");

    mcp.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": slow },
    }))
    .await;
    for id in waiting {
        let reply = mcp.recv(&format!("queued tabs (id {id})")).await;
        assert_eq!(reply["id"], id, "{reply}");
        assert!(reply["result"]["isError"] != true, "{reply}");
    }
}

#[tokio::test]
async fn calls_sent_before_stdin_closes_still_get_replies() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut child = Command::new(env!("CARGO_BIN_EXE_clast-browser-mcp"))
        .env_remove("CLAST_BROWSER_TOKEN")
        .env_remove("CLAST_BROWSER_SOCKET")
        .env("CLAST_BROWSER_STATE_DIR", browser.state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "open", "arguments": { "url": format!("{base}/counter.html") } } });
    stdin
        .write_all(format!("{call}\n").as_bytes())
        .await
        .unwrap();
    drop(stdin); // EOF while the open is still running

    let mut out = String::new();
    tokio::time::timeout(
        REPLY_TIMEOUT,
        child.stdout.take().unwrap().read_to_string(&mut out),
    )
    .await
    .expect("server did not exit after EOF")
    .unwrap();
    let reply: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(reply["id"], 1, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("opened tab t1"),
        "{reply}"
    );
}

#[tokio::test]
async fn a_reload_after_unloading_is_reported_before_the_result() {
    // One loaded tab per workspace: opening a second unloads the first.
    let (browser, base) = (browser_with(Some(1)).await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    mcp.ok("open", json!({ "url": format!("{base}/other.html") }))
        .await;

    let (err, content) = mcp.tool("snapshot", json!({ "tab": "t1" })).await;
    assert!(!err, "{content:?}");
    let notice = content[0]["text"].as_str().unwrap();
    assert!(
        notice.starts_with("notice: tab t1 had been unloaded") && notice.contains("counter.html"),
        "{notice}"
    );
    assert!(content[1]["text"].as_str().unwrap().contains("Count: 0"));
    // Reported once: the next call on the loaded tab has no notice.
    let again = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    assert!(!again.contains("notice:"), "{again}");
}
