//! #611 and #614 contract: each MCP tool, driven over stdio on the real
//! `clast-browser-mcp` binary, against a real service and Chromium running in
//! this test process and the pages in `browser/fixtures/`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::{Capability, Engine};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use clast_browser_engine_fake::{DrivingEngine, FakeEngine};
use clast_browser_sdk::host::{Host, HostCalls, HostEvent, HostOp, HostResult, HostSender};
use clast_browser_sdk::{
    Client, Event, JoinEnd, ProfileHost, Subscription, Tab, WorkspaceEngine, WorkspaceGrant,
    WorkspaceOptions,
};
use clast_browser_service::{Config, Service};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[path = "../../../tests/support/https.rs"]
mod https;
#[path = "../../../tests/support/site_brief.rs"]
mod shop;

/// Longest wait for one reply. Navigations time out on their own well before.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest wait for a site brief fixture page to load. It only catches a page
/// that never loads; a loaded Linux host has taken over 10 s.
const FIXTURE_WAIT: Duration = Duration::from_secs(30);

/// The test's handle on the one Chromium, shared with the service so the
/// test can count its pages.
struct Shared(Arc<Chromium>);

impl Engine for Shared {
    type Context = <Chromium as Engine>::Context;

    fn name(&self) -> &'static str {
        self.0.name()
    }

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
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(Shared(Arc::clone(&chromium)), config);
    std::fs::write(state.path().join("owner-token"), owner).unwrap();
    let listener =
        clast_browser_os::local::Listener::bind(state.path().join("browser.sock")).unwrap();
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
    /// An MCP process outside any harness session: the test runner's own
    /// harness ids would otherwise make every process share one session.
    async fn start(state_dir: &Path) -> Self {
        Self::start_keyed(state_dir, None).await
    }

    /// An MCP process a harness started in session `key`, as T3 Code does.
    async fn start_keyed(state_dir: &Path, key: Option<&str>) -> Self {
        Self::start_configured(state_dir, key, None).await
    }

    async fn start_configured(state_dir: &Path, key: Option<&str>, mode: Option<&str>) -> Self {
        Self::start_with(|cmd| {
            cmd.env_remove("CLAST_BROWSER_TOKEN")
                .env_remove("CLAST_BROWSER_SOCKET")
                .env_remove("T3CODE_THREAD_ID")
                .env_remove("CLAUDE_CODE_SESSION_ID")
                .env_remove("CODEX_THREAD_ID")
                .env("CLAST_BROWSER_STATE_DIR", state_dir);
            if let Some(key) = key {
                cmd.env("T3CODE_THREAD_ID", key);
            }
            if let Some(mode) = mode {
                cmd.env("CLAST_BROWSER_MODE", mode);
            }
        })
        .await
    }

    async fn start_with(configure: impl FnOnce(&mut Command)) -> Self {
        let exe = Path::new(env!("CARGO_BIN_EXE_clast-browser-mcp"));
        Self::start_exe(exe, configure).await
    }

    async fn start_exe(exe: &Path, configure: impl FnOnce(&mut Command)) -> Self {
        let mut cmd = Command::new(exe);
        cmd.env_remove("CLAST_BROWSER_MODE")
            .env_remove("CLAST_BROWSER_ENGINE");
        configure(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        // #588: a file this binary just copied can still be open for writing
        // in another test's forked child until that child execs, and Linux
        // refuses to run it meanwhile (rust-lang/rust#114554).
        let mut tries = 0;
        let mut child = loop {
            match cmd.spawn() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                spawned => break spawned.unwrap(),
            }
        };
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
        let mut content = result["content"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: no content array in {reply}"))
            .clone();
        // The identity line closes a reply that has one; tests compare the
        // rest.
        if result["_meta"].get("clast.dev/identity").is_some() {
            let last = content.pop();
            assert!(
                last.as_ref()
                    .and_then(|l| l["text"].as_str())
                    .is_some_and(|t| t.starts_with("browser: ")),
                "{name}: no identity line in {reply}"
            );
        }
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

struct PairingFixture {
    state: tempfile::TempDir,
    socket: PathBuf,
    owner: Client,
    service: Arc<Service>,
}

struct ShownWorkspace {
    grant: WorkspaceGrant,
    requests: Client,
    events: Subscription,
    calls: HostCalls,
    sender: HostSender,
}

const PAIRING_WAIT: Duration = Duration::from_secs(5);

impl PairingFixture {
    async fn start() -> Self {
        Self::start_with(Vec::new()).await
    }

    async fn start_with(settings: Vec<clast_browser_sdk::settings::Setting>) -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
        let config = Config {
            files_dir: state.path().join("files"),
            max_loaded_tabs: None,
            relaunch: None,
            settings,
        };
        let (service, owner) = Service::with_config(FakeEngine, config);
        // The fixture answers prompts; `auto_allow_join` turns it back on.
        service.set_auto_allow_join(false);
        std::fs::write(state.path().join("owner-token"), &owner).unwrap();
        tokio::spawn(service.clone().serve(listener));
        let owner = Client::connect(&socket, &owner).await.unwrap();
        Self {
            state,
            socket,
            owner,
            service,
        }
    }

    async fn hosted(&mut self, title: Option<&str>) -> ShownWorkspace {
        let grant = self
            .owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap();
        let (calls, sender) = Host::connect(
            &self.socket,
            &grant.host_token,
            "webkit",
            &["open", "snapshot"],
        )
        .await
        .unwrap();
        let events = Client::connect(&self.socket, &grant.host_token)
            .await
            .unwrap()
            .subscribe()
            .await
            .unwrap();
        let mut requests = Client::connect(&self.socket, &grant.host_token)
            .await
            .unwrap();
        requests.browser().set_joinable(title).await.unwrap();
        ShownWorkspace {
            grant,
            requests,
            events,
            calls,
            sender,
        }
    }
}

impl ShownWorkspace {
    async fn next_event(&mut self) -> Event {
        tokio::time::timeout(PAIRING_WAIT, self.events.next())
            .await
            .expect("shell event in time")
            .unwrap()
            .unwrap()
    }

    async fn request(&mut self) -> u64 {
        self.request_for(false).await
    }

    /// The next join request, which must be for the project's own space or
    /// not, as `own` says.
    async fn request_for(&mut self, own: bool) -> u64 {
        match self.next_event().await {
            Event::JoinRequested {
                request,
                name,
                project,
                own_space,
                ..
            } => {
                assert_eq!(own_space, own);
                assert_eq!(name, "test", "MCP clientInfo names the requester");
                assert!(
                    project.is_some(),
                    "the server reports its working directory"
                );
                request
            }
            other => panic!("expected a join request, got {other:?}"),
        }
    }

    async fn next_open(&mut self) -> u64 {
        let call = tokio::time::timeout(PAIRING_WAIT, self.calls.next_call())
            .await
            .expect("MCP open reaches the host")
            .unwrap()
            .unwrap();
        assert!(matches!(call.call, HostOp::OpenTab { .. }), "{call:?}");
        call.id
    }
}

async fn start_tool(mcp: &mut Mcp, name: &str) -> u64 {
    mcp.request("tools/call", json!({ "name": name, "arguments": {} }))
        .await
}

/// #403: an MCP server older than the service says so in its first tool
/// result and its instructions, with both builds and what to do; a newer
/// or equal one says nothing.
#[tokio::test]
async fn an_outdated_mcp_names_both_builds_and_the_fix() {
    let fixture = PairingFixture::start().await;
    let state = fixture.state.path();
    // Built in 2100, so newer than the binary under test.
    let newer = format!(
        "9.9.9-nightly.21000101.abcdef0+1.{:x}",
        4102444800u128 * 1_000_000_000
    );
    fixture.service.set_build(newer);
    let ours = clast_browser_sdk::BUILD_ID;

    let mut mcp = Mcp::start(state).await;
    let first = mcp.ok("tabs", json!({})).await;
    let notice = first.lines().next().unwrap();
    for part in [
        "out of date",
        &format!("build {ours}"),
        "9.9.9-nightly.21000101.abcdef0",
        if cfg!(target_os = "macos") {
            "Settings > Agents"
        } else {
            "register the newer clast-browser with this agent"
        },
    ] {
        assert!(notice.contains(part), "{part:?} is not in {notice:?}");
    }
    assert!(!notice.contains("4102444800"), "{notice}");
    let second = mcp.ok("tabs", json!({})).await;
    assert!(!second.contains("out of date"), "said once: {second}");

    let init = mcp.rpc("initialize", json!({})).await;
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.ends_with(notice), "{instructions}");

    // An older service, and one that names no file.
    for build in ["0.0.1+abcdef0+1.1", "9.9.9+abcdef0"] {
        fixture.service.set_build(build.to_owned());
        let mut mcp = Mcp::start(state).await;
        let reply = mcp.ok("tabs", json!({})).await;
        assert!(!reply.contains("out of date"), "{build}: {reply}");
    }
}

/// #403: once the app replaced the file a server runs from, restarting the
/// server is enough.
#[tokio::test]
async fn an_mcp_whose_file_was_updated_asks_only_for_a_restart() {
    let fixture = PairingFixture::start().await;
    let exe = fixture.state.path().join("clast-browser");
    std::fs::copy(env!("CARGO_BIN_EXE_clast-browser-mcp"), &exe).unwrap();
    let mut mcp = Mcp::start_exe(&exe, |cmd| {
        cmd.env_remove("CLAST_BROWSER_TOKEN")
            .env_remove("CLAST_BROWSER_SOCKET")
            .env_remove("T3CODE_THREAD_ID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            // The test renames the service's build, not the file's, so the
            // two would count as different builds of one age.
            .env("CLAST_BROWSER_AUTOSTART", "off")
            .env("CLAST_BROWSER_STATE_DIR", fixture.state.path());
    })
    .await;

    // The update: another file at the same path, the one the service runs.
    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    let update = fixture.state.path().join("update");
    std::fs::copy(&exe, &update).unwrap();
    let file = std::fs::File::options().write(true).open(&update).unwrap();
    file.set_modified(later).unwrap();
    drop(file);
    // Windows replaces no file that runs, but moves it.
    if cfg!(windows) {
        std::fs::rename(&exe, fixture.state.path().join("running")).unwrap();
    }
    std::fs::rename(&update, &exe).unwrap();
    let file = clast_browser_sdk::exe_build(&exe).unwrap();
    let file = file.rsplit_once('+').unwrap().1;
    fixture.service.set_build(format!("9.9.9+{file}"));

    let first = mcp.ok("tabs", json!({})).await;
    assert!(first.contains("restart this MCP server"), "{first}");
    assert!(first.contains("already updated"), "{first}");
    assert!(!first.contains("Settings > Agents"), "{first}");
}

#[tokio::test]
async fn mcp_joins_the_focused_host_and_reuses_its_grant_on_reconnect() {
    let mut fixture = PairingFixture::start().await;
    let mut focused = fixture.hosted(Some("Focused")).await;
    let mut other = fixture.hosted(Some("Other")).await;
    focused.requests.browser().focused().await.unwrap();
    // The agent can join without access to the owner credential, also
    // when a harness started it and it cannot resume (codex review on
    // d943b04a).
    std::fs::remove_file(fixture.state.path().join("owner-token")).unwrap();
    let mut mcp = Mcp::start_keyed(fixture.state.path(), Some("thread-a")).await;

    let open = start_tool(&mut mcp, "open").await;
    let request = focused.request().await;
    assert!(focused.requests.list_tabs().await.unwrap().is_empty());
    focused
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let call = focused.next_open().await;
    focused
        .sender
        .reply(call, 1, Ok(HostResult::Done))
        .await
        .unwrap();
    let reply = mcp.recv("open in the approved workspace").await;
    assert_eq!(reply["id"], open);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    let tabs = focused.requests.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert!(other.requests.list_tabs().await.unwrap().is_empty());

    let cancelled = start_tool(&mut mcp, "open").await;
    focused.next_open().await;
    mcp.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": cancelled },
    }))
    .await;
    let result = tokio::time::timeout(PAIRING_WAIT, mcp.ok("tabs", json!({})))
        .await
        .expect("reconnect does not ask for approval again");
    assert!(
        result.contains(&format!("tab {} at ", tabs[0].tab.0)),
        "{result}"
    );
    assert_eq!(
        focused.requests.browser().grants(None).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn with_auto_allow_join_mcp_joins_the_shell_with_no_click() {
    let mut fixture = PairingFixture::start().await;
    fixture.service.set_auto_allow_join(true);
    let mut shown = fixture.hosted(Some("Shell")).await;
    let mut mcp = Mcp::start_keyed(fixture.state.path(), Some("thread-a")).await;

    let open = start_tool(&mut mcp, "open").await;
    let Event::Joined { grant, name, .. } = shown.next_event().await else {
        panic!("expected a join notice, not a prompt");
    };
    assert_eq!(name, "test", "the notice names the agent");
    let grants = shown.requests.browser().grants(None).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grant, grants[0].grant);
    let call = shown.next_open().await;
    shown
        .sender
        .reply(call, 1, Ok(HostResult::Done))
        .await
        .unwrap();
    let reply = mcp.recv("open in the joined workspace").await;
    assert_eq!(reply["id"], open);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
}

#[tokio::test]
async fn mcp_asks_again_after_its_grant_is_revoked() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shown")).await;
    let mut mcp = Mcp::start(fixture.state.path()).await;

    let tabs = start_tool(&mut mcp, "tabs").await;
    let request = shown.request().await;
    shown
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let reply = mcp.recv("tabs in the approved workspace").await;
    assert_eq!(reply["id"], tabs);
    let grant = &shown.requests.browser().grants(None).await.unwrap()[0];
    shown
        .requests
        .browser()
        .revoke_grant(None, &grant.grant)
        .await
        .unwrap();

    // The revoked grant fails until it is forgotten; then the agent asks
    // the person again instead of failing forever.
    let mut asked = None;
    for _ in 0..3 {
        let call = start_tool(&mut mcp, "tabs").await;
        let pending = tokio::time::timeout(Duration::from_millis(500), shown.events.next()).await;
        if let Ok(Ok(Some(Event::JoinRequested { request, .. }))) = pending {
            asked = Some((call, request));
            break;
        }
        mcp.recv("a refused call").await;
    }
    let (call, request) = asked.expect("the agent asks to join again");
    shown
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let reply = mcp.recv("tabs after joining again").await;
    assert_eq!(reply["id"], call);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
}

/// #565: a code from Copy for Agent reaches the shared tab with no prompt,
/// and only that tab, until the person stops sharing.
#[tokio::test]
async fn mcp_claims_a_shared_tab_by_its_code_and_sees_only_that_tab() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shown")).await;
    for tab in ["fixture-shared", "fixture-private"] {
        shown
            .sender
            .event(tab, HostEvent::Opened { opener: None })
            .await
            .unwrap();
        assert!(matches!(shown.next_event().await, Event::TabOpened { tab: id, .. } if id == tab));
    }
    std::fs::remove_file(fixture.state.path().join("owner-token")).unwrap();
    let mut mcp = Mcp::start(fixture.state.path()).await;

    let wrong = mcp
        .err("claim_shared_tab", json!({ "code": "not-a-code" }))
        .await;
    assert!(wrong.contains("invalid_code"), "{wrong}");

    let shared = Tab("fixture-shared".into());
    let code = shown
        .requests
        .browser()
        .share_tab(&shared)
        .await
        .unwrap()
        .code;
    let claimed = mcp.ok("claim_shared_tab", json!({ "code": code })).await;
    assert!(claimed.contains("claimed tab fixture-shared"), "{claimed}");
    let tabs = mcp.ok("tabs", json!({})).await;
    assert!(tabs.contains("fixture-shared"), "{tabs}");
    assert!(!tabs.contains("fixture-private"), "{tabs}");
    // It takes the notes of its tab only.
    mcp.ok("claim", json!({ "tab": "fixture-shared" })).await;
    let other = mcp.err("claim", json!({ "tab": "fixture-private" })).await;
    assert!(other.starts_with("forbidden: "), "{other}");
    mcp.ok("release", json!({ "tab": "fixture-shared" })).await;
    let reused = mcp.err("claim_shared_tab", json!({ "code": code })).await;
    assert!(reused.contains("invalid_code"), "{reused}");

    shown
        .requests
        .browser()
        .stop_sharing(&shared)
        .await
        .unwrap();
    // #600: the first call already says why, not a socket error.
    let first = mcp.err("tabs", json!({})).await;
    assert!(first.contains("stopped sharing"), "{first}");
    // It stays cut off: no join prompt and no workspace in its place.
    for _ in 0..2 {
        mcp.err("tabs", json!({})).await;
    }
    let ended = mcp.err("open", json!({})).await;
    assert!(ended.contains("stopped sharing"), "{ended}");
    let asked = tokio::time::timeout(Duration::from_millis(300), shown.events.next()).await;
    assert!(
        !matches!(asked, Ok(Ok(Some(Event::JoinRequested { .. })))),
        "{asked:?}"
    );
}

/// #567: the answer to the claim holds the notes the person copied along.
#[tokio::test]
async fn mcp_gets_the_tabs_notes_with_its_claim() {
    let mut fixture = PairingFixture::start().await;
    let ShownWorkspace {
        mut requests,
        mut events,
        mut calls,
        sender,
        ..
    } = fixture.hosted(Some("Shown")).await;
    let opened = HostEvent::Opened { opener: None };
    sender.event("fixture-shared", opened).await.unwrap();
    while !matches!(events.next().await.unwrap(), Some(Event::TabOpened { .. })) {}
    let page = tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let reply = match call.call {
                HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                    held: None,
                    content: "- document\n  - button \"Save\" [ref=e1]".into(),
                    url: "http://fixture.test/a".into(),
                }),
                other => panic!("unexpected call {other:?}"),
            };
            sender.reply(call.id, 1, reply).await.unwrap();
        }
    });
    let shared = Tab("fixture-shared".into());
    let snap = requests.snapshot(&shared).await.unwrap();
    let button = ref_of(&snap.content.text, r#"button "Save""#);
    for text in ["make it blue", "and bigger"] {
        requests
            .notes()
            .create_note(&shared, &button, snap.revision, text, false)
            .await
            .unwrap();
    }
    let share = requests.browser().share_tab_with_notes(&shared).await;
    let code = share.unwrap().code;

    let mut mcp = Mcp::start(fixture.state.path()).await;
    let claimed = mcp.ok("claim_shared_tab", json!({ "code": code })).await;
    assert!(claimed.contains("2 notes wait for you"), "{claimed}");
    for part in [
        "make it blue",
        "and bigger",
        "- button \"Save\"",
        "n1",
        "n2",
    ] {
        assert!(claimed.contains(part), "no {part}: {claimed}");
    }
    let revision = json!({ "note": "n1", "request_revision": 2 });
    let taken = mcp.ok("note_ack", revision).await;
    assert!(taken.contains("note n1 (acknowledged)"), "{taken}");
    page.abort();
}

/// #1182: no line of the reply advises a limit that would not help.
#[tokio::test]
async fn mcp_advises_an_element_for_a_page_that_the_engine_cut() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shown")).await;
    let opened = HostEvent::Opened { opener: None };
    shown.sender.event("cut", opened).await.unwrap();
    assert!(matches!(shown.next_event().await, Event::TabOpened { .. }));
    let ShownWorkspace {
        mut requests,
        mut calls,
        sender,
        ..
    } = shown;
    let page = tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            assert!(matches!(call.call, HostOp::Snapshot { .. }), "{call:?}");
            let content = "- document\n  - text \"Row\"\n  - button \"Save\" [ref=e1]\n  \
                           - note \"Snapshot truncated\"\n";
            let reply = Ok(HostResult::Snapshot {
                held: None,
                content: content.into(),
                url: "http://fixture.test/a".into(),
            });
            sender.reply(call.id, 1, reply).await.unwrap();
        }
    });
    let share = requests.browser().share_tab(&Tab("cut".into())).await;
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let code = json!({ "code": share.unwrap().code });
    mcp.ok("claim_shared_tab", code).await;
    let asked = json!({ "tab": "cut", "since": "start", "interactive": true, "max_items": 9 });
    let said = mcp.ok("snapshot", asked).await;
    assert!(said.contains("Narrow it to an element"), "{said}");
    assert!(said.contains("\nomitted: 3 lines\n"), "{said}");
    assert!(!said.contains("raise"), "{said}");
    page.abort();
}

/// #600: an MCP server started with a configured token also says why after
/// Stop Sharing, since the tab grant replaced that token.
#[tokio::test]
async fn mcp_with_a_configured_token_says_stop_sharing_on_the_first_call() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shown")).await;
    shown
        .sender
        .event("fixture-shared", HostEvent::Opened { opener: None })
        .await
        .unwrap();
    assert!(matches!(shown.next_event().await, Event::TabOpened { .. }));
    let owner = std::fs::read_to_string(fixture.state.path().join("owner-token")).unwrap();
    let state = fixture.state.path().to_owned();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_remove("CLAST_BROWSER_SOCKET")
            .env_remove("T3CODE_THREAD_ID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env("CLAST_BROWSER_TOKEN", owner.trim())
            .env("CLAST_BROWSER_STATE_DIR", &state);
    })
    .await;

    let shared = Tab("fixture-shared".into());
    let code = shown
        .requests
        .browser()
        .share_tab(&shared)
        .await
        .unwrap()
        .code;
    mcp.ok("claim_shared_tab", json!({ "code": code })).await;
    shown
        .requests
        .browser()
        .stop_sharing(&shared)
        .await
        .unwrap();
    let first = mcp.err("tabs", json!({})).await;
    assert!(first.contains("stopped sharing"), "{first}");
    let next = mcp.err("tabs", json!({})).await;
    assert!(next.contains("stopped sharing"), "{next}");
}

#[tokio::test]
async fn mcp_reports_when_a_host_is_connected_but_no_workspace_is_joinable() {
    let mut fixture = PairingFixture::start().await;
    let _host = fixture.hosted(None).await;
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let error = mcp.err("tabs", json!({})).await;
    assert!(error.starts_with("not_joinable: "), "{error}");
    assert!(
        error.contains("allow joining in the Clast Browser window"),
        "{error}"
    );
}

#[tokio::test]
async fn mcp_falls_back_to_its_headless_workspace_on_denial() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shell")).await;
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let open = start_tool(&mut mcp, "open").await;
    let request = shown.request().await;
    shown
        .requests
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    let reply = mcp.recv("open in a headless workspace").await;
    assert_eq!(reply["id"], open);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert!(mcp.ok("tabs", json!({})).await.contains("tab t1 at "));
    assert!(shown.requests.list_tabs().await.unwrap().is_empty());
    assert!(
        shown
            .requests
            .browser()
            .grants(None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn mcp_default_mints_headless_quietly_and_visible_explains_unsupported() {
    let fixture = PairingFixture::start().await;
    let mut default = Mcp::start(fixture.state.path()).await;
    assert_eq!(default.ok("tabs", json!({})).await, "no open tabs");

    std::fs::create_dir_all(fixture.state.path().join("files")).unwrap();
    std::fs::write(
        fixture.state.path().join("files/settings.toml"),
        "[sessions]\nengine = 'firefox'\n",
    )
    .unwrap();
    let mut visible = Mcp::start_configured(fixture.state.path(), None, Some("visible")).await;
    assert_eq!(
        visible.ok("tabs", json!({})).await,
        "No Clast Browser window could open here; working in a headless workspace.\nno open tabs"
    );
    assert_eq!(visible.ok("tabs", json!({})).await, "no open tabs");
}

/// #532: the agent hears that the registered app is the problem, and what
/// the person can do about it.
#[tokio::test]
async fn mcp_visible_names_a_registered_app_that_is_gone() {
    let mut fixture = PairingFixture::start().await;
    let program = fixture.state.path().join("other-app");
    std::fs::write(&program, "").unwrap();
    let app = fixture.state.path().join("no-app");
    fixture
        .service
        .set_webkit_host(app, fixture.socket.clone(), None);
    let app = clast_browser_sdk::host::BrowserApp {
        socket: program.with_extension("sock"),
        program: program.clone(),
        args: Vec::new(),
    };
    fixture.owner.browser().set_app(Some(app)).await.unwrap();
    std::fs::remove_file(&program).unwrap();

    let mut visible = Mcp::start_configured(fixture.state.path(), None, Some("visible")).await;
    let said = visible.ok("tabs", json!({})).await;
    let program = program.display().to_string();
    assert!(said.contains(&program), "{said}");
    assert!(said.contains("clast-browser app reset"), "{said}");
    assert!(said.ends_with("Working in a headless workspace.\nno open tabs"));
}

#[tokio::test]
async fn mcp_saved_engine_applies_to_a_new_workspace_after_resume_and_join() {
    let mut fixture = PairingFixture::start().await;
    let state = fixture.state.path();
    let mut first = Mcp::start_keyed(state, Some("existing")).await;
    assert_eq!(first.ok("tabs", json!({})).await, "no open tabs");
    drop(first);

    let file = state.join("files/settings.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "[sessions]\nengine = 'firefox'\n").unwrap();

    let mut resumed = Mcp::start_keyed(state, Some("existing")).await;
    assert_eq!(resumed.ok("tabs", json!({})).await, "no open tabs");

    let mut shown = fixture.hosted(Some("Shell")).await;
    let mut new = Mcp::start(fixture.state.path()).await;
    let call = start_tool(&mut new, "tabs").await;
    let request = shown.request().await;
    shown
        .requests
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    let reply = new.recv("error for saved engine after join denial").await;
    assert_eq!(reply["id"], call);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply.to_string().contains("unsupported: Firefox"),
        "{reply}"
    );
}

#[tokio::test]
async fn mcp_visible_reports_denial_and_prompt_timeout_once() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shell")).await;
    let mut denied = Mcp::start_configured(fixture.state.path(), None, Some("visible")).await;
    let tabs = start_tool(&mut denied, "tabs").await;
    let request = shown.request().await;
    shown
        .requests
        .browser()
        .answer_join(request, false)
        .await
        .unwrap();
    let reply = denied.recv("headless tabs after denial").await;
    assert_eq!(reply["id"], tabs);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(
        reply["result"]["content"][0]["text"],
        "The person denied the request to join Clast Browser; working in a headless workspace."
    );
    assert_eq!(denied.ok("tabs", json!({})).await, "no open tabs");

    fixture.service.set_join_timeout(Duration::from_millis(50));
    let mut timed_out = Mcp::start_configured(fixture.state.path(), None, Some("visible")).await;
    assert_eq!(
        timed_out.ok("tabs", json!({})).await,
        "The request for a visible Clast Browser session timed out; working in a headless workspace.\nno open tabs"
    );
    assert_eq!(timed_out.ok("tabs", json!({})).await, "no open tabs");
    assert!(
        shown
            .requests
            .browser()
            .grants(None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn mcp_visible_waits_for_a_connected_host_to_advertise_its_window() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(None).await;
    let mut visible = Mcp::start_configured(fixture.state.path(), None, Some("visible")).await;
    let tabs = start_tool(&mut visible, "tabs").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    shown
        .requests
        .browser()
        .set_joinable(Some("Shell"))
        .await
        .unwrap();
    let request = shown.request().await;
    shown
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let reply = visible.recv("tabs once the window advertises").await;
    assert_eq!(reply["id"], tabs);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(reply["result"]["content"][0]["text"], "no open tabs");
    assert_eq!(
        shown.requests.browser().grants(None).await.unwrap().len(),
        1
    );
}

/// #21: `own-space` mode asks for the project's own space, and the agent
/// works there, not in the window.
#[tokio::test]
async fn mcp_own_space_mode_works_in_the_projects_space() {
    let mut fixture = PairingFixture::start().await;
    let app = fixture.state.path().join("no-app");
    fixture
        .service
        .set_webkit_host(app, fixture.socket.clone(), None);
    let instance =
        clast_browser_os::local::Listener::bind(fixture.socket.with_extension("shell.sock"))
            .unwrap();
    let mut shown = fixture.hosted(Some("Shell")).await;
    let mut own = Mcp::start_configured(fixture.state.path(), None, Some("own-space")).await;
    let tabs = start_tool(&mut own, "tabs").await;
    let request = shown.request_for(true).await;
    shown
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();

    // The first call hands the space to the app.
    let (stream, _) = tokio::time::timeout(PAIRING_WAIT, instance.accept())
        .await
        .unwrap()
        .unwrap();
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await.unwrap();
    let token = line.split(' ').nth(1).expect("host <token> <store>");
    let (views, _sender) = Host::connect(&fixture.socket, token, "webkit", &["open"])
        .await
        .unwrap();
    write.write_all(b"ok\n").await.unwrap();
    let reply = own.recv("tabs in the project's space").await;
    assert_eq!(reply["id"], tabs);
    assert_eq!(reply["result"]["content"][0]["text"], "no open tabs");
    assert_ne!(views.workspace(), Some(shown.grant.workspace.as_str()));
    let sessions = fixture.owner.browser().list_sessions().await.unwrap();
    let space = sessions.iter().find(|s| s.space.is_some()).unwrap();
    assert_eq!((views.workspace(), space.agents), (Some(&*space.id), 1));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn mcp_visible_opens_the_shell_and_waits_for_its_join_prompt() {
    let mut fixture = PairingFixture::start().await;
    let instance =
        clast_browser_os::local::Listener::bind(fixture.socket.with_extension("shell.sock"))
            .unwrap();
    let app = fixture.state.path().join("app");
    std::fs::write(&app, "").unwrap();
    fixture
        .service
        .set_webkit_host(app, fixture.socket.clone(), None);

    let mut default = Mcp::start(fixture.state.path()).await;
    assert_eq!(default.ok("tabs", json!({})).await, "no open tabs");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), instance.accept())
            .await
            .is_err()
    );

    let mut visible = Mcp::start_configured(fixture.state.path(), None, Some("visible")).await;
    let tabs = start_tool(&mut visible, "tabs").await;
    let (stream, _) = tokio::time::timeout(PAIRING_WAIT, instance.accept())
        .await
        .unwrap()
        .unwrap();
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    tokio::time::timeout(PAIRING_WAIT, BufReader::new(read).read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(line, "open\n");
    write.write_all(b"ok\n").await.unwrap();

    // The engine can be connected before the window advertises itself.
    let mut shown = fixture.hosted(None).await;
    shown
        .requests
        .browser()
        .set_joinable(Some("Shell"))
        .await
        .unwrap();
    let request = shown.request().await;
    shown
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let reply = visible.recv("tabs in the newly opened shell").await;
    assert_eq!(reply["id"], tabs);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(reply["result"]["content"][0]["text"], "no open tabs");
    assert_eq!(
        shown.requests.browser().grants(None).await.unwrap().len(),
        1
    );
}

/// #926: an MCP server restarted in the same harness session gets its tabs
/// back; another session's server gets its own and cannot act in them; once
/// the session ends, the same harness session starts a new one.
#[tokio::test]
async fn a_restarted_mcp_server_keeps_its_harness_session() {
    let mut fixture = PairingFixture::start().await;
    fixture.service.set_end_grace(Duration::ZERO);
    let state = fixture.state.path().to_owned();

    let mut first = Mcp::start_keyed(&state, Some("thread-a")).await;
    first.ok("open", json!({})).await;
    first.ok("open", json!({})).await;
    drop(first);

    let mut restarted = Mcp::start_keyed(&state, Some("thread-a")).await;
    let tabs = restarted.ok("tabs", json!({})).await;
    assert!(
        tabs.contains("tab t1 at ") && tabs.contains("tab t2 at "),
        "{tabs}"
    );

    let mut other = Mcp::start_keyed(&state, Some("thread-b")).await;
    assert_eq!(other.ok("tabs", json!({})).await, "no open tabs");
    let refused = other.err("close", json!({ "tab": "t2" })).await;
    assert!(refused.starts_with("unknown_tab: "), "{refused}");
    assert!(restarted.ok("tabs", json!({})).await.contains("tab t2 at "));

    let sessions = fixture.owner.browser().list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    let ended = &sessions.iter().find(|s| s.tabs == 2).unwrap().id;
    fixture.owner.browser().end_session(ended).await.unwrap();
    drop(restarted);
    for _ in 0..200 {
        let live = fixture.owner.browser().list_sessions().await.unwrap();
        if live.iter().all(|s| &s.id != ended) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut fresh = Mcp::start_keyed(&state, Some("thread-a")).await;
    assert_eq!(fresh.ok("tabs", json!({})).await, "no open tabs");
    let sessions = fixture.owner.browser().list_sessions().await.unwrap();
    assert!(sessions.iter().all(|s| &s.id != ended), "{sessions:?}");
    assert_eq!(sessions.len(), 2, "{sessions:?}");
}

#[tokio::test]
async fn mcp_reports_a_join_timeout_without_falling_back() {
    let mut fixture = PairingFixture::start().await;
    let _host = fixture.hosted(Some("Shell")).await;
    fixture.service.set_join_timeout(Duration::from_millis(100));
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let error = mcp.err("tabs", json!({})).await;
    assert!(error.starts_with("join_timeout: "), "{error}");
    assert!(
        error.contains("allow joining in the Clast Browser window"),
        "{error}"
    );
}

#[tokio::test]
async fn mcp_cancels_a_pending_join_and_respects_manual_tokens() {
    let mut fixture = PairingFixture::start().await;
    let mut shown = fixture.hosted(Some("Shell")).await;
    for mode in [None, Some("visible")] {
        let mut mcp = Mcp::start_configured(fixture.state.path(), None, mode).await;
        let cancelled = start_tool(&mut mcp, "tabs").await;
        let request = shown.request().await;
        mcp.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": cancelled },
        }))
        .await;
        assert_eq!(
            shown.next_event().await,
            Event::JoinEnded {
                request,
                reason: JoinEnd::RequesterGone
            },
        );
    }

    let mut manual = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &fixture.socket)
            .env("CLAST_BROWSER_MODE", "visible")
            .env("CLAST_BROWSER_TOKEN", &shown.grant.token);
    })
    .await;
    let open = start_tool(&mut manual, "open").await;
    let call = shown.next_open().await;
    shown
        .sender
        .reply(call, 1, Ok(HostResult::Done))
        .await
        .unwrap();
    let reply = manual.recv("open with the manually copied token").await;
    assert_eq!(reply["id"], open);
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert!(
        shown
            .requests
            .browser()
            .grants(None)
            .await
            .unwrap()
            .is_empty()
    );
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
async fn page_script_help_explains_await_and_document_lifetime() {
    let state = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::start(state.path()).await;
    let help = mcp
        .ok("browser_help", json!({ "topic": "run_page_script" }))
        .await;
    assert!(help.contains("Use top-level await directly"), "{help}");
    assert!(help.contains("Navigation clears bindings"), "{help}");
    assert!(help.contains("awaited rejection"), "{help}");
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
    let tools = reply["result"]["tools"].as_array().unwrap();
    let page_script = tools
        .iter()
        .find(|tool| tool["name"] == "run_page_script")
        .unwrap();
    assert_eq!(
        page_script["inputSchema"]["properties"]["timeout_ms"],
        json!({
            "type": "integer", "minimum": 100, "maximum": 30000
        })
    );
    let click = tools.iter().find(|tool| tool["name"] == "click").unwrap();
    assert_eq!(
        click["inputSchema"]["properties"]["ref"]["description"],
        "From the tab's latest snapshot."
    );
    assert_eq!(
        click["inputSchema"]["properties"]["action"]["description"],
        "Fresh id for receipt."
    );
    assert_eq!(
        names,
        [
            "open",
            "navigate",
            "snapshot",
            "inspect",
            "click",
            "type",
            "press",
            "key_down",
            "key_up",
            "select_tab",
            "pointer",
            "fill",
            "fill_login",
            "select_option",
            "paste",
            "upload",
            "downloads",
            "answer_dialog",
            "screenshot",
            "compare_screenshots",
            "tabs",
            "set_viewport",
            "emulate_media",
            "certificate_hosts",
            "run_page_script",
            "emulate_device",
            "emulate_network",
            "close",
            "console",
            "network",
            "network_messages",
            "request",
            "response_body",
            "accessibility",
            "scripts",
            "site_brief",
            "workflow",
            "run_saved",
            "test_setup",
            "request_rules",
            "test_sign_in",
            "evidence",
            "receipt",
            "notes",
            "claim",
            "release",
            "note_ack",
            "note_answer",
            "note_image",
            "request_human",
            "request_site_signin",
            "claim_shared_tab",
            "chromium_trace_start",
            "chromium_trace_stop",
            "chromium_record_start",
            "chromium_record_stop",
            "browser_help",
        ]
    );
}

/// An agent that only lists the tools and reads their reference never wakes
/// the service, and the idle process keeps to a few threads (#927).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_idle_server_answers_from_itself_with_few_threads() {
    let state = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::start(state.path()).await;
    let tools = mcp.rpc("tools/list", json!({})).await;
    assert!(tools["result"]["tools"].as_array().unwrap().len() > 30);
    let help = mcp.ok("browser_help", json!({ "topic": "workflow" })).await;
    assert!(help.contains("\"step\":\"navigate\""), "{help}");
    let err = mcp.err("browser_help", json!({ "topic": "nope" })).await;
    assert!(err.starts_with("bad_request: argument topic"), "{err}");
    assert!(
        std::fs::read_dir(state.path()).unwrap().next().is_none(),
        "the service was started or its state touched"
    );

    let pid = mcp.child.id().unwrap();
    let threads = || {
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .count()
    };
    // tokio's blocking thread that wrote the replies retires after 10 s idle.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while threads() > 3 {
        assert!(
            std::time::Instant::now() < deadline,
            "{} threads while idle",
            threads()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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
async fn fill_corrects_a_field_and_press_submits_it() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/editing.html") }))
        .await;
    let snapshot = mcp
        .rpc(
            "tools/call",
            json!({ "name": "snapshot", "arguments": { "tab": "t1", "depth": 4 } }),
        )
        .await;
    let identity = &snapshot["result"]["_meta"]["clast.dev/identity"];
    assert_eq!(identity["engine"], "chromium");
    assert_eq!(identity["mode"], "headless");
    assert!(identity["incarnation"].as_str().is_some());
    let snap = snapshot["result"]["content"][0]["text"].as_str().unwrap();
    let name = ref_of(snap, r#"textbox "Name""#);

    let filled = mcp
        .rpc(
            "tools/call",
            json!({ "name": "fill", "arguments": { "tab": "t1", "ref": name, "text": "Ada" } }),
        )
        .await;
    assert_eq!(&filled["result"]["_meta"]["clast.dev/identity"], identity);
    let filled = filled["result"]["content"][0]["text"].as_str().unwrap();
    assert!(filled.contains("<<<untrusted-page-content"), "{filled}");
    assert!(filled.contains("\nAda\n"), "{filled}");
    let pressed = mcp
        .rpc(
            "tools/call",
            json!({ "name": "press", "arguments": { "tab": "t1", "ref": name, "key": "Enter" } }),
        )
        .await;
    assert_eq!(&pressed["result"]["_meta"]["clast.dev/identity"], identity);
    let pressed = pressed["result"]["content"][0]["text"].as_str().unwrap();
    assert!(pressed.starts_with("pressed Enter"), "{pressed}");
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    assert!(snap.contains("Submitted Ada"), "{snap}");

    let bad = mcp
        .err("press", json!({ "tab": "t1", "key": "Hyper+A" }))
        .await;
    assert!(bad.contains("Hyper"), "{bad}");
}

#[tokio::test]
async fn pointer_drags_on_a_canvas_and_names_a_refusal() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/pointer.html") }))
        .await;
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    let board = ref_of(&snap, r#"Canvas "Board""#);
    let dragged = mcp
        .ok(
            "pointer",
            json!({ "tab": "t1", "ref": board, "unit": "frac",
                    "gesture": { "kind": "drag", "path": [[0.0, 0.0], [0.5, 0.5]] } }),
        )
        .await;
    assert!(dragged.starts_with("done (input: cdp)"), "{dragged}");
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    assert!(snap.contains("rect 0,0,150,100 trusted"), "{snap}");

    let covered = ref_of(&snap, r#"button "Hidden""#);
    let refused = mcp
        .err(
            "pointer",
            json!({ "tab": "t1", "ref": covered, "gesture": { "kind": "click", "x": 1, "y": 1 } }),
        )
        .await;
    assert!(
        refused.starts_with("covered: ") && refused.contains("div#cover"),
        "{refused}"
    );
    let bad = mcp
        .err(
            "pointer",
            json!({ "tab": "t1", "ref": board, "gesture": { "kind": "spin" } }),
        )
        .await;
    assert!(bad.contains("gesture"), "{bad}");
}

#[tokio::test]
async fn key_down_and_key_up_hold_and_release_a_key() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/editing.html") }))
        .await;
    let held = mcp
        .ok("key_down", json!({ "tab": "t1", "key": "Shift" }))
        .await;
    assert!(held.starts_with("holding Shift"), "{held}");
    let again = mcp
        .err("key_down", json!({ "tab": "t1", "key": "Shift" }))
        .await;
    assert!(again.contains("already held"), "{again}");
    // A file problem is this process's own: the connection, which holds the
    // key, stays (#793).
    let missing = browser.state.path().join("missing.txt");
    let missing = missing.to_str().unwrap();
    let upload = json!({ "tab": "t1", "ref": "e1", "paths": [missing] });
    let call = json!({ "name": "upload", "arguments": upload });
    let unread = &mcp.rpc("tools/call", call).await["result"];
    assert_eq!(unread["isError"], true, "{unread}");
    let content = unread["content"].as_array().unwrap();
    assert!(
        text(content).starts_with(&format!("file: {missing}: ")),
        "{unread}"
    );
    // Nor does it repeat what the reply before it said of a tab.
    assert!(content.len() == 1 && unread["_meta"].is_null(), "{unread}");
    // The connection also stays for files it can read and does not send (#835).
    let large = browser.state.path().join("large.bin");
    let file = std::fs::File::create(&large).unwrap();
    for (size, files, said) in [
        // Too many files, however large each is.
        (
            50_000_001,
            33,
            "bad_request: an upload sets 1 to 32 files, not 33",
        ),
        (
            50_000_000,
            3,
            "bad_request: the files have 150000000 bytes; at most",
        ),
    ] {
        file.set_len(size).unwrap();
        let paths = vec![large.to_str().unwrap(); files];
        let upload = json!({ "tab": "t1", "ref": "e1", "paths": paths });
        let refused = mcp.err("upload", upload).await;
        assert!(refused.starts_with(said), "{refused}");
    }
    let released = mcp
        .ok("key_up", json!({ "tab": "t1", "key": "Shift" }))
        .await;
    assert!(released.starts_with("released Shift"), "{released}");
}

#[tokio::test]
async fn select_tab_is_unsupported_where_no_app_shows_tabs() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/editing.html") }))
        .await;
    let err = mcp.err("select_tab", json!({ "tab": "t1" })).await;
    assert!(err.contains("unsupported"), "{err}");
}

#[tokio::test]
async fn a_scoped_snapshot_names_what_it_left_out() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/scoped.html") }))
        .await;

    let form = mcp
        .ok("snapshot", json!({ "tab": "t1", "selector": "form" }))
        .await;
    assert!(form.contains(r#"- form "Order""#), "{form}");
    assert!(!form.contains("Job 1"), "{form}");
    assert!(!form.contains("omitted:"), "{form}");

    let controls = mcp
        .ok(
            "snapshot",
            json!({ "tab": "t1", "interactive": true, "max_items": 2 }),
        )
        .await;
    assert!(controls.contains("\nomitted: "), "{controls}");
    assert!(controls.contains("raise depth or max_items"), "{controls}");
    assert!(
        !controls.contains("Generate"),
        "the third control: {controls}"
    );

    let top = json!({ "tab": "t1", "depth": 0 });
    let top = mcp.ok("snapshot", top).await;
    assert!(top.contains("raise depth, drop"), "no limit set: {top}");

    let both = mcp
        .err(
            "snapshot",
            json!({ "tab": "t1", "ref": "e1", "selector": "form" }),
        )
        .await;
    assert!(both.starts_with("bad_request: "), "{both}");
}

#[tokio::test]
async fn inspect_names_selectors_and_shows_html_as_untrusted() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/inspect.html") }))
        .await;
    let shown = mcp
        .ok("inspect", json!({ "tab": "t1", "selector": "li.row" }))
        .await;
    assert!(
        shown.starts_with("<<<untrusted-page-content nonce=")
            && shown.contains("\nli.row matches 3\n")
            && shown.contains("\n  #results > li:nth-of-type(1)  (structure, matches 1, unique)\n")
            && shown.contains("\nall like it: #results > li  (matches 3)\n")
            && shown.contains("\nhtml:\n<li class=\"row\">\n  <a "),
        "{shown}"
    );
    for args in [
        json!({ "tab": "t1" }),
        json!({ "tab": "t1", "ref": "e1", "selector": "li" }),
        json!({ "tab": "t1", "selector": "li", "depth": -1 }),
    ] {
        let refused = mcp.err("inspect", args).await;
        assert!(refused.starts_with("bad_request: "), "{refused}");
    }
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
    for (name, args) in [
        ("snapshot", json!({ "tab": "t1", "depth": 1 })),
        ("press", json!({ "tab": "t1", "key": "Enter" })),
        ("fill", json!({ "tab": "t1", "ref": "e1", "text": "Ada" })),
        // These run on the separate note-claims connection.
        ("claim", json!({ "tab": "t1" })),
        ("release", json!({ "tab": "t1" })),
    ] {
        let reply = mcp
            .rpc("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        let result = &reply["result"];
        assert_eq!(result["isError"], true, "{reply}");
        let gone = result["content"][0]["text"].as_str().unwrap();
        assert!(
            gone.starts_with("tab_closed: ") && gone.ends_with("(client)"),
            "{gone}"
        );
        let metadata = &result["_meta"];
        assert_eq!(metadata["clast.dev/identity"]["engine"], "chromium");
        assert_eq!(metadata["clast.dev/identity"]["mode"], "headless");
        assert!(
            metadata["clast.dev/identity"]["incarnation"]
                .as_str()
                .is_some()
        );
        assert_eq!(metadata["clast.dev/close_reason"], "client");
        // The model sees the identity as text; structuredContent would
        // replace the text in Claude Code.
        assert!(result.get("structuredContent").is_none(), "{result}");
        let last = result["content"].as_array().unwrap().last().unwrap();
        assert!(
            last["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("browser: chromium headless")),
            "{last}"
        );
    }
}

#[tokio::test]
async fn downloads_lists_what_became_of_each_without_asking_the_agent() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    assert_eq!(mcp.ok("downloads", json!({})).await, "no downloads");
    let page = "data:text/html,<a download=a.txt href='data:text/plain,x'>Get it</a>";
    mcp.ok("open", json!({ "url": page })).await;
    let page = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    let link = ref_of(&page, "link \"Get it\"");
    mcp.ok("click", json!({ "tab": "t1", "ref": link })).await;
    let refused = "download 1 of tab t1: refused, because no app was attached";
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let listed = mcp.ok("downloads", json!({})).await;
        if listed.contains(refused) {
            break;
        }
        assert!(Instant::now() < deadline, "{listed}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn emulate_media_changes_the_preferences_seen_on_navigation() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({})).await;
    mcp.ok(
        "emulate_media",
        json!({"tab": "t1", "color_scheme": "dark", "action": "set-dark"}),
    )
    .await;
    mcp.ok(
        "emulate_media",
        json!({"tab": "t1", "reduced_motion": "reduce"}),
    )
    .await;
    mcp.ok(
        "navigate",
        json!({"tab": "t1", "url": format!("{base}/media-preferences.html")}),
    )
    .await;
    let snapshot = mcp.ok("snapshot", json!({"tab": "t1"})).await;
    assert!(
        snapshot.contains("First script: dark / reduce"),
        "{snapshot}"
    );
    let receipt = mcp.ok("receipt", json!({"action": "set-dark"})).await;
    assert!(receipt.contains("done"), "{receipt}");
}

#[tokio::test]
async fn certificate_hosts_open_a_local_https_page_only_when_unattended() {
    let (browser, port) = (browser().await, https::serve().await);
    let url = format!("https://localhost:{port}/");
    let mut mcp = Mcp::start(browser.state.path()).await;
    let refused = mcp
        .err("certificate_hosts", json!({"add": "localhost"}))
        .await;
    assert!(refused.starts_with("forbidden: "), "{refused}");
    assert!(refused.contains("--unattended"), "{refused}");

    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_remove("CLAST_BROWSER_TOKEN")
            .env_remove("CLAST_BROWSER_SOCKET")
            .env_remove("T3CODE_THREAD_ID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env("CLAST_BROWSER_STATE_DIR", browser.state.path())
            .env("CLAST_BROWSER_UNATTENDED", "1");
    })
    .await;
    let untrusted = "ERR_CERT_AUTHORITY_INVALID";
    let failed = mcp.err("open", json!({"url": url})).await;
    assert!(failed.contains(untrusted), "{failed}");
    let added = mcp
        .ok(
            "certificate_hosts",
            json!({"add": "localhost", "action": "add-host"}),
        )
        .await;
    assert_eq!(added.trim(), "localhost");
    let opened = mcp.ok("open", json!({"url": url})).await;
    assert!(opened.contains("Secure"), "{opened}");
    let receipt = mcp.ok("receipt", json!({"action": "add-host"})).await;
    assert!(receipt.contains("done"), "{receipt}");

    let removed = mcp.ok("certificate_hosts", json!({"clear": true})).await;
    assert!(removed.contains("already open"), "{removed}");
    let failed = mcp.err("open", json!({"url": url})).await;
    assert!(failed.contains(untrusted), "{failed}");
}

#[tokio::test]
async fn emulate_device_makes_a_tab_a_phone_and_back() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({})).await;
    let help = mcp.ok("browser_help", json!({"topic": "viewport"})).await;
    assert!(help.contains("emulate_device"), "{help}");
    for (bad, why) in [
        (json!({"tab": "t1"}), "give a preset"),
        (
            json!({"tab": "t1", "preset": "watch"}),
            "unknown viewport preset",
        ),
    ] {
        let refused = mcp.err("emulate_device", bad).await;
        assert!(refused.contains(why), "{refused}");
    }
    let phone = json!({"tab": "t1", "preset": "phone", "action": "phone"});
    mcp.ok("emulate_device", phone).await;
    let url = format!("{base}/touch.html");
    mcp.ok("navigate", json!({"tab": "t1", "url": url})).await;
    let page = mcp.ok("snapshot", json!({"tab": "t1"})).await;
    for part in ["(mobile hint), 5 touch points", "393 wide"] {
        assert!(page.contains(part), "{page}");
    }
    let receipt = mcp.ok("receipt", json!({"action": "phone"})).await;
    assert!(receipt.contains("done"), "{receipt}");
    let reset = json!({"tab": "t1", "touch": "default", "user_agent": "default"});
    mcp.ok("emulate_device", reset).await;
    mcp.ok("navigate", json!({"tab": "t1", "url": url})).await;
    let page = mcp.ok("snapshot", json!({"tab": "t1"})).await;
    assert!(page.contains("(no mobile hint), 0 touch points"), "{page}");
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
    let pages = browser.pages().await;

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
    // The service dropped the cancelled navigation and stopped its load:
    // the same tab answers at once instead of after the 30 s load timeout
    // (#638), and no page leaked.
    let snapshot = tokio::time::timeout(
        Duration::from_secs(1),
        mcp.ok("snapshot", json!({ "tab": "t1" })),
    )
    .await
    .expect("the tab stayed busy after its call was cancelled");
    assert!(!snapshot.contains("/slow"), "{snapshot}");
    assert_eq!(browser.pages().await, pages);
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
        (
            "emulate_media",
            json!({ "tab": "t1", "action": "empty-media" }),
        ),
        (
            "certificate_hosts",
            json!({ "add": "localhost", "clear": true }),
        ),
        (
            "emulate_media",
            json!({ "tab": "t1", "color_scheme": "dark", "reduced_motion": "off" }),
        ),
        ("emulate_device", json!({ "tab": "t1" })),
        ("emulate_device", json!({ "tab": "t1", "touch": "off" })),
        ("emulate_network", json!({ "tab": "t1", "state": "slow" })),
        (
            "emulate_network",
            json!({ "tab": "t1", "state": "slow", "latency_ms": -1 }),
        ),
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

/// #162: `request_site_signin` is listed, says what to do without a profile
/// host, and with one asks it, reporting this server's working directory as
/// the project, then returns the copied and refused counts.
#[tokio::test]
async fn request_site_signin_copies_through_the_profile_host() {
    use clast_browser_engine_fake::{CookieEngine, FakeJars};
    use clast_browser_sdk::{SigninScope, SiteCookie};

    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let jars = FakeJars::default();
    jars.refuse("blocked");
    let (service, owner) = Service::new(CookieEngine(jars), state.path().join("files"));
    tokio::spawn(service.serve(listener));
    let grant = Client::connect(&socket, &owner)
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
    let tools = mcp.rpc("tools/list", json!({})).await;
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "request_site_signin")
        .unwrap()
        .clone();
    assert_eq!(tool["inputSchema"]["required"], json!(["site"]));

    let site = json!({ "site": "example.test" });
    let unavailable = mcp.err("request_site_signin", site.clone()).await;
    assert!(
        unavailable.starts_with("host_unavailable: "),
        "{unavailable}"
    );
    let advice = if cfg!(target_os = "macos") {
        "ask the person to open it"
    } else {
        "can sign in there instead"
    };
    assert!(unavailable.contains(advice), "{unavailable}");

    let mut host = ProfileHost::attach(Client::connect(&socket, &owner).await.unwrap())
        .await
        .unwrap();
    let answering = tokio::spawn(async move {
        let Some(Event::SiteSigninRequested {
            request,
            site,
            project,
            ..
        }) = host.next().await.unwrap()
        else {
            panic!("expected a site sign-in request");
        };
        let cookie = |name: &str| SiteCookie {
            name: name.into(),
            value: "1".into(),
            domain: "auth.example.test".into(),
            path: "/".into(),
            expires: None,
            secure: true,
            http_only: true,
            same_site: None,
        };
        let cookies = vec![cookie("sid"), cookie("blocked")];
        host.allow_site_signin(request, SigninScope::ThisTime, cookies)
            .await
            .unwrap();
        (site, project, host)
    });
    let copied = mcp.ok("request_site_signin", site).await;
    assert!(
        copied.starts_with("signed in to example.test: copied 1 cookie, approved this time"),
        "{copied}"
    );
    assert!(copied.ends_with("; refused 1: blocked"), "{copied}");
    let (asked, project, _host) = answering.await.unwrap();
    assert_eq!(asked, "example.test");
    assert!(
        project.is_some(),
        "the server reports its working directory"
    );
}

/// `fill_login` is listed, refused for a workspace token that did not join
/// a profile window, and for one that did asks the profile host, fills and
/// answers `[secret]` with no password anywhere in what the agent sees.
#[tokio::test]
async fn fill_login_fills_through_the_profile_host_and_shows_no_password() {
    use clast_browser_engine_fake::{FakeLogins, LoginEngine};
    use clast_browser_sdk::{JoinScope, SigninScope};

    const PASSWORD: &str = "mcp-password-5e90";
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let logins = FakeLogins::default();
    logins.save("https://example.test", "example.test", "ada", PASSWORD);
    let (service, owner) = Service::new(LoginEngine(logins.clone()), state.path().join("files"));
    // The person answers the join prompt here.
    service.set_auto_allow_join(false);
    tokio::spawn(service.serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut requests = Client::connect(&socket, &grant.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();
    host.browser()
        .set_profile_joinable("Clast Browser")
        .await
        .unwrap();
    let mut profile = ProfileHost::attach(Client::connect(&socket, &owner).await.unwrap())
        .await
        .unwrap();
    let joining = {
        let (socket, workspace) = (socket.clone(), grant.workspace.clone());
        tokio::spawn(async move {
            let mut pairing = Client::pair(&socket).await.unwrap();
            pairing.request_join(&workspace, "agent").await.unwrap()
        })
    };
    let request = loop {
        if let Some(Event::JoinRequested { request, .. }) = requests.next().await.unwrap() {
            break request;
        }
    };
    host.browser()
        .allow_join(request, JoinScope::ThisTime)
        .await
        .unwrap();
    let joined = joining.await.unwrap();

    let start = |token: String| {
        let socket = socket.clone();
        Mcp::start_with(move |cmd| {
            cmd.env_clear()
                .env("CLAST_BROWSER_SOCKET", &socket)
                .env("CLAST_BROWSER_TOKEN", &token);
        })
    };
    let mut mcp = start(joined.token.clone()).await;
    let tools = mcp.rpc("tools/list", json!({})).await;
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "fill_login")
        .unwrap()
        .clone();
    assert_eq!(tool["inputSchema"]["required"], json!(["tab", "ref"]));
    let description = tool["description"].as_str().unwrap();
    for word in [
        "[secret]",
        "no_saved_login",
        "stale_ref",
        "approval_ended",
        "signin_denied",
    ] {
        assert!(description.contains(word), "{description}");
    }

    mcp.ok("open", json!({ "url": "https://example.test/login" }))
        .await;
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    let field = ref_of(&snap, "Password");
    let args = json!({ "tab": "t1", "ref": field });

    let answering = tokio::spawn(async move {
        let Some(Event::LoginFillRequested {
            request,
            usernames,
            project,
            ..
        }) = profile.next().await.unwrap()
        else {
            panic!("expected a login fill request");
        };
        profile
            .allow_login_fill(request, SigninScope::ThisTime, None)
            .await
            .unwrap();
        (usernames, project, profile)
    });
    let filled = mcp.ok("fill_login", args.clone()).await;
    assert!(
        filled.starts_with(
            "filled the saved login ada of example.test into the password field; the password stays hidden: [secret]"
        ),
        "{filled}"
    );
    assert!(!filled.contains(PASSWORD), "{filled}");
    assert_eq!(logins.filled(), [("ada".into(), PASSWORD.into())]);
    let (usernames, project, _profile) = answering.await.unwrap();
    assert_eq!(usernames, ["ada"]);
    assert!(
        project.is_none(),
        "a grant reports a project only if it joined with one"
    );

    // A workspace token that did not join is refused, with what to do.
    let mut plain = start(grant.token.clone()).await;
    plain
        .ok("open", json!({ "url": "https://example.test/login" }))
        .await;
    let snap = plain.ok("snapshot", json!({ "tab": "t1" })).await;
    let field = ref_of(&snap, "Password");
    let refused = plain
        .err("fill_login", json!({ "tab": "t1", "ref": field }))
        .await;
    assert!(refused.starts_with("forbidden: "), "{refused}");
    let advice = if cfg!(target_os = "macos") {
        "may fill saved logins"
    } else {
        "Saved logins need the Clast Browser app on a Mac for now."
    };
    assert!(refused.contains(advice), "{refused}");
}

/// #911: `request_human` is listed with its schema, sets a request the
/// owner sees, repeats it by id, and resolves it.
#[tokio::test]
async fn request_human_asks_for_the_person_and_resolves() {
    let mut fixture = PairingFixture::start().await;
    let grant = fixture.owner.create_workspace().await.unwrap();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &fixture.socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let tools = mcp.rpc("tools/list", json!({})).await;
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "request_human")
        .unwrap()
        .clone();
    let schema = &tool["inputSchema"];
    assert_eq!(schema["required"], json!(["tab"]));
    assert_eq!(
        schema["properties"]["reason"]["enum"],
        json!(["login", "captcha", "confirm", "other"])
    );
    assert_eq!(schema["properties"]["detail"]["maxLength"], 200);
    assert!(schema["properties"].get("action").is_none());

    mcp.ok("open", json!({})).await;
    let ask = json!({ "tab": "t1", "reason": "captcha", "detail": "solve the puzzle" });
    let first = mcp.ok("request_human", ask.clone()).await;
    assert!(first.contains("request h1"), "{first}");
    let again = mcp.ok("request_human", ask).await;
    assert!(again.contains("request h1"), "{again}");
    let sessions = fixture.owner.browser().list_sessions().await.unwrap();
    let open = &sessions[0].human_requests;
    assert_eq!(open.len(), 1, "{sessions:?}");
    assert_eq!(open[0].detail.as_deref(), Some("solve the puzzle"));

    let done = mcp
        .ok("request_human", json!({ "tab": "t1", "resolved": true }))
        .await;
    assert!(done.contains("resolved"), "{done}");
    let sessions = fixture.owner.browser().list_sessions().await.unwrap();
    assert!(sessions[0].human_requests.is_empty());

    let err = mcp.err("request_human", json!({ "tab": "t1" })).await;
    assert_eq!(err, "bad_request: missing argument reason");
    let err = mcp
        .err("request_human", json!({ "tab": "t1", "reason": "payment" }))
        .await;
    assert!(err.starts_with("bad_request"), "{err}");
}

/// #898: a change carries the caller's action id, and `receipt` answers
/// what became of it, from this session or another one.
#[tokio::test]
async fn a_change_with_an_action_id_has_a_receipt() {
    let mut fixture = PairingFixture::start().await;
    let grant = fixture.owner.create_workspace().await.unwrap();
    let start = || {
        Mcp::start_with(|cmd| {
            cmd.env_clear()
                .env("CLAST_BROWSER_SOCKET", &fixture.socket)
                .env("CLAST_BROWSER_TOKEN", &grant.token);
        })
    };
    let (mut mcp, mut other) = (start().await, start().await);

    let tools = mcp.rpc("tools/list", json!({})).await;
    let props = |name: &str| {
        let tools = tools["result"]["tools"].as_array().unwrap();
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        tool["inputSchema"]["properties"].clone()
    };
    assert_eq!(props("click")["action"]["type"], "string");
    assert!(props("tabs").get("action").is_none());

    mcp.ok("open", json!({ "action": "open-1" })).await;
    let receipt = other.ok("receipt", json!({ "action": "open-1" })).await;
    assert_eq!(receipt, "receipt open-1: done: the change ran\ntab: t1");
    let err = mcp
        .err(
            "navigate",
            json!({ "tab": "t1", "url": "about:blank", "action": "open-1" }),
        )
        .await;
    assert!(err.starts_with("duplicate_action"), "{err}");
    let receipt = mcp.ok("receipt", json!({ "action": "never-sent" })).await;
    assert!(
        receipt.starts_with("receipt never-sent: not_found: "),
        "{receipt}"
    );

    let err = mcp.err("tabs", json!({ "action": "a1" })).await;
    assert_eq!(err, "bad_request: unknown argument action");
    let err = mcp
        .err("click", json!({ "tab": "t1", "ref": "e1", "action": 7 }))
        .await;
    assert_eq!(err, "bad_request: argument action must be a string");
    let err = mcp.err("receipt", json!({})).await;
    assert_eq!(err, "bad_request: missing argument action");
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
        .rpc(
            "tools/call",
            json!({ "name": "snapshot", "arguments": { "tab": "t1" } }),
        )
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

// #984: the notice often came with the state lookup after the click.
#[tokio::test]
async fn a_refused_download_is_reported_once_for_every_click() {
    let (browser, base) = (browser().await, fixtures().await);
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let watcher = Client::connect(&socket, &grant.token).await.unwrap();
    let mut events = watcher.subscribe().await.unwrap();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    mcp.ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    let link = "document.body.innerHTML = '<a href=\"data:,report\" download=\"r.txt\">Report</a>'";
    mcp.ok("run_page_script", json!({ "tab": "t1", "source": link }))
        .await;
    let page = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    let link = ref_of(&page, "Report");

    for click in 1..=20 {
        // Chromium ignores a page's downloads past ten in a second.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let clicked = mcp.ok("click", json!({ "tab": "t1", "ref": link })).await;
        tokio::time::timeout(REPLY_TIMEOUT, async {
            while !matches!(
                events
                    .next()
                    .await
                    .unwrap()
                    .expect("the event stream ended"),
                Event::FileActivity { .. }
            ) {}
        })
        .await
        .unwrap_or_else(|_| panic!("click {click}: the download was not refused"));
        let next = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
        let heard = [&clicked, &next].map(|reply| reply.matches("download was refused").count());
        assert_eq!(heard[0] + heard[1], 1, "click {click}: {clicked}\n{next}");
    }
}

// #615: the evidence tools. Their behavior is tested through the SDK in
// `service/tests/acceptance.rs`; these check what the adapter makes of it.

/// Calls `name` until its text contains every needle, failing after 10 s.
async fn until(mcp: &mut Mcp, name: &str, args: Value, needles: &[&str]) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = mcp.ok(name, args.clone()).await;
        if needles.iter().all(|n| text.contains(n)) {
            return text;
        }
        assert!(std::time::Instant::now() < deadline, "{name}: {text}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn site_brief_explains_the_shop_api_and_a_script_gets_the_same_results() {
    use clast_browser_sdk::{BriefGap, BriefSource, BriefType, ErrorCode, Tab};

    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let state = browser.state.path();
    let socket = state.join("browser.sock");
    let owner = std::fs::read_to_string(state.join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut sdk = Client::connect(&socket, &grant.token).await.unwrap();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env("CLAST_BROWSER_STATE_DIR", state)
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let mut replies = Vec::new();
    let opened = mcp
        .ok("open", json!({"url": shop.url("/"), "action": "open-shop"}))
        .await;
    let tab = Tab(opened
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("opened tab ")
        .to_owned());
    replies.push(opened);
    let args = json!({"tab": &tab.0});

    // Same origin in the same window and in a separate workspace.
    let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();
    let hosted = host
        .open_tab(Some(&shop.url("/hostprivate")))
        .await
        .unwrap();
    host.browser()
        .set_joinable(Some("Fixture shop"))
        .await
        .unwrap();
    let mut host_events = Client::connect(&socket, &grant.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut pairing = Client::pair(&socket).await.unwrap();
    let answer = async {
        while let Some(event) = host_events.next().await.unwrap() {
            match event {
                Event::JoinRequested { request, .. } => {
                    host.browser().answer_join(request, true).await.unwrap()
                }
                Event::Joined { .. } => return,
                _ => {}
            }
        }
    };
    let (joined, ()) = tokio::time::timeout(PAIRING_WAIT, async {
        tokio::join!(
            pairing.request_join(&grant.workspace, "another fixture agent"),
            answer
        )
    })
    .await
    .unwrap();
    let mut joined = Client::connect(&socket, &joined.unwrap().token)
        .await
        .unwrap();
    let joined_tab = joined
        .open_tab(Some(&shop.url("/joinedprivate")))
        .await
        .unwrap();
    assert_eq!(
        joined.inspect().site_brief(&tab).await.unwrap_err().code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        sdk.inspect()
            .site_brief(&joined_tab)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Forbidden)
    );
    let other = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut other = Client::connect(&socket, &other.token).await.unwrap();
    other
        .open_tab(Some(&shop.url("/otherprivate")))
        .await
        .unwrap();
    assert_eq!(
        sdk.inspect().site_brief(&hosted).await.unwrap_err().code(),
        Some(ErrorCode::Forbidden)
    );
    // The session has seen two detail pages in another tab, which is on
    // the same origin. Numeric and opaque item IDs become one path.
    let detail = sdk
        .open_tab(Some(&shop.url("/item/7#detail-fragment-canary")))
        .await
        .unwrap();
    sdk.navigate(&detail, &shop.url("/item/saffron-teapot"))
        .await
        .unwrap();
    sdk.navigate(&detail, &shop.peer_url("/elsewhere"))
        .await
        .unwrap();
    replies.push(
        until(
            &mut mcp,
            "network",
            json!({"tab": &detail.0, "url_contains": "/api/foreigncanary"}),
            &["/api/foreigncanary"],
        )
        .await,
    );
    replies.push(
        mcp.ok(
            "workflow",
            json!({
                "tab": &tab.0, "action": "shop-search",
                "secrets": {"key": shop::SECRET},
                "steps": [
                    {"step":"fill","selector":"#private-input","secret":"key"},
                    {"step":"click","selector":"#search"},
                    {"step":"wait","text":"Search finished","timeout_ms":10000}
                ]
            }),
        )
        .await,
    );
    replies.push(
        mcp.ok("inspect", json!({"tab": &tab.0, "selector": "#results"}))
            .await,
    );
    for selector in ["#results > li", r#"[data-testid="refresh2"]"#] {
        replies.push(
            mcp.ok("inspect", json!({"tab": &tab.0, "selector": selector}))
                .await,
        );
    }
    replies.push(
        mcp.ok(
            "inspect",
            json!({
                "tab": &tab.0, "selector": r#"[data-example="selector-canary"]"#
            }),
        )
        .await,
    );
    let traffic = mcp
        .ok(
            "network",
            json!({"tab": &tab.0, "url_contains": "/api/search"}),
        )
        .await;
    let id = traffic.split_whitespace().next().unwrap();
    replies.push(
        mcp.ok("request", json!({"tab": &tab.0, "request": id}))
            .await,
    );
    replies.push(traffic);

    let snapshot = mcp.ok("snapshot", args.clone()).await;
    let refresh = ref_of(&snapshot, "Refresh availability");
    replies.push(snapshot);
    replies.push(
        mcp.ok("click", json!({"tab": &tab.0, "ref": refresh}))
            .await,
    );
    replies.push(until(&mut mcp, "snapshot", args.clone(), &["Refreshed"]).await);

    let n = shop.request_count();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let text = mcp.ok("site_brief", args.clone()).await;
    assert_eq!(shop.request_count(), n, "a read sent traffic to the shop");
    assert!(text.contains("<<<untrusted-page-content"), "{text}");
    assert!(brief.untrusted);
    assert!(
        brief.pages.iter().any(|page| page == "/item/{id}"),
        "{brief:?}"
    );
    let items = |path| brief.endpoints.iter().filter(move |e| e.path == path);
    let detail_api = items("/api/item/{id}")
        .next()
        .expect("grouped detail endpoint");
    assert_eq!(detail_api.method.as_deref(), Some("GET"));
    assert_eq!(detail_api.parameters, ["currency"]);
    assert_eq!(detail_api.statuses, [200]);
    assert!(
        detail_api
            .response
            .iter()
            .any(|f| f.field == "description" && f.types == [BriefType::String])
    );
    assert_eq!(items("/api/item/{id}").count(), 1);
    let owners = items("/api/item/{id}/owners").next().unwrap();
    assert!(
        owners
            .response
            .iter()
            .any(|field| field.field == "owners.{key}.active")
    );
    let downloads = items("/api/item/{id}/downloads").next().unwrap();
    assert!(
        downloads
            .response
            .iter()
            .any(|field| field.field == "count")
    );
    let external = items("/api/external").next().unwrap();
    assert_eq!(external.origin.as_deref(), Some(shop.peer_url("").as_str()));
    assert_eq!(external.source, BriefSource::Traffic);
    assert!(
        external
            .response
            .iter()
            .any(|field| field.field == "availability")
    );
    assert_eq!(brief.gaps[&BriefGap::StaticResourcesExcluded], 110);
    assert!(
        !brief.gaps.contains_key(&BriefGap::RequestsOmitted),
        "{brief:?}"
    );
    for (selector, matches) in [("#results > li", 2), (r#"[data-testid="refresh2"]"#, 1)] {
        assert!(
            brief
                .elements
                .iter()
                .any(|element| element.selector == selector && element.matches == matches)
        );
    }
    let graphql: Vec<_> = items("/api/graphql").collect();
    assert_eq!(graphql.len(), 2, "{brief:?}");
    assert_ne!(graphql[0].operation.unwrap(), graphql[1].operation.unwrap());
    for name in ["Prices", "Stock"] {
        assert!(
            graphql
                .iter()
                .any(|endpoint| endpoint.operation_name.as_deref() == Some(name))
        );
    }
    assert!(graphql.iter().any(|e| {
        e.request
            .iter()
            .any(|f| f.field == "variables.limit" && f.types == [BriefType::Number])
    }));
    assert!(graphql.iter().any(|e| {
        e.response
            .iter()
            .any(|f| f.field == "data.stock" && f.types == [BriefType::Boolean])
    }));
    assert_eq!(
        items("/api/recommendations").next().unwrap().source,
        BriefSource::Script
    );
    assert_eq!(
        items("/api/suggestions/{id}").next().unwrap().source,
        BriefSource::Script
    );
    assert_eq!(
        items("/api/search").next().unwrap().source,
        BriefSource::Traffic
    );
    assert!(
        brief
            .gaps
            .contains_key(&BriefGap::ScriptEndpointsUnexercised)
    );
    let search = brief
        .endpoints
        .iter()
        .position(|e| e.path == "/api/search")
        .unwrap();
    assert!(
        search
            < brief
                .endpoints
                .iter()
                .position(|e| e.path == "/api/external")
                .unwrap()
    );
    let action = brief
        .actions
        .iter()
        .find(|action| action.id.as_deref() == Some("shop-search"))
        .unwrap();
    assert_eq!(action.kind, "workflow");
    assert!(action.requests.contains(&(search as u32)), "{action:?}");
    assert!(
        brief
            .actions
            .iter()
            .find(|action| action.id.as_deref() == Some("open-shop"))
            .is_none_or(|action| { !action.requests.contains(&(search as u32)) })
    );
    let refresh = brief
        .endpoints
        .iter()
        .position(|e| e.path == "/api/refresh")
        .unwrap();
    assert!(
        brief.actions.iter().any(|action| {
            action.kind == "click" && action.id.is_none() && action.requests == [refresh as u32]
        }),
        "{brief:?}"
    );

    // Learn the origin, path, names and selector from MCP's text.
    let mut lines = text.lines();
    let origin = lines
        .next()
        .unwrap()
        .split_once(" origin=")
        .unwrap()
        .1
        .strip_suffix(">>>")
        .unwrap();
    assert_eq!(format!("{origin}/"), shop.url("/"));
    assert_eq!(brief.origin.as_deref(), Some(origin));
    let endpoint = lines
        .find(|line| line.contains("GET /api/search [observed in traffic]"))
        .unwrap();
    let path = endpoint.split_whitespace().nth(2).unwrap();
    let names = lines
        .next()
        .unwrap()
        .trim()
        .strip_prefix("Query: ")
        .unwrap();
    let [limit, query, sort]: [&str; 3] = names.split(", ").collect::<Vec<_>>().try_into().unwrap();
    let response = lines
        .find(|line| line.trim_start().starts_with("Response:"))
        .unwrap();
    assert!(
        response.contains("items (array)")
            && response.contains("items[].name (string)")
            && response.contains("items[].price (number)")
            && response.contains("utf8 (boolean)"),
        "{response}"
    );
    let selector = text
        .lines()
        .find(|line| line.starts_with("Selector #results "))
        .unwrap();
    assert!(selector.ends_with("1 match"), "{selector}");
    let selector = selector.split_whitespace().nth(1).unwrap();
    let page = mcp
        .ok(
            "workflow",
            json!({
                "tab": &tab.0, "steps":[{"step":"extract", "selector": selector}]
            }),
        )
        .await;
    let replayed = shop::search(origin, path, query, limit, sort).await;
    assert_eq!(replayed["total"], 2, "{replayed}");
    let first_extract = page
        .lines()
        .skip_while(|line| !line.starts_with("<<<untrusted-page-content"))
        .skip(1)
        .take_while(|line| !line.starts_with("<<<end-untrusted-page-content"));
    let page_names: Vec<_> = first_extract
        .map(str::trim)
        .filter(|line| !matches!(*line, "" | "•"))
        .collect();
    let replayed_names: Vec<_> = replayed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(page_names, replayed_names, "{page}");
    replies.push(page);
    replies.push(text.clone());
    for reply in &replies {
        for secret in [
            shop::COOKIE,
            shop::BEARER,
            shop::SECRET,
            "workflow%2Fsecret",
            "workflow%252Fsecret",
        ] {
            assert!(!reply.contains(secret), "{reply}");
        }
    }
    let serialized = serde_json::to_string(&brief).unwrap();
    for value in [
        shop::COOKIE,
        shop::BEARER,
        shop::SECRET,
        "workflow%2Fsecret",
        "workflow%252Fsecret",
        "graphql-literal-canary",
        "selector-canary",
        "fragment-canary",
        "value-canary",
        "static-shop-cookie-canary",
        "saffron-teapot",
        "reader@example.test",
        "reader%40example.test",
        "buyer@example.test",
        "Private fixture title",
        "Hidden detail title",
        "Desk lamp",
        "hostprivate",
        "joinedprivate",
        "otherprivate",
        "elsewhere",
        "foreigncanary",
    ] {
        assert!(
            !text.contains(value) && !serialized.contains(value),
            "{value}: {text}\n{serialized}"
        );
    }
    println!("{text}");

    mcp.ok(
        "workflow",
        json!({"tab": &tab.0, "steps":[{"step":"click", "selector":"#hide"}]}),
    )
    .await;
    let changed = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        changed
            .elements
            .iter()
            .any(|element| element.selector == "#results" && element.matches == 0)
    );
    host.navigate(&tab, &shop.url("/hostprivate"))
        .await
        .unwrap();
    assert_eq!(
        sdk.inspect().site_brief(&tab).await.unwrap_err().code(),
        Some(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn site_brief_reports_unloaded_selectors_without_loading_the_tab() {
    use clast_browser_sdk::{BriefGap, Tab, Target};

    let browser = browser_with(Some(1)).await;
    let shop = shop::Shop::start().await;
    let state = browser.state.path();
    let socket = state.join("browser.sock");
    let owner = std::fs::read_to_string(state.join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut sdk = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = sdk.open_tab(Some(&shop.url("/"))).await.unwrap();
    sdk.inspect()
        .element(&tab, Target::Selector("#results".into()), None, None)
        .await
        .unwrap();
    let Tab(other) = sdk.open_tab(Some(&shop.url("/item/7"))).await.unwrap();
    let before = shop.request_count();
    assert_eq!(sdk.usage().await.unwrap().unloaded_tabs, 1);
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(brief.pages.iter().any(|page| page == "/"));
    assert!(brief.gaps.contains_key(&BriefGap::SelectorsUnavailable));
    assert!(brief.gaps.contains_key(&BriefGap::ScriptSourcesOmitted));
    assert!(brief.elements.iter().all(|element| element.tab == other));
    assert_eq!(shop.request_count(), before);
    assert_eq!(sdk.usage().await.unwrap().unloaded_tabs, 1);
}

async fn brief_clients(browser: &Browser) -> (Client, Client) {
    let socket = browser.state.path().join("browser.sock");
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    (
        Client::connect(&socket, &grant.token).await.unwrap(),
        Client::connect(&socket, &grant.token).await.unwrap(),
    )
}

async fn wait_for_brief_tab(sdk: &mut Client, tab: &clast_browser_sdk::Tab, ready: &str) {
    tokio::time::timeout(FIXTURE_WAIT, async {
        while !sdk.tab_info(tab).await.unwrap().url.contains(ready) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture did not navigate");
}

#[tokio::test]
async fn site_brief_leaves_out_script_hints_of_another_sites_frame() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk.open_tab(Some(&shop.url("/framed"))).await.unwrap();
    // The frame's script is there to be found.
    let query = clast_browser_sdk::ScriptsQuery {
        search: Some("framehint".into()),
        ..Default::default()
    };
    let found = sdk.inspect().scripts(&tab, query).await.unwrap();
    assert!(clast_browser_sdk::describe_scripts(&found, true).contains("framehint"));

    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let hint = |path: &str| brief.endpoints.iter().any(|e| e.path == path);
    assert!(hint("/api/ownhint"), "{brief:?}");
    assert!(!hint("/api/framehint"), "{brief:?}");
}

#[tokio::test]
async fn site_brief_learns_credentials_before_filtering_the_requesting_site() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk
        .open_tab(Some(&shop.peer_url("/auth-then-shop")))
        .await
        .unwrap();
    wait_for_brief_tab(&mut sdk, &tab, shop::FOREIGN).await;
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .pages
            .iter()
            .any(|page| page == "/item/{id}/feed/{id}"),
        "{brief:?}"
    );
    assert!(
        brief.endpoints.iter().all(|e| e.path != "/api/refresh"),
        "{brief:?}"
    );
    assert!(
        !serde_json::to_string(&brief)
            .unwrap()
            .contains(shop::FOREIGN)
    );
    assert!(!clast_browser_sdk::describe_site_brief(&brief).contains(shop::FOREIGN));
}

#[tokio::test]
async fn site_brief_learns_fragments_removed_on_open() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk
        .open_tab(Some(
            &shop.url("/fragment-callback#access_token=quietcredential"),
        ))
        .await
        .unwrap();
    wait_for_brief_tab(&mut sdk, &tab, "/fragment-ready").await;
    assert_fragment_credential_hidden(&sdk.inspect().site_brief(&tab).await.unwrap());
}

#[tokio::test]
async fn site_brief_learns_fragments_from_another_origin_outside_the_sample() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let callback = sdk.open_tab(None).await.unwrap();
    sdk.navigate(
        &callback,
        &shop.peer_url("/redaction-fixture#/callback?access_token=quietcredential"),
    )
    .await
    .unwrap();
    for _ in 0..7 {
        sdk.open_tab(None).await.unwrap();
    }
    let tab = sdk
        .open_tab(Some(&shop.url("/fragment-callback")))
        .await
        .unwrap();
    wait_for_brief_tab(&mut sdk, &tab, "/fragment-ready").await;
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .gaps
            .contains_key(&clast_browser_sdk::BriefGap::TabsOmitted)
    );
    assert_fragment_credential_hidden(&brief);
}

#[tokio::test]
async fn site_brief_keeps_fragment_credentials_after_page_eviction() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk.open_tab(None).await.unwrap();
    sdk.navigate(
        &tab,
        &shop.url("/redaction-fixture#/access_token=quietcredential"),
    )
    .await
    .unwrap();
    for page in 0..25 {
        sdk.navigate(&tab, &shop.url(&format!("/redaction-fixture#visit={page}")))
            .await
            .unwrap();
    }
    sdk.navigate(&tab, &shop.url("/fragment-callback"))
        .await
        .unwrap();
    wait_for_brief_tab(&mut sdk, &tab, "/fragment-ready").await;
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .gaps
            .contains_key(&clast_browser_sdk::BriefGap::PagesOmitted)
    );
    assert_fragment_credential_hidden(&brief);
}

fn assert_fragment_credential_hidden(brief: &clast_browser_sdk::SiteBrief) {
    let text = clast_browser_sdk::describe_site_brief(brief);
    let json = serde_json::to_value(brief).unwrap();
    assert!(text.contains("GET /api/{id}"), "{text}");
    assert!(
        json["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| { entry["path"] == "/api/{id}" && entry["source"] == "traffic" })
    );
    assert!(!text.contains("quietcredential"));
    assert!(!json.to_string().contains("quietcredential"));
}

#[tokio::test]
async fn site_brief_uses_secrets_from_open_tabs_outside_the_sample_until_they_close() {
    let browser = browser_with(Some(2)).await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let secret = "quietsecret";
    let password = "quietpass";
    let oldest = sdk
        .open_tab(Some(&shop.url("/redaction-fixture")))
        .await
        .unwrap();
    let report = sdk
        .automation()
        .workflow_with_secrets(
            &oldest,
            serde_json::from_value::<Vec<clast_browser_sdk::WorkflowStep>>(json!([
                {"step":"fill","selector":"#private-input","secret":"key"},
                {"step":"fill","selector":"#password","text":password},
            ]))
            .unwrap(),
            serde_json::from_value(json!({"key":secret})).unwrap(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    for _ in 0..7 {
        sdk.open_tab(Some(&shop.peer_url("/otherprivate")))
            .await
            .unwrap();
    }
    let tab = sdk
        .open_tab(Some(
            &shop.url(&format!("/item/7/feed/{secret}/{password}")),
        ))
        .await
        .unwrap();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .pages
            .iter()
            .any(|page| page == "/item/{id}/feed/{id}/{id}"),
        "{brief:?}"
    );
    let json = serde_json::to_string(&brief).unwrap();
    let text = clast_browser_sdk::describe_site_brief(&brief);
    for value in [secret, password] {
        assert!(!json.contains(value) && !text.contains(value));
    }
    sdk.close_tab(&oldest).await.unwrap();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .pages
            .iter()
            .any(|page| page.ends_with(&format!("/{secret}/{password}"))),
        "{brief:?}"
    );
}

#[tokio::test]
async fn site_brief_review_uses_own_workflow_secrets_after_hand_back_until_close() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let socket = browser.state.path().join("browser.sock");
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut sdk = Client::connect(&socket, &grant.token).await.unwrap();
    let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();
    let shared = sdk
        .open_tab(Some(&shop.url("/redaction-fixture")))
        .await
        .unwrap();
    host.browser().take_over(&shared).await.unwrap();
    let report = host
        .automation()
        .workflow_with_secrets(
            &shared,
            serde_json::from_value::<Vec<clast_browser_sdk::WorkflowStep>>(json!([
                {"step":"fill","selector":"#private-input","secret":"key"}
            ]))
            .unwrap(),
            serde_json::from_value(json!({"key":"fixturehost"})).unwrap(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    host.browser().hand_back(&shared).await.unwrap();

    let report = sdk
        .automation()
        .workflow_with_secrets(
            &shared,
            serde_json::from_value::<Vec<clast_browser_sdk::WorkflowStep>>(json!([
                {"step":"fill","selector":"#private-input","secret":"key"},
                {"step":"fill","selector":"#password","secret":"password"},
                {"step":"click","selector":"#password["},
            ]))
            .unwrap(),
            serde_json::from_value(json!({"key":"quietsecret","password":"quietpass"})).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(report.passed, 2, "{report:?}");
    assert_eq!(report.failed.unwrap().step, 3);

    let tab = sdk
        .open_tab(Some(
            &shop.url("/item/7/feed/quietsecret/quietpass/fixturehost"),
        ))
        .await
        .unwrap();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .pages
            .iter()
            .any(|page| page == "/item/{id}/feed/{id}/{id}/fixturehost")
    );
    let json = serde_json::to_string(&brief).unwrap();
    let text = clast_browser_sdk::describe_site_brief(&brief);
    for value in ["quietsecret", "quietpass"] {
        assert!(!json.contains(value) && !text.contains(value));
    }

    sdk.close_tab(&shared).await.unwrap();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .pages
            .iter()
            .any(|page| page == "/item/{id}/feed/quietsecret/quietpass/fixturehost")
    );
}

#[tokio::test]
async fn site_brief_uses_caller_workflow_secrets_from_a_host_tab_until_close() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let socket = browser.state.path().join("browser.sock");
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut sdk = Client::connect(&socket, &grant.token).await.unwrap();
    let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();
    let shared = host
        .open_tab(Some(&shop.url("/redaction-fixture")))
        .await
        .unwrap();
    for (client, value) in [(&mut host, "fixturehost"), (&mut sdk, "fixtureagent")] {
        let report = client
            .automation()
            .workflow_with_secrets(
                &shared,
                serde_json::from_value::<Vec<clast_browser_sdk::WorkflowStep>>(json!([
                    {"step":"fill","selector":"#private-input","secret":"key"}
                ]))
                .unwrap(),
                serde_json::from_value(json!({"key": value})).unwrap(),
            )
            .await
            .unwrap();
        assert!(report.failed.is_none(), "{report:?}");
    }

    let tab = sdk
        .open_tab(Some(&shop.url("/item/7/feed/fixtureagent/fixturehost")))
        .await
        .unwrap();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let json = serde_json::to_string(&brief).unwrap();
    let text = clast_browser_sdk::describe_site_brief(&brief);
    for reply in [&json, &text] {
        assert!(
            reply.contains("/item/{id}/feed/{id}/fixturehost"),
            "{reply}"
        );
        assert!(!reply.contains("fixtureagent"), "{reply}");
    }

    host.close_tab(&shared).await.unwrap();
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .pages
            .iter()
            .any(|page| page == "/item/{id}/feed/fixtureagent/fixturehost"),
        "{brief:?}"
    );
}

#[tokio::test]
async fn site_brief_password_evidence_stops_at_tab_ownership_boundary() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let socket = browser.state.path().join("browser.sock");
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut sdk = Client::connect(&socket, &grant.token).await.unwrap();
    let mut host = Client::connect(&socket, &grant.host_token).await.unwrap();

    let tab = sdk
        .open_tab(Some(
            &shop.url("/item/7/feed/fixtureperson/fixturebefore/fixtureafter"),
        ))
        .await
        .unwrap();
    let private = host
        .open_tab(Some(&shop.url("/redaction-fixture")))
        .await
        .unwrap();
    let shared = sdk
        .open_tab(Some(&shop.url("/redaction-fixture")))
        .await
        .unwrap();
    for (person, tab, value) in [
        (true, &private, "fixtureperson"),
        (false, &shared, "fixturebefore"),
        (true, &shared, "fixtureafter"),
    ] {
        let client = if person { &mut host } else { &mut sdk };
        let report = client
            .automation()
            .workflow(
                tab,
                serde_json::from_value::<Vec<clast_browser_sdk::WorkflowStep>>(json!([
                    {"step":"fill","selector":"#password","text":value}
                ]))
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(report.failed.is_none(), "{report:?}");
    }

    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let text = clast_browser_sdk::describe_site_brief(&brief);
    let json = serde_json::to_string(&brief).unwrap();
    assert!(
        text.contains("/item/{id}/feed/fixtureperson/{id}/fixtureafter"),
        "{text}"
    );
    assert!(
        json.contains("/item/{id}/feed/fixtureperson/{id}/fixtureafter"),
        "{json}"
    );
    assert!(!text.contains("fixturebefore") && !json.contains("fixturebefore"));
}

#[tokio::test]
async fn site_brief_attributes_workflow_selectors_to_each_steps_origin() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk
        .open_tab(Some(&shop.url("/workflow-departure")))
        .await
        .unwrap();
    let steps: Vec<clast_browser_sdk::WorkflowStep> = serde_json::from_value(json!([
        {"step":"assert","visible":{"selector":"#departure"}},
        {"step":"click","selector":"#nextsite"},
        {"step":"wait","visible":{"selector":"#arrival"}},
        {"step":"wait","gone":{"selector":"#absent"}},
        {"step":"assert","visible":{"selector":"#optional"},"optional":true}
    ]))
    .unwrap();
    let report = sdk.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.passed, 4, "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert_eq!(
        report.url.as_deref(),
        Some(shop.peer_url("/workflow-arrival").as_str())
    );

    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let elements: Vec<_> = brief
        .elements
        .iter()
        .map(|e| (e.selector.as_str(), e.matches))
        .collect();
    assert_eq!(elements, [("#arrival", 1), ("#absent", 0)]);
    sdk.back(&tab).await.unwrap();
    wait_for_brief_tab(&mut sdk, &tab, "/workflow-departure").await;
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let elements: Vec<_> = brief
        .elements
        .iter()
        .map(|e| (e.selector.as_str(), e.matches))
        .collect();
    assert_eq!(
        elements,
        [("#departure", 1), ("#nextsite", 1)],
        "{:?}",
        serde_json::to_value(&brief).unwrap()["gaps"]
    );
}

#[tokio::test]
async fn site_brief_keeps_actions_without_requests_after_a_redirected_open() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk
        .open_tab(Some(&shop.peer_url("/redirect-to-shop")))
        .await
        .unwrap();
    let report = sdk
        .automation()
        .workflow_with_secrets(
            &tab,
            serde_json::from_value::<Vec<clast_browser_sdk::WorkflowStep>>(
                json!([{"step":"click","selector":"#hide"}]),
            )
            .unwrap(),
            Default::default(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    assert!(
        brief
            .actions
            .iter()
            .any(|a| a.kind == "workflow" && a.requests.is_empty()),
        "{brief:?}"
    );
}

#[tokio::test]
async fn site_brief_reports_bodies_skipped_by_the_shared_byte_budget() {
    let browser = browser().await;
    let shop = shop::Shop::start().await;
    let (mut sdk, _) = brief_clients(&browser).await;
    let tab = sdk.open_tab(Some(&shop.url("/body-budget"))).await.unwrap();
    let mut title = String::new();
    let ready = tokio::time::timeout(FIXTURE_WAIT, async {
        while title != "Budget ready" {
            tokio::time::sleep(Duration::from_millis(20)).await;
            title = sdk.tab_info(&tab).await.unwrap().title.text;
        }
    })
    .await;
    assert!(
        ready.is_ok(),
        "fixture did not finish its requests: {title:?}"
    );
    let brief = sdk.inspect().site_brief(&tab).await.unwrap();
    let json = serde_json::to_value(&brief).unwrap();
    assert!(
        json["gaps"]["body_budget_exceeded"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "{brief:?}"
    );
    let post = brief
        .endpoints
        .iter()
        .find(|e| e.method.as_deref() == Some("POST") && e.path == "/api/large")
        .unwrap();
    assert!(post.request.is_empty(), "{post:?}");
    assert!(
        post.response.iter().any(|f| f.field == "payload"),
        "{post:?}"
    );
}

#[tokio::test]
async fn site_brief_leaves_a_tab_available_for_concurrent_eviction() {
    let browser = browser_with(Some(2)).await;
    let shop = shop::Shop::start().await;
    let (mut sdk, mut second) = brief_clients(&browser).await;
    let a = sdk.open_tab(Some(&shop.url("/body-budget"))).await.unwrap();
    let b = sdk.open_tab(Some(&shop.url("/body-budget"))).await.unwrap();
    for tab in [&a, &b] {
        tokio::time::timeout(FIXTURE_WAIT, async {
            while sdk.tab_info(tab).await.unwrap().title.text != "Budget ready" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fixture did not finish its requests");
    }
    let (brief, opened) = tokio::join!(sdk.inspect().site_brief(&b), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        second.open_tab(Some(&shop.url("/item/7"))).await
    },);
    assert!(!brief.unwrap().endpoints.is_empty());
    assert!(opened.is_ok(), "{opened:?}");
}

#[tokio::test]
async fn site_brief_reports_unsupported_when_the_engine_has_no_traffic_record() {
    let mut fixture = PairingFixture::start().await;
    let grant = fixture
        .owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env("CLAST_BROWSER_STATE_DIR", fixture.state.path())
            .env("CLAST_BROWSER_SOCKET", &fixture.socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let error = mcp.err("site_brief", json!({"tab": "t1"})).await;
    assert!(error.starts_with("unsupported:"), "{error}");
}

#[tokio::test]
async fn console_network_and_a_response_body() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/evidence.html") }))
        .await;

    let errors = until(
        &mut mcp,
        "console",
        json!({ "tab": "t1", "min_level": "error" }),
        &["boom from evidence 42", "thrown from evidence"],
    )
    .await;
    assert!(!errors.contains("careful"), "{errors}");
    // Page text stays between the markers.
    assert!(
        errors.starts_with("error") && errors.contains("<<<untrusted-page-content nonce="),
        "{errors}"
    );

    let failed = until(
        &mut mcp,
        "network",
        json!({ "tab": "t1", "failed_only": true }),
        &["missing.json"],
    )
    .await;
    let (failed, cursor) = failed.split_once("\ncursor: ").unwrap();
    assert_eq!(failed.lines().count(), 1, "{failed}");
    assert!(failed.contains(" GET 404 "), "{failed}");
    let since = json!({ "tab": "t1", "since": cursor, "type": "document", "method": "GET" });
    let since = mcp.ok("network", since).await;
    assert!(since.starts_with("no requests\ncursor: "), "{since}");

    let page = mcp
        .ok(
            "network",
            json!({ "tab": "t1", "url_contains": "evidence.html" }),
        )
        .await;
    let id = page.split_whitespace().next().unwrap();
    let request = mcp
        .ok("request", json!({ "tab": "t1", "request": id }))
        .await;
    let (head, rest) = request.split_once('\n').unwrap();
    assert_eq!(head, format!("request {id}"));
    assert!(
        rest.starts_with("<<<untrusted-page-content nonce=")
            && rest.contains(&format!("\nGET {base}/evidence.html -> 200\n"))
            && rest.contains("\nresponse headers:\n")
            && rest.contains("\n  content-type: text/html"),
        "{request}"
    );
    let body = mcp
        .ok("response_body", json!({ "tab": "t1", "request": id }))
        .await;
    assert!(
        body.contains("<<<untrusted-page-content") && body.contains("hello from evidence"),
        "{body}"
    );
    assert!(!body.contains("truncated"), "{body}");
    let cut = mcp
        .ok(
            "response_body",
            json!({ "tab": "t1", "request": id, "max_bytes": 10 }),
        )
        .await;
    assert!(
        cut.ends_with("truncated: the body is longer than max_bytes"),
        "{cut}"
    );

    let scripts = mcp.ok("scripts", json!({ "tab": "t1" })).await;
    let (head, rest) = scripts.split_once('\n').unwrap();
    assert!(head.ends_with(" scripts"), "{scripts}");
    assert!(
        rest.starts_with("<<<untrusted-page-content nonce=") && rest.contains(" inline at "),
        "{scripts}"
    );
    let found = mcp
        .ok(
            "scripts",
            json!({ "tab": "t1", "search": "boom from evidence" }),
        )
        .await;
    assert!(
        found.starts_with("1 matches\n<<<untrusted-page-content nonce=")
            && found.contains(&format!("{base}/evidence.html:"))
            && found.contains("\n  | "),
        "{found}"
    );
    // What it printed is enough to read the source there, and to read on.
    let place = found.lines().nth(2).unwrap();
    let id = place.split(' ').next().unwrap();
    let mut numbers = place.rsplit(':').map(|n| n.parse::<u32>().unwrap());
    let (column, line) = (numbers.next().unwrap(), numbers.next().unwrap());
    let at = |line: u32, column: u32| json!({ "tab": "t1", "script": id, "line": line, "column": column, "max_bytes": 4 });
    let source = mcp.ok("scripts", at(line, column)).await;
    assert!(
        source.starts_with(&format!("script {id} from {line}:{column}\n"))
            && source.contains("\nboom\n"),
        "{source}"
    );
    let next = format!("truncated: read on from line {line}, column {}", column + 4);
    assert!(source.ends_with(&next), "{source}");
    let source = mcp.ok("scripts", at(line, column + 4)).await;
    assert!(source.contains("\n fro\n"), "{source}");
}

/// Width and height from a PNG's header.
fn png_size(content: &[Value]) -> (u32, u32) {
    use base64::Engine as _;
    assert_eq!(content[0]["type"], "image", "{content:?}");
    let png = base64::engine::general_purpose::STANDARD
        .decode(content[0]["data"].as_str().unwrap())
        .unwrap();
    let be = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    (be(16), be(20))
}

#[tokio::test]
async fn element_and_full_page_screenshots() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/shot.html") }))
        .await;
    let snap = mcp.ok("snapshot", json!({ "tab": "t1" })).await;
    let target = ref_of(&snap, "Target");

    // The fixture's button: 123 x 45 plus a 3 px border on each side.
    let (err, content) = mcp
        .tool("screenshot", json!({ "tab": "t1", "ref": target }))
        .await;
    assert!(!err, "{content:?}");
    assert_eq!(png_size(&content), (129, 51));

    let (_, viewport) = mcp.tool("screenshot", json!({ "tab": "t1" })).await;
    let (_, page) = mcp
        .tool("screenshot", json!({ "tab": "t1", "full_page": true }))
        .await;
    let ((_, view_h), (_, page_h)) = (png_size(&viewport), png_size(&page));
    assert!(page_h >= 2500 && view_h < page_h, "{view_h} vs {page_h}");
}

#[tokio::test]
async fn capture_errors_and_failed_retention_keep_the_mcp_connection() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({})).await;
    let shot = json!({"tab": "t1", "save": true});
    mcp.ok("screenshot", shot.clone()).await;
    let captures = browser.state.path().join("captures");
    let lock = captures.join("retention.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(lock).unwrap();

    let key = json!({"tab": "t1", "key": "Shift"});
    mcp.ok("key_down", key.clone()).await;
    let saved = mcp.ok("screenshot", shot.clone()).await;
    let path = saved
        .lines()
        .find_map(|line| line.strip_prefix("file: "))
        .unwrap();
    assert!(Path::new(path).is_file(), "{saved}");

    std::fs::rename(&captures, captures.with_extension("old")).unwrap();
    std::fs::write(captures, []).unwrap();
    let error = mcp.err("screenshot", shot).await;
    assert!(error.starts_with("engine:"), "{error}");
    let held = mcp.err("key_down", key.clone()).await;
    assert!(held.contains("already held"), "{held}");
    mcp.ok("key_up", key).await;
}

#[tokio::test]
async fn a_trace_names_the_long_task() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/longtask.html") }))
        .await;
    let spin = ref_of(&mcp.ok("snapshot", json!({ "tab": "t1" })).await, "Spin");

    let started = mcp.ok("chromium_trace_start", json!({ "tab": "t1" })).await;
    assert!(started.contains("chromium_trace_stop"), "{started}");
    mcp.ok("click", json!({ "tab": "t1", "ref": spin })).await;
    let trace = mcp.ok("chromium_trace_stop", json!({ "tab": "t1" })).await;

    let named = trace
        .split("function:\n")
        .nth(1)
        .unwrap_or_else(|| panic!("no long task names a function:\n{trace}"));
    assert!(
        named.starts_with("<<<untrusted-page-content") && named.contains("deliberateLongTask"),
        "{trace}"
    );
    let raw = trace
        .lines()
        .last()
        .unwrap()
        .strip_prefix("raw trace: ")
        .unwrap();
    assert!(Path::new(raw).is_file(), "{trace}");
}

#[tokio::test]
async fn a_recording_stops_into_a_file() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({ "url": format!("{base}/counter.html") }))
        .await;
    let add = ref_of(&mcp.ok("snapshot", json!({ "tab": "t1" })).await, "Add one");

    mcp.ok("chromium_record_start", json!({ "tab": "t1" }))
        .await;
    let busy = mcp
        .err("chromium_record_start", json!({ "tab": "t1" }))
        .await;
    assert!(busy.starts_with("busy: "), "{busy}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    mcp.ok("click", json!({ "tab": "t1", "ref": add })).await;
    let rec = mcp.ok("chromium_record_stop", json!({ "tab": "t1" })).await;

    assert!(rec.starts_with("recorded "), "{rec}");
    let file = rec.lines().nth(1).unwrap().strip_prefix("file: ").unwrap();
    assert!(file.ends_with(".mov") && Path::new(file).is_file(), "{rec}");
    // Stopping what is not running is the service's typed error.
    let none = mcp
        .err("chromium_record_stop", json!({ "tab": "t1" }))
        .await;
    assert!(!none.starts_with("connection: "), "{none}");
}

#[tokio::test]
async fn evidence_arguments_are_checked_before_the_service() {
    let browser = browser().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    for (tool, args) in [
        (
            "screenshot",
            json!({ "tab": "t1", "ref": "e1", "full_page": true }),
        ),
        ("screenshot", json!({ "tab": "t1", "full_page": "yes" })),
        ("console", json!({ "tab": "t1", "min_level": "loud" })),
        ("network", json!({ "tab": "t1", "failed_only": 1 })),
        ("network_messages", json!({ "tab": "t1" })),
        ("request", json!({ "tab": "t1" })),
        ("response_body", json!({ "tab": "t1" })),
        ("scripts", json!({ "tab": "t1", "line": -1 })),
        ("scripts", json!({ "tab": "t1", "search": 1 })),
        (
            "site_brief",
            json!({ "tab": "t1", "origin": "http://example.test" }),
        ),
        (
            "response_body",
            json!({ "tab": "t1", "request": "r1", "max_bytes": -1 }),
        ),
        (
            "response_body",
            json!({ "tab": "t1", "request": "r1", "max_bytes": 1.5 }),
        ),
    ] {
        let err = mcp.err(tool, args.clone()).await;
        assert!(err.starts_with("bad_request: "), "{tool} {args}: {err}");
    }
    assert_eq!(mcp.ok("tabs", json!({})).await, "no open tabs");
}

/// #614: one call runs the steps and prints the outcome, the final state
/// and evidence handles; the handles fetch a snapshot and an image.
#[tokio::test]
async fn a_workflow_runs_in_one_call_and_its_evidence_is_fetched_by_handle() {
    let (browser, base) = (browser().await, fixtures().await);
    let mut mcp = Mcp::start(browser.state.path()).await;
    mcp.ok("open", json!({})).await;
    let url = format!("{base}/workflow.html");
    let out = mcp
        .ok(
            "workflow",
            json!({ "tab": "t1", "steps": [
                { "step": "navigate", "url": url },
                { "step": "type", "selector": "#who", "text": "Ada" },
                { "step": "click", "selector": "#save" },
                { "step": "wait", "text": "Saved Ada" },
                { "step": "assert", "visible": { "selector": "#done" } },
            ] }),
        )
        .await;
    assert!(out.starts_with("all 5 steps passed\ntab t1 at "), "{out}");
    let handle = |kind: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(&format!("{kind}: ")))
            .and_then(|l| l.split_whitespace().next())
            .unwrap_or_else(|| panic!("no {kind} handle in {out}"))
            .to_owned()
    };
    let snap = mcp
        .ok("evidence", json!({ "handle": handle("snapshot") }))
        .await;
    assert!(
        snap.contains("<<<untrusted-page-content") && snap.contains("Saved Ada"),
        "{snap}"
    );
    let (err, content) = mcp
        .tool("evidence", json!({ "handle": handle("screenshot") }))
        .await;
    assert!(!err && content[0]["type"] == "image", "{content:?}");

    let out = mcp
        .ok(
            "workflow",
            json!({ "tab": "t1", "steps": [
                { "step": "navigate", "url": url },
                { "step": "assert", "text": "Saved" },
            ] }),
        )
        .await;
    assert!(
        out.starts_with("step 2 of 2 failed (1 before it passed)\nassertion_failed: "),
        "{out}"
    );
    let err = mcp.err("evidence", json!({ "handle": "ev-nope" })).await;
    assert!(err.starts_with("unknown_evidence: "), "{err}");

    // #819: the page echoes a secret; the result and the snapshot show
    // [secret] in its place, and no screenshot is taken.
    let out = mcp
        .ok(
            "workflow",
            json!({ "tab": "t1", "secrets": { "who": "Grace Hopper" }, "steps": [
                { "step": "navigate", "url": url },
                { "step": "fill", "selector": "#who", "secret": "who" },
                { "step": "click", "selector": "#save" },
                { "step": "wait", "text": "Saved " },
                { "step": "extract", "selector": "#done" },
                { "step": "assert", "text": "Grace" },
            ] }),
        )
        .await;
    // Conditions still read the page itself.
    assert!(out.starts_with("all 6 steps passed"), "{out}");
    assert!(
        out.contains("Saved [secret]")
            && !out.contains("Grace Hopper")
            && !out.contains("screenshot:"),
        "{out}"
    );
    let snapshot = out
        .lines()
        .find_map(|l| l.strip_prefix("snapshot: "))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("no snapshot handle in {out}"));
    let snap = mcp.ok("evidence", json!({ "handle": snapshot })).await;
    assert!(
        snap.contains("Saved [secret]") && !snap.contains("Grace Hopper"),
        "{snap}"
    );
    // The URL a GET form would send the value in.
    let out = mcp
        .ok(
            "workflow",
            json!({ "tab": "t1", "secrets": { "who": "Grace Hopper" }, "steps": [
                { "step": "navigate", "url": format!("{url}?who=Grace+Hopper") },
            ] }),
        )
        .await;
    assert!(
        out.contains("workflow.html?who=[secret]") && !out.contains("Grace+Hopper"),
        "{out}"
    );
    // The tab's network log keeps the request; a later read redacts it.
    let log = mcp.ok("network", json!({ "tab": "t1" })).await;
    assert!(
        log.contains("?who=[secret]") && !log.contains("Grace+Hopper"),
        "{log}"
    );
    // A recording would show what is typed: no secret workflow meanwhile.
    mcp.ok("chromium_record_start", json!({ "tab": "t1" }))
        .await;
    // A second start fails and leaves the first one's guard in place.
    mcp.err("chromium_record_start", json!({ "tab": "t1" }))
        .await;
    let err = mcp
        .err(
            "workflow",
            json!({ "tab": "t1", "secrets": { "who": "Grace Hopper" }, "steps": [
                { "step": "fill", "selector": "#who", "secret": "who" },
            ] }),
        )
        .await;
    assert!(err.starts_with("busy: "), "{err}");
    // A static page may give no frame to save; the recording ends either way.
    mcp.tool("chromium_record_stop", json!({ "tab": "t1" }))
        .await;
    mcp.ok(
        "workflow",
        json!({ "tab": "t1", "secrets": { "who": "Grace Hopper" }, "steps": [
            { "step": "fill", "selector": "#who", "secret": "who" },
        ] }),
    )
    .await;
    let err = mcp
        .err(
            "workflow",
            json!({ "tab": "t1", "steps": [{ "step": "paste", "secret": "nope" }] }),
        )
        .await;
    assert!(err.starts_with("bad_request: "), "{err}");
    for steps in [
        json!([]),
        json!([{ "step": "jump" }]),
        json!("navigate"),
        json!([{ "step": "click", "ref": "e1", "selector": "#save" }]),
        json!([{ "step": "wait", "text": "Saved", "timeout": 30000 }]),
    ] {
        let err = mcp
            .err("workflow", json!({ "tab": "t1", "steps": steps }))
            .await;
        assert!(err.starts_with("bad_request: "), "{steps}: {err}");
    }
}

// #664: the notes loop, the person on the SDK and the agent on MCP, in one
// workspace.
#[tokio::test]
async fn a_note_goes_from_the_person_to_the_agent_and_back() {
    use clast_browser_sdk::{Client, Event, NoteImage, NoteStatus, Tab};
    let (browser, base) = (browser().await, fixtures().await);
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &grant.token).await.unwrap();
    let mut events = Client::connect(&socket, &grant.token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut agent = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;

    let url = format!("{base}/counter.html");
    let tab = person.open_tab(Some(&url)).await.unwrap();
    let snap = person.snapshot(&tab).await.unwrap();
    let button = ref_of(&snap.content.text, r#"button "Add one""#);
    let note = person
        .notes()
        .create_note(
            &tab,
            &button,
            snap.revision,
            "make this button bigger",
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        agent.ok("notes", json!({})).await,
        "no notes",
        "a draft stays with the person"
    );
    person.notes().send_notes().await.unwrap();

    let listed = agent.ok("notes", json!({})).await;
    assert!(
        listed.contains(&format!("note {} (open) on tab {}", note.note, tab.0)),
        "{listed}"
    );
    assert!(listed.contains(r#"- button "Add one""#), "{listed}");
    assert!(
        listed.contains("the person wrote: make this button bigger"),
        "{listed}"
    );
    assert!(listed.contains("request_revision: 2"), "{listed}");
    let (err, pinned) = agent
        .tool(
            "note_image",
            json!({ "note": note.note, "image": "pinned" }),
        )
        .await;
    assert!(!err);
    assert!(png_size(&pinned).0 > 0);
    let acked = agent
        .ok(
            "note_ack",
            json!({ "note": note.note, "request_revision": 2 }),
        )
        .await;
    assert!(acked.contains("(acknowledged)"), "{acked}");

    // The agent's fix lands as a new document in the person's tab.
    agent
        .ok("navigate", json!({ "tab": tab.0, "url": url }))
        .await;
    let answered = agent
        .ok(
            "note_answer",
            json!({ "note": note.note, "request_revision": 2, "text": "made it bigger" }),
        )
        .await;
    assert!(answered.contains("(answered)"), "{answered}");
    assert!(!answered.contains("ELEMENT MISSING"), "{answered}");
    let (err, capture) = agent
        .tool(
            "note_image",
            json!({ "note": note.note, "image": "answer" }),
        )
        .await;
    assert!(!err && png_size(&capture).0 > 0, "{capture:?}");

    let seen = person.notes().list_notes(false).await.unwrap();
    let answer = seen[0].answer.clone().expect("answered");
    assert!(answer.revision > note.revision, "{answer:?} after {note:?}");
    assert!(!answer.element_missing);
    assert_eq!(answer.text, "made it bigger");
    let shot = person
        .notes()
        .note_image(&note.note, NoteImage::Answer)
        .await
        .unwrap();
    assert_eq!(shot.revision, answer.revision);
    assert_eq!(
        person.tab_info(&Tab(tab.0.clone())).await.unwrap().revision,
        answer.revision
    );
    let resolved = person.notes().resolve_note(&note.note).await.unwrap();
    assert_eq!(resolved.status, NoteStatus::Resolved);

    // The person's stream heard each step the agent took.
    let mut statuses = Vec::new();
    while statuses.last() != Some(&NoteStatus::Resolved) {
        let event = tokio::time::timeout(REPLY_TIMEOUT, events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Event::NoteChanged {
            note: n, status, ..
        } = event
        {
            assert_eq!(n, note.note);
            statuses.push(status);
        }
    }
    assert_eq!(
        statuses,
        [
            NoteStatus::Open,
            NoteStatus::Acknowledged,
            NoteStatus::Answered,
            NoteStatus::Resolved
        ]
    );
    let err = agent.err("note_ack", json!({ "note": "n99" })).await;
    assert!(err.starts_with("unknown_note: "), "{err}");

    let page = person.snapshot(&Tab(tab.0.clone())).await.unwrap();
    let r#ref = ref_of(&page.content.text, r#"button "Add one""#);
    let picked = person
        .notes()
        .pick_for_note(&note.note, &Tab(tab.0.clone()), &r#ref, page.revision)
        .await
        .unwrap();
    let reply = person
        .notes()
        .reply_note_on(
            &note.note,
            resolved.request_revision.unwrap(),
            "also give it more padding",
            Some(picked.pick),
        )
        .await
        .unwrap();
    let listed = agent.ok("notes", json!({})).await;
    assert!(listed.contains("picked element (ref "), "{listed}");
    for args in [
        json!({ "note": note.note, "image": "picked" }),
        json!({ "note": note.note, "image": "picked", "round": 2 }),
    ] {
        let (err, shot) = agent.tool("note_image", args).await;
        assert!(!err && png_size(&shot).0 > 0, "{shot:?}");
    }
    let err = agent
        .err(
            "note_image",
            json!({ "note": note.note, "image": "picked", "round": 1 }),
        )
        .await;
    assert!(err.starts_with("note_state: "), "{err}");
    let (current, history) = listed.split_once("earlier rounds (oldest first):").unwrap();
    assert!(current.contains("round: 2"), "{listed}");
    assert!(current.contains("request_revision: 3"), "{listed}");
    assert!(
        current.contains("the person wrote: also give it more padding"),
        "{listed}"
    );
    assert!(
        history.contains("round 1 (resolved), request_revision: 2"),
        "{listed}"
    );
    assert!(
        history.contains("the person wrote: make this button bigger"),
        "{listed}"
    );
    assert!(history.contains("made it bigger"), "{listed}");

    let (err, archived) = agent
        .tool(
            "note_image",
            json!({ "note": note.note, "image": "answer", "round": 1 }),
        )
        .await;
    assert!(!err, "{archived:?}");
    assert_eq!(archived, capture);
    let (err, same_pin) = agent
        .tool(
            "note_image",
            json!({ "note": note.note, "image": "pinned" }),
        )
        .await;
    assert!(!err, "{same_pin:?}");
    assert_eq!(same_pin, pinned);
    let err = agent
        .err(
            "note_image",
            json!({ "note": note.note, "image": "answer" }),
        )
        .await;
    assert!(err.starts_with("note_state: "), "{err}");
    for (image, round) in [("pinned", 1), ("answer", 0)] {
        let err = agent
            .err(
                "note_image",
                json!({ "note": note.note, "image": image, "round": round }),
            )
            .await;
        assert!(err.starts_with("bad_request: "), "{err}");
    }

    let revision = reply.request_revision.unwrap();
    agent
        .ok(
            "note_ack",
            json!({ "note": note.note, "request_revision": revision }),
        )
        .await;
    agent
        .ok(
            "note_answer",
            json!({ "note": note.note, "request_revision": revision, "text": "added padding" }),
        )
        .await;
    person.notes().reopen_note(&note.note).await.unwrap();
    let listed = agent.ok("notes", json!({})).await;
    let (current, history) = listed.split_once("earlier rounds (oldest first):").unwrap();
    assert!(current.contains("round: 3"), "{listed}");
    assert!(current.contains("answer from round 2"), "{listed}");
    let (first, second) = history.split_once("round 2 (answered)").unwrap();
    assert!(first.contains("made it bigger"), "{listed}");
    assert!(second.contains("added padding"), "{listed}");

    let draft = person
        .notes()
        .follow_up_note(&note.note, "try this on narrow screens")
        .await
        .unwrap();
    let listed = agent.ok("notes", json!({})).await;
    assert!(!listed.contains("try this on narrow screens"), "{listed}");
    person.notes().send_notes().await.unwrap();
    let listed = agent.ok("notes", json!({})).await;
    let (_, follow_up) = listed
        .split_once(&format!("note {} (open)", draft.note))
        .unwrap();
    assert!(
        follow_up.contains(&format!("linked_to: {}", note.note)),
        "{listed}"
    );
    assert!(
        follow_up.contains("the person wrote: try this on narrow screens"),
        "{listed}"
    );
}

/// #358: one request about three elements reads as one, and one answer covers
/// the members it names. A member that changed or whose capture fails stays
/// open to a second try, which leaves the others' answers alone.
#[tokio::test]
async fn a_group_of_notes_is_read_once_and_answered_in_parts() {
    use clast_browser_sdk::{Client, NoteImage, NoteStatus};
    let (browser, base) = (browser().await, fixtures().await);
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &grant.host_token).await.unwrap();
    let mut agent = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;

    let url = format!("{base}/note-group.html");
    let tab = person.open_tab(Some(&url)).await.unwrap();
    let snap = person.snapshot(&tab).await.unwrap();
    let at = |name: &str| ref_of(&snap.content.text, &format!("button \"{name}\""));
    let words = "Give these the same height";
    let save = person
        .notes()
        .create_note(&tab, &at("Save"), snap.revision, words, true)
        .await
        .unwrap()
        .note;
    let mut ids = vec![save.clone()];
    for name in ["Archive", "Delete"] {
        let note = person
            .notes()
            .create_grouped_note(&save, &tab, &at(name), snap.revision, words, true)
            .await
            .unwrap();
        assert_eq!(note.group.as_ref(), Some(&save));
        ids.push(note.note);
    }
    let [save, archive, delete] = <[String; 3]>::try_from(ids).unwrap();
    person.notes().send_notes().await.unwrap();
    let private = person
        .notes()
        .create_note(&tab, &at("Archive"), snap.revision, "Rename it", false)
        .await
        .unwrap();
    // The person's draft is no note at all to an agent, by its id either.
    let mut other = Client::connect(&socket, &grant.token).await.unwrap();
    let seen = other.notes().list_notes(true).await.unwrap();
    assert!(seen.iter().all(|n| n.note != private.note), "{seen:?}");
    let hidden = json!([{ "note": private.note, "request_revision": 1 }]);
    let err = agent.err("note_ack", json!({ "notes": hidden })).await;
    assert!(err.contains("unknown_note: "), "{err}");
    let alone = agent.ok("notes", json!({ "note": private.note })).await;
    assert_eq!(alone, format!("no note {}", private.note));

    let listed = agent.ok("notes", json!({})).await;
    assert_eq!(listed.matches(words).count(), 1, "{listed}");
    assert!(
        listed.contains(&format!("group {save}: 3 notes")),
        "{listed}"
    );
    assert!(!listed.contains("Rename it"), "{listed}");
    for (id, name) in [(&save, "Save"), (&archive, "Archive"), (&delete, "Delete")] {
        let element = format!("{id}: - button \"{name}\"");
        assert!(listed.contains(&element), "{listed}");
        assert!(
            listed.contains(&format!("{id} (open) request_revision 2")),
            "{listed}"
        );
    }

    // The person changes one before the agent takes them on.
    person
        .notes()
        .edit_note(&archive, 2, "Also make this one grey")
        .await
        .unwrap();
    let at_two = json!([
        { "note": save, "request_revision": 2 },
        { "note": archive, "request_revision": 2 },
        { "note": delete, "request_revision": 2 },
    ]);
    let taken = agent.ok("note_ack", json!({ "notes": at_two })).await;
    assert!(
        taken.starts_with(&format!(
            "acknowledged {save}, {delete}\n{archive} not acknowledged: note_state: "
        )),
        "{taken}"
    );
    let listed = agent.ok("notes", json!({})).await;
    assert_eq!(listed.matches(words).count(), 1, "{listed}");
    let own = format!("for {archive} the person wrote instead: Also make this one grey");
    assert!(listed.contains(&own), "{listed}");
    agent
        .ok(
            "note_ack",
            json!({ "notes": [{ "note": archive, "request_revision": 3 }] }),
        )
        .await;

    let press = async |person: &mut Client, name: &str| {
        let snap = person.snapshot(&tab).await.unwrap();
        let button = ref_of(&snap.content.text, &format!("button \"{name}\""));
        person.click(&tab, &button).await.unwrap();
    };
    press(&mut person, "Fix heights").await;
    press(&mut person, "Collapse it").await;
    // Named twice, it is answered once.
    let one = json!({ "note": delete, "request_revision": 2 });
    let one = json!([one, one]);
    let text = "All are 44 px high now";
    let answered = agent
        .ok("note_answer", json!({ "notes": one, "text": text }))
        .await;
    assert_eq!(answered, format!("answered {delete}, {delete}"));
    let rest = json!([
        { "note": save, "request_revision": 2 },
        { "note": archive, "request_revision": 3 },
        { "note": delete, "request_revision": 2 },
    ]);
    let partly = agent
        .ok("note_answer", json!({ "notes": rest, "text": text }))
        .await;
    assert!(
        partly.starts_with(&format!(
            "answered {save}, {delete}\n{archive} not answered: "
        )),
        "{partly}"
    );
    let before = person.notes().list_notes(true).await.unwrap();
    let status = |id: &str| before.iter().find(|n| n.note == id).unwrap().status;
    assert_eq!(status(&archive), NoteStatus::Acknowledged);
    assert_eq!(status(&save), NoteStatus::Answered);

    let mut kept = Vec::new();
    for id in [&save, &delete] {
        let shot = person.notes().note_image(id, NoteImage::Answer).await;
        kept.push((id, shot.unwrap().png));
    }

    press(&mut person, "Expand it").await;
    // Something to tell a second capture of the answered ones by.
    person.reload(&tab).await.unwrap();
    let all = agent
        .ok("note_answer", json!({ "notes": rest, "text": text }))
        .await;
    assert_eq!(all, format!("answered {save}, {archive}, {delete}"));
    let after = person.notes().list_notes(true).await.unwrap();
    assert_eq!(after.len(), 4, "the draft is still there: {after:?}");
    for note in &after {
        if note.note == private.note {
            assert_eq!(
                (note.status, &note.text),
                (NoteStatus::Draft, &private.text)
            );
            assert_eq!(note.group, None);
            continue;
        }
        assert_eq!(
            note.status,
            NoteStatus::Answered,
            "the reviewer resolves it"
        );
        assert!(note.history.is_empty(), "{note:?}");
        let answer = note.answer.as_ref().unwrap();
        assert!(answer.screenshot && !answer.element_missing, "{answer:?}");
        for image in [NoteImage::Pinned, NoteImage::Answer] {
            let shot = person.notes().note_image(&note.note, image).await.unwrap();
            assert!(!shot.png.is_empty());
        }
        if note.note != archive {
            let earlier = before.iter().find(|n| n.note == note.note).unwrap();
            assert_eq!(note, earlier, "an answered member keeps its answer");
        }
    }
    for (id, png) in kept {
        let shot = person.notes().note_image(id, NoteImage::Answer).await;
        assert!(shot.unwrap().png == png, "{id} was captured again");
    }

    let listed = agent.ok("notes", json!({})).await;
    assert_eq!(listed.matches(text).count(), 1, "{listed}");
    let request = person
        .notes()
        .reply_note(&delete, 2, "Still too low")
        .await
        .unwrap();
    assert_eq!(request.group.as_ref(), Some(&save));
    let listed = agent.ok("notes", json!({})).await;
    assert!(listed.contains("; earlier rounds: 1"), "{listed}");
    // Also where it is the only one of its group.
    let notes = other.notes().list_notes(false).await.unwrap();
    let waiting = clast_browser_mcp::waiting_notes(&notes, &tab.0).unwrap();
    assert!(
        waiting.contains(&format!("group {save}: 1 note on")),
        "{waiting}"
    );
    assert!(waiting.contains("; earlier rounds: 1"), "{waiting}");
    assert!(!waiting.contains(words), "{waiting}");
    // Nor does a reopened one show the answer that was not good enough.
    person.notes().reopen_note(&save).await.unwrap();
    person.notes().resolve_note(&archive).await.unwrap();
    let notes = other.notes().list_notes(false).await.unwrap();
    let waiting = clast_browser_mcp::waiting_notes(&notes, &tab.0).unwrap();
    assert!(waiting.contains(&format!("{save} (open)")), "{waiting}");
    assert!(!waiting.contains(text), "{waiting}");
    let alone = agent.ok("notes", json!({ "note": delete })).await;
    assert!(alone.contains("earlier rounds (oldest first)"), "{alone}");
    assert!(
        alone.contains(words) && !alone.contains(&archive),
        "{alone}"
    );

    for (args, why) in [
        (json!({ "text": "x" }), "give note or notes"),
        (
            json!({ "note": save, "notes": rest, "text": "x" }),
            "give note or notes",
        ),
        (
            json!({ "notes": [], "text": "x" }),
            "argument notes must be",
        ),
        (
            json!({ "notes": [{ "note": save }], "text": "x" }),
            "argument notes must be",
        ),
    ] {
        let err = agent.err("note_answer", args).await;
        assert!(err.contains(why), "{err}");
    }
    let old = json!([{ "note": save, "request_revision": 1 }]);
    let err = agent
        .err("note_answer", json!({ "notes": old, "text": "x" }))
        .await;
    assert!(
        err.starts_with(&format!("{save} not answered: note_state: ")),
        "{err}"
    );
}

/// A capture that loads the page again says so, whichever note of the call it
/// was for.
#[tokio::test]
async fn an_answer_for_several_notes_tells_of_a_reload() {
    use clast_browser_sdk::Client;
    let (browser, base) = (browser_with(Some(1)).await, fixtures().await);
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let mut person = Client::connect(&socket, &grant.host_token).await.unwrap();
    let mut agent = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let url = format!("{base}/note-group.html");
    let tab = person.open_tab(Some(&url)).await.unwrap();
    let snap = person.snapshot(&tab).await.unwrap();
    for name in ["Save", "Delete"] {
        let button = ref_of(&snap.content.text, &format!("button \"{name}\""));
        person
            .notes()
            .create_note(&tab, &button, snap.revision, "Higher", false)
            .await
            .unwrap();
    }
    let sent = person.notes().send_notes().await.unwrap();
    let both: Vec<_> = (sent.iter())
        .map(|n| json!({ "note": n.note, "request_revision": n.request_revision }))
        .collect();
    agent.ok("note_ack", json!({ "notes": both })).await;
    person.open_tab(Some(&url)).await.unwrap();
    assert_eq!(person.usage().await.unwrap().unloaded_tabs, 1);
    let answered = agent
        .ok("note_answer", json!({ "notes": both, "text": "Done" }))
        .await;
    assert!(answered.contains("was loaded again at"), "{answered}");
}

#[tokio::test]
async fn note_tools_require_acknowledgement_of_the_current_request() {
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(
        DrivingEngine(Default::default()),
        state.path().join("files"),
    );
    tokio::spawn(service.serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &grant.token).await.unwrap();
    let mut agent = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let revision = person.tab_info(&tab).await.unwrap().revision;
    let note = person
        .notes()
        .create_note(&tab, "e1", revision, "make it blue", false)
        .await
        .unwrap();
    person.notes().send_notes().await.unwrap();

    let listed = agent.ok("notes", json!({})).await;
    assert!(listed.contains("request_revision: 2"), "{listed}");
    person
        .notes()
        .edit_note(&note.note, 2, "make it green")
        .await
        .unwrap();

    for (tool, args) in [
        ("note_ack", json!({ "note": note.note })),
        (
            "note_ack",
            json!({ "note": note.note, "request_revision": 2 }),
        ),
        (
            "note_answer",
            json!({ "note": note.note, "request_revision": 2, "text": "made it blue" }),
        ),
        (
            "note_answer",
            json!({ "note": note.note, "request_revision": 3, "text": "made it green" }),
        ),
    ] {
        let err = agent.err(tool, args).await;
        assert!(err.starts_with("note_state: "), "{err}");
        assert!(err.contains("request_revision"), "{err}");
    }

    let listed = agent.ok("notes", json!({})).await;
    assert!(listed.contains("request_revision: 3"), "{listed}");
    assert!(
        listed.contains("the person wrote: make it green"),
        "{listed}"
    );
    let acked = agent
        .ok(
            "note_ack",
            json!({ "note": note.note, "request_revision": 3 }),
        )
        .await;
    assert!(acked.contains("(acknowledged)"), "{acked}");
    let answered = agent
        .ok(
            "note_answer",
            json!({ "note": note.note, "request_revision": 3, "text": "made it green" }),
        )
        .await;
    assert!(answered.contains("(answered)"), "{answered}");
}

#[tokio::test]
async fn linked_notes_on_one_element_share_an_answer_without_waking_the_agent_again() {
    use clast_browser_sdk::{Client, NoteStatus};

    let (browser, base) = (browser().await, fixtures().await);
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &grant.host_token).await.unwrap();
    let mut agent = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let tab = person
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    agent.ok("claim", json!({ "tab": tab.0 })).await;
    let page = person.snapshot(&tab).await.unwrap();
    let button = ref_of(&page.content.text, r#"button "Add one""#);
    for words in ["Make it taller", "Make it wider", "Make it red"] {
        person
            .notes()
            .create_note(&tab, &button, page.revision, words, false)
            .await
            .unwrap();
    }
    let sent = person.notes().send_tab_notes(&tab).await.unwrap();
    let [first, second, third] = sent.as_slice() else {
        panic!("{sent:?}")
    };
    for note in &sent {
        let changed = agent.recv("original note change").await;
        assert_eq!(changed["method"], "notifications/clast/note_changed");
        assert_eq!(changed["params"]["note"], note.note);
        assert_eq!(
            agent.recv("original note wake").await["method"],
            "notifications/claude/channel"
        );
    }

    person
        .notes()
        .link_notes(&[second.note.clone(), first.note.clone()])
        .await
        .unwrap();
    let changed = agent.recv("linked note change").await;
    assert_eq!(changed["method"], "notifications/clast/note_group_changed");
    assert_eq!(changed["params"], json!({ "tab": tab.0 }));
    let more = tokio::time::timeout(Duration::from_millis(250), agent.lines.next_line()).await;
    assert!(
        more.is_err(),
        "linking already delivered notes must stay quiet: {more:?}"
    );
    agent.ok("release", json!({ "tab": tab.0 })).await;

    let private = person
        .notes()
        .create_note(&tab, &button, page.revision, "Private draft", false)
        .await
        .unwrap();
    person
        .notes()
        .edit_note(&second.note, 2, "Make it wider too")
        .await
        .unwrap();
    agent
        .ok(
            "note_ack",
            json!({ "note": first.note, "request_revision": 2 }),
        )
        .await;
    let text = "Both dimensions changed";
    let partly = agent
        .ok(
            "note_answer",
            json!({ "text": text, "notes": [
                { "note": first.note, "request_revision": 2 },
                { "note": second.note, "request_revision": 2 },
                { "note": private.note, "request_revision": 1 },
            ]}),
        )
        .await;
    assert!(
        partly.starts_with(&format!("answered {}\n", first.note)),
        "{partly}"
    );
    assert!(
        partly.contains(&format!("{} not answered: note_state:", second.note)),
        "{partly}"
    );
    assert!(
        partly.contains(&format!("{} not answered: unknown_note:", private.note)),
        "{partly}"
    );
    let notes = person.notes().list_notes(false).await.unwrap();
    assert_eq!(notes[1].status, NoteStatus::Open);
    assert_eq!(notes[2].status, NoteStatus::Open);

    agent
        .ok(
            "note_ack",
            json!({ "note": second.note, "request_revision": 3 }),
        )
        .await;
    let both = json!({ "text": text, "notes": [
        { "note": first.note, "request_revision": 2 },
        { "note": second.note, "request_revision": 3 },
    ]});
    let expected = format!("answered {}, {}", first.note, second.note);
    assert_eq!(agent.ok("note_answer", both.clone()).await, expected);
    let answered = person.notes().list_notes(false).await.unwrap();
    assert_eq!(agent.ok("note_answer", both).await, expected);
    assert_eq!(person.notes().list_notes(false).await.unwrap(), answered);
    assert_eq!(answered[2].note, third.note);
    assert_eq!(answered[2].status, NoteStatus::Open);
    assert_eq!(answered[2].group, None);
    let listed = agent.ok("notes", json!({})).await;
    assert!(
        listed.contains(&format!("group {}: 2 notes", first.note)),
        "{listed}"
    );
    for (note, words) in [(first, "Make it taller"), (second, "Make it wider too")] {
        assert!(
            listed.contains(&format!("for {} the person wrote: {words}", note.note)),
            "{listed}"
        );
    }
    assert_eq!(listed.matches(text).count(), 1, "{listed}");
    assert!(
        !listed.contains("Private draft") && !listed.contains("png_base64"),
        "{listed}"
    );
}

// #823: a claimed tab's notes reach the agent without polling.
#[tokio::test]
async fn a_claimed_tab_forwards_its_notes_to_the_claimant() {
    use clast_browser_sdk::Client;
    let (browser, base) = (browser().await, fixtures().await);
    let owner = std::fs::read_to_string(browser.state.path().join("owner-token")).unwrap();
    let socket = browser.state.path().join("browser.sock");
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &grant.token).await.unwrap();
    let start = || {
        Mcp::start_with(|cmd| {
            cmd.env_clear()
                .env("CLAST_BROWSER_SOCKET", &socket)
                .env("CLAST_BROWSER_TOKEN", &grant.token);
        })
    };
    let (mut agent, mut other) = (start().await, start().await);

    let url = format!("{base}/counter.html");
    let (claimed, unclaimed) = (
        person.open_tab(Some(&url)).await.unwrap(),
        person.open_tab(Some(&url)).await.unwrap(),
    );
    // The service's alias for the tab claims the tab events name.
    let said = agent
        .ok("claim", json!({ "tab": format!("{}@0", claimed.0) }))
        .await;
    assert!(
        said.starts_with(&format!("claimed the notes of tab {}:", claimed.0)),
        "{said}"
    );
    let refused = other.err("claim", json!({ "tab": claimed.0 })).await;
    assert!(refused.starts_with("claimed: "), "{refused}");
    assert!(
        refused.contains("test (pid "),
        "names the holder: {refused}"
    );

    // A cancelled call replaces the agent's request connection; the claim
    // lives on its own and stays.
    let slow = agent
        .request(
            "tools/call",
            json!({ "name": "navigate", "arguments": { "tab": unclaimed.0, "url": format!("{base}/slow") } }),
        )
        .await;
    agent
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": slow },
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let refused = other.err("claim", json!({ "tab": claimed.0 })).await;
    assert!(refused.starts_with("claimed: "), "{refused}");

    // A note on each tab; only the claimed one reaches the agent.
    let mut pin = async |tab| {
        let snap = person.snapshot(tab).await.unwrap();
        let button = ref_of(&snap.content.text, r#"button "Add one""#);
        person
            .notes()
            .create_note(tab, &button, snap.revision, "bigger", false)
            .await
            .unwrap()
    };
    let mine = pin(&claimed).await;
    pin(&unclaimed).await;
    person.notes().send_notes().await.unwrap();
    let line = tokio::time::timeout(Duration::from_secs(1), agent.lines.next_line())
        .await
        .expect("a notification within 1 s")
        .unwrap()
        .unwrap();
    let message: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        message,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/clast/note_changed",
            "params": { "note": mine.note, "tab": claimed.0, "status": "open", "request_revision": 2 },
        })
    );
    // Then the Claude Code channel event that starts the agent's turn.
    let wake: Value =
        serde_json::from_str(&agent.lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(wake["method"], "notifications/claude/channel", "{wake}");
    assert_eq!(
        wake["params"]["meta"],
        json!({ "note": mine.note, "tab": claimed.0, "status": "open", "request_revision": "2" })
    );
    assert!(
        wake["params"]["content"]
            .as_str()
            .is_some_and(|c| c.contains(&mine.note) && c.contains("notes")),
        "{wake}"
    );
    person
        .notes()
        .edit_note(&mine.note, 2, "make it wider")
        .await
        .unwrap();
    let changed = agent.recv("note edit").await;
    assert_eq!(changed["method"], "notifications/clast/note_changed");
    assert_eq!(
        changed["params"],
        json!({ "note": mine.note, "tab": claimed.0, "status": "open", "request_revision": 3 })
    );
    let wake = agent.recv("note edit wake").await;
    assert_eq!(wake["method"], "notifications/claude/channel");
    assert_eq!(wake["params"]["meta"]["request_revision"], "3");
    person
        .notes()
        .edit_note(&mine.note, 3, "make it wider")
        .await
        .unwrap();

    // The agent's own acknowledgement is forwarded but wakes nobody.
    // Its reply and the notification may come in either order.
    let ack = agent
        .request(
            "tools/call",
            json!({ "name": "note_ack", "arguments": { "note": mine.note, "request_revision": 3 } }),
        )
        .await;
    let (mut replied, mut forwarded) = (false, false);
    while !(replied && forwarded) {
        let message = agent.recv("note_ack and its notification").await;
        if message["id"] == ack {
            assert_ne!(message["result"]["isError"], true, "{message}");
            replied = true;
        } else {
            assert_eq!(
                message["method"], "notifications/clast/note_changed",
                "{message}"
            );
            assert_eq!(message["params"]["status"], "acknowledged", "{message}");
            assert_eq!(message["params"]["request_revision"], 3, "{message}");
            forwarded = true;
        }
    }
    let more = tokio::time::timeout(Duration::from_millis(500), agent.lines.next_line()).await;
    assert!(
        more.is_err(),
        "the unclaimed tab's note stays quiet: {more:?}"
    );

    // After release, the other agent may claim it.
    agent.ok("release", json!({ "tab": claimed.0 })).await;
    other.ok("claim", json!({ "tab": claimed.0 })).await;
    let refused = agent.err("claim", json!({ "tab": claimed.0 })).await;
    assert!(refused.starts_with("claimed: "), "{refused}");

    // Closing the tab ends the claim, and the claimant hears it.
    person.close_tab(&claimed).await.unwrap();
    let line = tokio::time::timeout(Duration::from_secs(1), other.lines.next_line())
        .await
        .expect("a notification within 1 s")
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/clast/notes_missed",
            "params": { "tabs": [claimed.0], "claims_lost": true },
        })
    );
    let wake: Value =
        serde_json::from_str(&other.lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(wake["method"], "notifications/claude/channel", "{wake}");
    assert_eq!(
        wake["params"]["meta"],
        json!({ "tabs": claimed.0, "claims_lost": "true" })
    );
}

#[path = "../../../tests/support/build_daemon.rs"]
mod build;
#[path = "../../../tests/support/processes.rs"]
mod processes;
#[path = "../../../tests/support/service_state.rs"]
mod service_state;

/// #925: with no service running, the first tool call starts
/// `clast-browserd` and succeeds; a call that needs no browser starts no
/// Chromium.
#[tokio::test]
async fn the_first_call_starts_the_service() {
    let daemon = build::build_daemon();
    let state = service_state::StateDir::new("cb925");
    let socket = state.path().join("browser.sock");
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_STATE_DIR", state.path())
            .env("CLAST_BROWSER_ENGINE", "chromium")
            .env("CLAST_BROWSERD", &daemon);
    })
    .await;
    assert!(
        clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
    );
    let tabs = mcp.ok("tabs", json!({})).await;
    assert_eq!(tabs, "no open tabs");
    assert!(
        clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_ok()
    );
    drop(mcp);
    // Its session keeps the service running; stop it for the next test.
    processes::stop_services(state.path());
}

/// #841: a file that the start cannot write is named, and the connection to
/// the service that ended is not kept for the next call.
#[cfg(unix)]
#[tokio::test]
async fn a_claim_that_cannot_start_the_service_drops_the_dead_connection() {
    use std::os::unix::fs::PermissionsExt;
    let daemon = build::build_daemon();
    let state = service_state::StateDir::new("cb841");
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_STATE_DIR", state.path())
            .env("CLAST_BROWSER_ENGINE", "chromium")
            .env("CLAST_BROWSERD", &daemon);
    })
    .await;
    mcp.ok("tabs", json!({})).await;
    processes::stop_services(state.path());
    // Until it has exited it can still answer.
    let socket = state.path().join("browser.sock");
    let deadline = Instant::now() + Duration::from_secs(20);
    while clast_browser_sdk::socket_locked(&socket) {
        assert!(Instant::now() < deadline, "the service did not exit");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let log = state.path().join("service.log");
    let mode = |mode| std::fs::set_permissions(&log, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o400);
    let refused = mcp.err("claim_shared_tab", json!({ "code": "any" })).await;
    let named = format!("file: {}: ", log.display());
    assert!(refused.starts_with(&named), "{refused}");
    mode(0o600);

    // The new service does not know the old one's token, and says so.
    let next = mcp.err("tabs", json!({})).await;
    assert!(next.starts_with("unauthorized: "), "{next}");
    mcp.ok("tabs", json!({})).await;
    drop(mcp);
    processes::stop_services(state.path());
}

/// Records a two-step workflow through `mcp` on its tab t1 and saves it as
/// `smoke`; returns where the file is.
async fn save_smoke(fixture: &mut PairingFixture, mcp: &mut Mcp) -> String {
    mcp.ok("open", json!({})).await;
    let out = mcp
        .ok(
            "workflow",
            json!({ "tab": "t1", "steps": [
                { "step": "navigate", "url": "https://fixture.test/shop" },
                { "step": "assert", "text": "Fake" },
            ] }),
        )
        .await;
    assert!(out.starts_with("all 2 steps passed"), "{out}");
    fixture.service.flush_journal().await;
    let session = fixture
        .owner
        .browser()
        .list_sessions()
        .await
        .unwrap()
        .remove(0)
        .id;
    let (events, _) = fixture
        .owner
        .automation()
        .journal_show(&session, None)
        .await
        .unwrap();
    let id = &events.last().unwrap().id;
    let saved = fixture
        .owner
        .automation()
        .journal_save(&session, id, id, "smoke", false)
        .await
        .unwrap();

    saved.path
}

/// #42: an agent replays a saved workflow through `run_saved` and reads the
/// receipt; a failed step comes back with the snapshot taken then.
#[tokio::test]
async fn run_saved_replays_a_workflow_and_returns_the_failing_snapshot() {
    let journaling =
        clast_browser_sdk::settings::File::parse("[journal]\nfull_urls = 'on'\n").unwrap();
    let mut fixture =
        PairingFixture::start_with(clast_browser_sdk::settings::from_file(&journaling)).await;
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let path = save_smoke(&mut fixture, &mut mcp).await;

    let out = mcp
        .ok("run_saved", json!({ "name": "smoke", "tab": "t1" }))
        .await;
    assert!(
        out.starts_with("all 2 steps passed\ntab t1 at https://fixture.test/shop"),
        "{out}"
    );

    let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["steps"][1]["text"] = json!("Absent");
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    let out = mcp
        .ok("run_saved", json!({ "name": "smoke", "tab": "t1" }))
        .await;
    assert!(
        out.starts_with("step 2 of 2 failed (1 before it passed)\nassertion_failed: "),
        "{out}"
    );
    assert!(
        out.contains("snapshot at https://fixture.test/shop:")
            && out.contains("<<<untrusted-page-content")
            && out.contains("Fake button"),
        "{out}"
    );

    let err = mcp.err("run_saved", json!({ "name": "absent" })).await;
    assert_eq!(err, "bad_request: no saved workflow named absent");
}

/// #42: a server given a workspace token may only join, so the protocol's
/// refusal is the tool's error.
#[tokio::test]
async fn run_saved_is_refused_for_a_workspace_token() {
    let mut fixture = PairingFixture::start().await;
    let grant = fixture.owner.create_workspace().await.unwrap();
    let socket = fixture.socket.clone();
    let mut mcp = Mcp::start_with(|cmd| {
        cmd.env_clear()
            .env("CLAST_BROWSER_SOCKET", &socket)
            .env("CLAST_BROWSER_TOKEN", &grant.token);
    })
    .await;
    let err = mcp.err("run_saved", json!({ "name": "smoke" })).await;
    assert_eq!(
        err,
        "forbidden: only the owner token replays saved workflows"
    );
}

/// An agent the person let join through pairing may only join: its replay
/// gets the protocol's refusal even though the owner token is on disk.
#[tokio::test]
async fn run_saved_is_refused_for_a_paired_agent() {
    let mut fixture = PairingFixture::start().await;
    let mut focused = fixture.hosted(Some("Focused")).await;
    focused.requests.browser().focused().await.unwrap();
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let open = start_tool(&mut mcp, "open").await;
    let request = focused.request().await;
    focused
        .requests
        .browser()
        .answer_join(request, true)
        .await
        .unwrap();
    let call = focused.next_open().await;
    focused
        .sender
        .reply(call, 1, Ok(HostResult::Done))
        .await
        .unwrap();
    let reply = mcp.recv("open in the approved workspace").await;
    assert_eq!(reply["id"], open);
    let err = mcp.err("run_saved", json!({ "name": "absent" })).await;
    assert_eq!(
        err,
        "forbidden: only the owner token replays saved workflows"
    );
}

/// Cancelling a call starts a new session object; the replay still knows
/// the workspace this process minted.
#[tokio::test]
async fn run_saved_still_replays_in_its_workspace_after_a_cancelled_call() {
    let (browser, base) = (browser().await, fixtures().await);
    let pages = browser.pages().await;
    let mut mcp = Mcp::start(browser.state.path()).await;
    let first = mcp
        .request(
            "tools/call",
            json!({ "name": "open", "arguments": { "url": format!("{base}/slow") } }),
        )
        .await;
    let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
    while browser.pages().await == pages {
        assert!(std::time::Instant::now() < deadline, "open never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    mcp.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": first },
    }))
    .await;
    let err = mcp.err("run_saved", json!({ "name": "absent" })).await;
    assert_eq!(err, "bad_request: no saved workflow named absent");
}

/// A replay runs on another connection than the workspace's, so an action
/// id could not name its receipt: the tool refuses one and says why.
#[tokio::test]
async fn run_saved_takes_no_action_id() {
    let fixture = PairingFixture::start().await;
    let mut mcp = Mcp::start(fixture.state.path()).await;
    let err = mcp
        .err(
            "run_saved",
            json!({ "name": "smoke", "action": "replay-1" }),
        )
        .await;
    assert!(
        err.starts_with("bad_request: ") && err.contains("action"),
        "{err}"
    );
    assert!(err.contains("receipt"), "{err}");
}

/// The replay opened its own tab, so its reply never carries the identity of
/// the tab the workspace connection last touched.
#[tokio::test]
async fn run_saved_reports_the_identity_of_the_replays_own_tab() {
    let journaling =
        clast_browser_sdk::settings::File::parse("[journal]\nfull_urls = 'on'\n").unwrap();
    let mut fixture =
        PairingFixture::start_with(clast_browser_sdk::settings::from_file(&journaling)).await;
    let mut mcp = Mcp::start(fixture.state.path()).await;
    save_smoke(&mut fixture, &mut mcp).await;
    let incarnation =
        |reply: &Value| reply["result"]["_meta"]["clast.dev/identity"]["incarnation"].clone();
    let first = mcp
        .rpc(
            "tools/call",
            json!({ "name": "snapshot", "arguments": { "tab": "t1" } }),
        )
        .await;
    let replay = mcp
        .rpc(
            "tools/call",
            json!({ "name": "run_saved", "arguments": { "name": "smoke" } }),
        )
        .await;
    assert_ne!(replay["result"]["isError"], true, "{replay}");
    assert!(incarnation(&first).is_string(), "{first}");
    assert_ne!(incarnation(&replay), incarnation(&first), "{replay}");
}

#[test]
fn the_old_name_serves_and_points_to_the_new_one() {
    let state = tempfile::tempdir().unwrap();
    // Closed stdin: the server starts and ends at once.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_clast-browser-mcp"))
        .env_remove("CLAST_BROWSER_TOKEN")
        .env_remove("CLAST_BROWSER_SOCKET")
        .env("CLAST_BROWSER_STATE_DIR", state.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("deprecated; run `clast-browser mcp`"),
        "{stderr}"
    );
}
