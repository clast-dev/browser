use std::process::{Output, Stdio};
use std::time::Duration;

use clast_browser_sdk::{
    Client, ConsoleLog, Endpoint, Evidence, EvidenceKind, Tab, WorkflowReport, WorkspaceEngine,
    WorkspaceGrant, WorkspaceOptions,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

#[path = "../../../../tests/support/processes.rs"]
pub(crate) mod processes;

pub(crate) struct Browser {
    daemon: Child,
    state: tempfile::TempDir,
    grant: WorkspaceGrant,
    pub(crate) client: Client,
}

impl Browser {
    pub(crate) async fn start() -> Self {
        Self::start_on(WorkspaceOptions::new(WorkspaceEngine::Chromium)).await
    }

    pub(crate) async fn start_private() -> Self {
        let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
        Self::start_on(options.private_test()).await
    }

    pub(crate) async fn start_on(options: WorkspaceOptions) -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let endpoint = Endpoint {
            socket: socket.clone(),
            state_dir: Some(state.path().to_owned()),
            token: None,
            host_token: None,
        };
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
            .arg("serve")
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .args(["--scan-ports", "off"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut owner = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(owner) = endpoint.journal().await {
                    break owner;
                }
                assert!(daemon.try_wait().unwrap().is_none(), "test daemon exited");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("test daemon did not start");
        let grant = owner.create_workspace_on(options).await.unwrap();
        let client = Client::connect(&socket, &grant.token).await.unwrap();
        Self {
            daemon,
            state,
            grant,
            client,
        }
    }

    /// Works in a new workspace from now on.
    pub(crate) async fn switch(&mut self, options: WorkspaceOptions) {
        let endpoint = Endpoint {
            socket: self.state.path().join("browser.sock"),
            state_dir: Some(self.state.path().to_owned()),
            token: None,
            host_token: None,
        };
        let mut owner = endpoint.journal().await.unwrap();
        self.grant = owner.create_workspace_on(options).await.unwrap();
        self.client = (Client::connect(&endpoint.socket, &self.grant.token).await).unwrap();
    }

    pub(crate) async fn stop(mut self) {
        processes::terminate(self.daemon.id().expect("daemon is running"));
        // A slow browser gets 10 s to quit, after 5 s for running downloads.
        let status = tokio::time::timeout(Duration::from_secs(20), self.daemon.wait())
            .await
            .expect("test daemon did not stop")
            .unwrap();
        assert!(cfg!(windows) || status.success(), "{status}");
    }

    pub(crate) fn cli(&self, args: &[&str]) -> Command {
        self.command(&self.grant.token, args)
    }

    /// [`Browser::run`] with `input` as it is.
    pub(crate) async fn run_typed(&self, args: &[&str], input: &str) -> Output {
        run(self.command(&self.grant.token, args), Some(input)).await
    }

    fn command(&self, token: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clast-browser"));
        cmd.args(args)
            .env_clear()
            .env("CLAST_BROWSER_STATE_DIR", self.state.path())
            .env("CLAST_BROWSER_AUTOSTART", "off")
            .env("CLAST_BROWSER_TOKEN", token)
            .kill_on_drop(true);
        cmd
    }

    pub(crate) async fn run(&self, args: &[&str], input: Option<&Value>) -> Output {
        let input = input.map(Value::to_string);
        run(self.command(&self.grant.token, args), input.as_deref()).await
    }

    pub(crate) async fn mcp(&self, name: &str, arguments: Value) -> Value {
        let messages = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "cli-test", "version": "0"}
            }}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}),
        ];
        let mut input = String::new();
        for message in messages {
            input.push_str(&message.to_string());
            input.push('\n');
        }
        let out = run(self.command(&self.grant.token, &["mcp"]), Some(&input)).await;
        stdout(&out)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|reply| reply["id"] == 2)
            .unwrap_or_else(|| panic!("no MCP tool reply: {out:?}"))["result"]
            .clone()
    }

    async fn evidence_matches(&mut self, kind: EvidenceKind, handle: &str) {
        match (
            kind,
            self.client.automation().evidence(handle).await.unwrap(),
        ) {
            (EvidenceKind::Snapshot, Evidence::Snapshot(snapshot)) => {
                assert!(snapshot.content.text.contains("Saved Ada"));
            }
            (EvidenceKind::Screenshot, Evidence::Screenshot(screenshot)) => {
                assert!(screenshot.png.starts_with(b"\x89PNG\r\n\x1a\n"));
            }
            _ => panic!("wrong evidence kind for {handle}"),
        }
    }
}

#[tokio::test]
async fn run_page_script_returns_marked_json_through_cli_and_mcp() {
    let mut browser =
        Browser::start_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test()).await;
    let url = format!("{}/workflow.html", fixtures().await);
    let tab = browser.client.open_tab(Some(&url)).await.unwrap().0;
    let result = browser
        .run(
            &[
                "run-page-script",
                &tab,
                "document.querySelector('#who').value = 'Juniper'",
            ],
            None,
        )
        .await;
    assert!(stdout(&result).contains("<<<untrusted-page-content"));
    assert!(stdout(&result).contains("\"Juniper\""));
    assert!(result.status.success());
    assert!(stdout(&result).starts_with("returned\n"));

    let reply = browser.mcp("run_page_script", json!({
        "tab": tab, "source": "await Promise.resolve([document.querySelector('#who').value, null])"
    })).await;
    assert_ne!(reply["isError"], true, "{reply}");
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("returned\n"));
    assert!(text.contains("<<<untrusted-page-content"));
    assert!(text.contains(r#"["Juniper",null]"#));

    for (source, outcome, text, code) in [
        (
            "throw TypeError('fictional-detail')",
            "threw",
            "TypeError: fictional-detail",
            1,
        ),
        (
            "Promise.reject('fictional-detail')",
            "rejected",
            "fictional-detail",
            1,
        ),
        ("void 0", "undefined", "", 0),
    ] {
        let result = browser.run(&["run-page-script", &tab, source], None).await;
        assert_eq!(result.status.code(), Some(code));
        assert!(!String::from_utf8_lossy(&result.stderr).contains("fictional-detail"));
        let out = std::str::from_utf8(&result.stdout).unwrap();
        assert_eq!(out.lines().next(), Some(outcome));
        assert_eq!(out.lines().nth(2), Some(text));
        assert!(out.contains("<<<untrusted-page-content"));

        let reply = browser
            .mcp(
                "run_page_script",
                json!({
                    "tab": tab, "source": source, "timeout_ms": 1000
                }),
            )
            .await;
        assert_eq!(reply["isError"] == true, code == 1, "{reply}");
        let out = reply["content"][0]["text"].as_str().unwrap();
        assert_eq!(out.lines().next(), Some(outcome));
        assert_eq!(out.lines().nth(2), Some(text));
        assert!(out.contains("<<<untrusted-page-content"));
    }
    browser.stop().await;
}

#[tokio::test]
async fn a_page_script_comes_from_standard_input() {
    let mut browser =
        Browser::start_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test()).await;
    let tab = browser.client.open_tab(None).await.unwrap().0;
    let args = ["run-page-script", &*tab, "-", "--timeout-ms", "3000"];
    let script = async |source: &str| {
        let out = run(browser.cli(&args), Some(source)).await;
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (out.status.code(), text(out.stdout), text(out.stderr))
    };
    let several = "// It's \"quoted\"\nconst sum = [1, 2]\n  .reduce((a, b) => a + b);\n`${sum}`\n";
    let (code, said, _) = script(several).await;
    assert_eq!((code, said.lines().nth(2)), (Some(0), Some("\"3\"")));
    let long = |bytes: usize| format!("{:<bytes$}", "7");
    #[cfg(unix)]
    {
        // One that never ends.
        let zeros = std::fs::File::open("/dev/zero").unwrap();
        let out = browser.cli(&args).stdin(zeros).output();
        let out = tokio::time::timeout(Duration::from_secs(30), out).await;
        assert_eq!(out.unwrap().unwrap().status.code(), Some(1));
    }
    let (code, said, _) = script(&long(32 << 10)).await;
    assert_eq!((code, said.lines().nth(2)), (Some(0), Some("7")));
    let (code, said, error) = script(&long((32 << 10) + 1)).await;
    assert_eq!((code, &*said), (Some(1), ""));
    assert!(error.contains("at most 32 KiB"), "{error}");
    browser.stop().await;
}

#[tokio::test]
async fn page_script_timeout_is_forwarded_by_cli_and_mcp() {
    let mut browser =
        Browser::start_on(WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test()).await;
    let tab = browser.client.open_tab(None).await.unwrap().0;
    let source = "new Promise(resolve => setTimeout(() => resolve(1), 1500))";
    let result = browser
        .run(
            &["run-page-script", &tab, source, "--timeout-ms", "100"],
            None,
        )
        .await;
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("timed out: page script"),
        "{result:?}"
    );
    let reply = browser
        .mcp(
            "run_page_script",
            json!({
                "tab": tab, "source": source, "timeout_ms": 100
            }),
        )
        .await;
    assert_eq!(reply["isError"], true, "{reply}");
    assert!(
        reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("timed out: page script"),
        "{reply}"
    );
    browser.stop().await;
}

async fn run(mut cmd: Command, input: Option<&str>) -> Output {
    tokio::time::timeout(Duration::from_secs(60), async {
        let Some(input) = input else {
            return cmd.output().await.unwrap();
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .await
            .unwrap();
        child.wait_with_output().await.unwrap()
    })
    .await
    .expect("CLI command did not finish")
}

pub(crate) fn stdout(out: &Output) -> &str {
    assert!(out.status.success(), "{out:?}");
    std::str::from_utf8(&out.stdout).unwrap()
}

pub(crate) async fn fixtures() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut request = String::new();
                if stream.read_line(&mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                let body = match request.split_whitespace().nth(1) {
                    Some("/workflow.html") => include_str!("../../../../fixtures/workflow.html"),
                    Some("/cli-console.html") => include_str!("../fixtures/cli-console.html"),
                    Some("/shot.html") => include_str!("../../../../fixtures/shot.html"),
                    Some("/longtask.html") => include_str!("../../../../fixtures/longtask.html"),
                    _ => "",
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    url
}

#[tokio::test]
async fn inline_workflow_file_and_stdin_match_mcp_and_keep_partial_results() {
    let mut browser = Browser::start().await;
    let tab = browser.client.open_tab(None).await.unwrap().0;
    let base = fixtures().await;
    let url = format!("{base}/workflow.html");
    let steps = json!([
        {"step": "navigate", "url": url},
        {"step": "fill", "selector": "#who", "text": "Ada"},
        {"step": "click", "selector": "#save"},
        {"step": "wait", "text": "Saved Ada"},
        {"step": "extract", "selector": "#done"}
    ]);
    let path = browser.state.path().join("steps.json");
    std::fs::write(&path, steps.to_string()).unwrap();

    let mcp = browser
        .mcp("workflow", json!({"tab": tab, "steps": steps}))
        .await;
    let text = mcp["content"][0]["text"].as_str().unwrap();
    assert_ne!(mcp["isError"], true, "{mcp}");
    assert!(
        text.contains("all 5 steps passed") && text.contains("extracted by step 5:"),
        "{text}"
    );
    assert!(text.contains(&url) && text.contains("Saved Ada"), "{text}");
    for (name, kind) in [
        ("snapshot", EvidenceKind::Snapshot),
        ("screenshot", EvidenceKind::Screenshot),
    ] {
        let handle = text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        browser.evidence_matches(kind, handle).await;
    }

    for out in [
        browser
            .run(
                &["workflow", "--file", path.to_str().unwrap(), "--tab", &tab],
                None,
            )
            .await,
        browser
            .run(&["workflow", "-", "--tab", &tab], Some(&steps))
            .await,
    ] {
        let report: WorkflowReport = serde_json::from_str(stdout(&out)).unwrap();
        assert_eq!(report.passed, 5);
        assert!(report.failed.is_none());
        assert_eq!(report.url.as_deref(), Some(url.as_str()));
        assert_eq!(report.extracted[0].step, 5);
        assert!(report.extracted[0].text.text.contains("Saved Ada"));
        assert!(
            report
                .evidence
                .iter()
                .any(|e| e.kind == EvidenceKind::Snapshot)
        );
        assert!(
            report
                .evidence
                .iter()
                .any(|e| e.kind == EvidenceKind::Screenshot)
        );
        for evidence in report.evidence {
            browser
                .evidence_matches(evidence.kind, &evidence.handle)
                .await;
        }
    }

    let mut broken = steps;
    broken[0]["url"] = json!(format!("{base}/cli-console.html"));
    broken[2] = json!({"step": "assert", "text": "Missing"});
    broken[3] = json!({"step": "click", "selector": "#save"});
    let out = browser
        .run(&["workflow", "-", "--tab", &tab], Some(&broken))
        .await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report: WorkflowReport = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report.passed, 2);
    let failed = report.failed.unwrap();
    assert_eq!(failed.step, 3);
    assert_eq!(
        failed.error.code,
        clast_browser_sdk::ErrorCode::AssertionFailed
    );
    assert_eq!(report.not_executed, [4, 5]);

    for malformed in [
        json!([{"step": "click", "selector": "#save"}, {"step": "fill", "selector": "#who"}]),
        json!([{"step": "click", "selector": "#save"}, {"step": "fill", "selector": "#who", "secret": "missing"}]),
    ] {
        let out = browser
            .run(&["workflow", "-", "--tab", &tab], Some(&malformed))
            .await;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
    }
    let check = json!([{"step": "assert", "gone": {"selector": "#done:not([hidden])"}}]);
    stdout(
        &browser
            .run(&["workflow", "-", "--tab", &tab], Some(&check))
            .await,
    );
    let console = browser.run(&["console", "--tab", &tab], None).await;
    assert!(stdout(&console).contains("console info"), "{console:?}");
    assert!(!stdout(&console).contains("Saved Ada"), "{console:?}");
    browser.stop().await;
}

#[tokio::test]
async fn tab_console_orders_filters_and_redacts_messages_for_that_tab() {
    let mut browser = Browser::start().await;
    let tab = browser.client.open_tab(None).await.unwrap();
    let other = browser.client.open_tab(None).await.unwrap();
    let args = ["console", "--tab", &tab.0];
    assert_eq!(
        stdout(&browser.run(&args, None).await).trim(),
        "no console messages"
    );

    let url = format!("{}/cli-console.html", fixtures().await);
    let workflow = json!({
        "steps": [
            {"step":"navigate", "url":url},
            {"step":"fill", "selector":"#who", "secret":"who"},
            {"step":"click", "selector":"#save"},
            {"step":"wait", "visible":{"selector":"#done"}},
            {"step":"extract", "selector":"#done"}
        ],
        "secrets": {"who":"fixture-private-value"}
    });
    let out = browser
        .run(
            &["workflow", "--file", "-", "--tab", &tab.0],
            Some(&workflow),
        )
        .await;
    let report: WorkflowReport = serde_json::from_str(stdout(&out)).unwrap();
    assert!(report.extracted[0].text.text.contains("Saved [secret]"));
    assert_eq!(report.evidence.len(), 1);
    assert_eq!(report.evidence[0].kind, EvidenceKind::Snapshot);
    assert!(!format!("{out:?}").contains("fixture-private-value"));
    let invalid =
        json!({"steps": workflow["steps"], "secrets": {"who": ["fixture-private-value"]}});
    let out = browser
        .run(&["workflow", "-", "--tab", &tab.0], Some(&invalid))
        .await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!format!("{out:?}").contains("fixture-private-value"));

    wait_for_logs(&mut browser.client, &tab).await;
    let out = browser.run(&args, None).await;
    let text = stdout(&out);
    let mut cursor = text;
    for message in [
        "console debug",
        "console info",
        "console warning",
        "console error",
        "console exception",
        "console rejection",
    ] {
        cursor = cursor
            .split_once(message)
            .unwrap_or_else(|| panic!("missing or out of order: {message}: {text}"))
            .1;
    }
    assert!(
        text.contains(r"\u{1b}[2J\u{9b}2J") && !text.contains(['\x1b', '\u{9b}']),
        "{text:?}"
    );
    assert!(text.contains("Saved [secret]") && !text.contains("fixture-private-value"));

    let out = browser
        .run(
            &[
                "console",
                "--tab",
                &tab.0,
                "--min-level",
                "warning",
                "--json",
            ],
            None,
        )
        .await;
    let log: ConsoleLog = serde_json::from_str(stdout(&out)).unwrap();
    assert_eq!(
        log.messages
            .iter()
            .map(|message| message.level)
            .collect::<Vec<_>>(),
        [
            clast_browser_sdk::Level::Warning,
            clast_browser_sdk::Level::Error,
            clast_browser_sdk::Level::Error,
            clast_browser_sdk::Level::Error,
        ]
    );
    let out = browser
        .run(&["console", "--tab", &tab.0, "--json"], None)
        .await;
    let raw = stdout(&out);
    assert!(!raw.contains(['\x1b', '\u{9b}']), "{raw:?}");
    let log: ConsoleLog = serde_json::from_str(raw).unwrap();
    assert!(
        log.messages
            .iter()
            .any(|message| message.text.text.contains("\x1b[2J\u{9b}2J"))
    );
    assert!(!raw.contains("fixture-private-value"));
    assert_eq!(
        stdout(&browser.run(&["console", "--tab", &other.0], None).await).trim(),
        "no console messages"
    );

    browser.stop().await;
}

async fn wait_for_logs(client: &mut Client, tab: &Tab) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let log = client.inspect().console(tab, None).await.unwrap();
            if ["console rejection", "Saved [secret]"].iter().all(|text| {
                log.messages
                    .iter()
                    .any(|message| message.text.text.contains(text))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("console did not receive the rejection and redacted message");
}
