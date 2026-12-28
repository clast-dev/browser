//! Runs the reporter against a real service, on Chromium: there the owner
//! can click for the person. In a WebKit tab only the person can, in the
//! Mac app's window.
//!
//! ```sh
//! scripts/package-sdk.sh
//! CLAST_BROWSER_STATE_DIR=$(mktemp -d) \
//!   CLAST_BROWSERD=$PWD/target/debug/clast-browser \
//!   cargo test --manifest-path examples/bug-reporter/Cargo.toml
//! ```

use clast_browser_sdk::{
    Client, DriveInput, Endpoint, JoinRole, Tab, WorkspaceEngine, WorkspaceOptions,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The button looks the same under the pointer, so screenshots compare.
const PAGE: &str = "data:text/html,<title>Cart</title><h1>Cart</h1>\
                    <button style='position:fixed;left:20px;top:100px;width:80px;height:40px;\
                    border:0;background:silver'>\
                    Pay</button> \
                    <button onclick=\"document.querySelector('p').innerHTML=\
                    '<button>Pay</button>'\">Split</button><p></p>";

#[tokio::test]
async fn the_badge_survives_a_reload_and_goes_with_the_reporter() {
    // Named here, never a default: the person's own service stays out of it.
    let state_dir = std::env::var_os("CLAST_BROWSER_STATE_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .expect("set CLAST_BROWSER_STATE_DIR to an empty directory");
    let endpoint = Endpoint {
        socket: state_dir.join("browser.sock"),
        state_dir: Some(state_dir),
        token: None,
        host_token: None,
    };
    endpoint.ensure_service().await.unwrap();
    let mut owner = endpoint.for_person().await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let workspace = owner.create_workspace_on(options).await.unwrap();
    let grant = owner
        .browser()
        .issue_grant(&workspace.workspace, "Bug reporter", JoinRole::Feature)
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &workspace.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(PAGE)).await.unwrap();
    let clean = agent.screenshot(&tab).await.unwrap().png;

    let mut reporter = Reporter::start(&endpoint, &grant.token, &tab);
    let hello = reporter.ask("initialize", json!({})).await;
    assert_eq!(hello["serverInfo"]["name"], "bug-reporter");
    let tools = reporter.ask("tools/list", json!({})).await;
    assert_eq!(tools["tools"][0]["name"], "get_bug");
    let waiting = reporter.bug().await;
    assert!(waiting[0]["text"].as_str().unwrap().contains("not picked"));

    // The person takes the tab over, clicks the button and hands it back.
    let click = DriveInput::Click {
        x: 60.0,
        y: 120.0,
        count: 1,
        extend: false,
    };
    owner
        .browser()
        .drive(&workspace.workspace, &tab, click)
        .await
        .unwrap();
    owner
        .browser()
        .drive_end(&workspace.workspace, &tab)
        .await
        .unwrap();
    let marked = screenshot_unlike(&mut agent, &tab, &clean).await;
    assert_reports_pay(&reporter.bug().await);

    // Someone else's pick on the tab is not the reporter's.
    agent.pick_start(&tab).await.unwrap();
    agent.pick_cancel(&tab).await.unwrap();

    agent.reload(&tab).await.unwrap();
    screenshot_like(&mut agent, &tab, &marked).await;
    assert_reports_pay(&reporter.bug().await);

    // A second button like it: the reporter does not guess.
    let button = split_button(&mut agent, &tab).await;
    agent.click(&tab, &button).await.unwrap();
    let unsure = reporter.bug().await;
    let words = unsure[0]["text"].as_str().unwrap();
    assert!(words.contains("Several elements match"), "{words}");
    let split = agent.screenshot(&tab).await.unwrap().png;

    agent.reload(&tab).await.unwrap();
    screenshot_like(&mut agent, &tab, &marked).await;
    reporter.child.kill().await.unwrap();
    screenshot_like(&mut agent, &tab, &clean).await;

    // The split page looked like this too: there was no badge on it.
    let button = split_button(&mut agent, &tab).await;
    agent.click(&tab, &button).await.unwrap();
    screenshot_like(&mut agent, &tab, &split).await;

    // A revoked grant ends the reporter, with its stdin still open.
    let mut revoked = Reporter::start(&endpoint, &grant.token, &tab);
    revoked.bug().await;
    owner
        .browser()
        .revoke_grant(Some(&workspace.workspace), &grant.grant)
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(10), revoked.child.wait());
    assert!(!ended.await.expect("the reporter ends").unwrap().success());
    owner
        .browser()
        .end_session(&workspace.workspace)
        .await
        .unwrap();
}

/// The person's words, the page's text marked as the page's, and a PNG.
fn assert_reports_pay(bug: &[Value]) {
    let words = bug[0]["text"].as_str().unwrap();
    assert_eq!(words, "Bug: Paying twice\nThe element is on the page.");
    let page = bug[1]["text"].as_str().unwrap();
    assert!(page.starts_with("<<<untrusted-page-content"), "{page}");
    assert!(page.contains("button \"Pay\""), "{page}");
    assert!(!page.contains("Split"), "{page}");
    assert_eq!(bug[2]["mimeType"], "image/png");
    // The base64 of a PNG's first bytes.
    assert!(bug[2]["data"].as_str().unwrap().starts_with("iVBORw0KGgo"));
}

async fn screenshot_like(client: &mut Client, tab: &Tab, wanted: &[u8]) {
    screenshot_until(client, tab, |png| png == wanted).await;
}

async fn screenshot_unlike(client: &mut Client, tab: &Tab, unwanted: &[u8]) -> Vec<u8> {
    screenshot_until(client, tab, |png| png != unwanted).await
}

async fn screenshot_until(client: &mut Client, tab: &Tab, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    for _ in 0..50 {
        let png = client.screenshot(tab).await.unwrap().png;
        if done(&png) {
            return png;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the page never looked as expected");
}

async fn split_button(client: &mut Client, tab: &Tab) -> String {
    let snapshot = client.snapshot(tab).await.unwrap().content.text;
    let line = snapshot.lines().find(|l| l.contains("button \"Split\""));
    let line = line.unwrap();
    let (_, rest) = line.split_once("[ref=").unwrap();
    rest.split_once(']').unwrap().0.to_owned()
}

/// The reporter as an agent's MCP client runs it.
struct Reporter {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
}

impl Reporter {
    fn start(endpoint: &Endpoint, token: &str, tab: &Tab) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_bug-reporter"))
            .args([&tab.0, "Paying twice"])
            .env("CLAST_BROWSER_SOCKET", &endpoint.socket)
            .env("CLAST_BROWSER_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
        }
    }

    async fn ask(&mut self, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let line = format!("{request}\n");
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(20), self.stdout.next_line());
        let reply = reply.await.expect("a reply in time").unwrap();
        let reply: Value = serde_json::from_str(&reply.expect("the reporter runs")).unwrap();
        reply["result"].clone()
    }

    async fn bug(&mut self) -> Vec<Value> {
        let call = json!({ "name": "get_bug", "arguments": {} });
        let result = self.ask("tools/call", call).await;
        assert_ne!(result["isError"], true, "{result}");
        result["content"].as_array().unwrap().clone()
    }
}
