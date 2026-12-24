//! #617: request rules from a shell and from MCP, on one private workspace.

use clast_browser_sdk::{ReceiptState, WorkspaceEngine, WorkspaceOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::workflow::Browser;

/// Serves pages titled by their path.
async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 8192]).await;
                let body = "<title>From the server</title>";
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    base
}

#[tokio::test]
async fn the_cli_and_mcp_change_the_same_rules() {
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut browser, base) = (Browser::start_on(private).await, serve().await);
    let tab = browser.client.open_tab(None).await.unwrap();
    let title = async |browser: &mut Browser| {
        browser.client.navigate(&tab, &base).await.unwrap();
        browser.client.tab_info(&tab).await.unwrap().title.text
    };
    let mock = |title: &str| {
        let headers = json!({ "content-type": "text/html" });
        let body = format!("<title>{title}</title>");
        let mock = json!({ "status": 200, "headers": headers, "body": body });
        json!({ "url": base, "action": { "mock": mock } })
    };
    let cli = async |browser: &Browser, args: &[&str], input: Option<&Value>| {
        let args = [&["request-rules", &tab.0], args].concat();
        let out = browser.run(&args, input).await;
        let text = |bytes| String::from_utf8(bytes).unwrap();
        match out.status.success() {
            true => (true, text(out.stdout)),
            false => (false, text(out.stdout) + &text(out.stderr)),
        }
    };
    let mcp = async |browser: &Browser, arguments: Value| {
        let mut arguments = arguments;
        arguments["tab"] = json!(tab.0);
        let said = browser.mcp("request_rules", arguments).await;
        let failed = said["isError"] == true;
        (
            !failed,
            said["content"][0]["text"].as_str().unwrap().to_owned(),
        )
    };

    let from_stdin = mock("From the shell");
    let (done, said) = cli(&browser, &["add", "-"], Some(&from_stdin)).await;
    assert!(done, "{said}");
    let line =
        format!("r1  mock 200  any {base}/  headers: content-type  body: 29 bytes  matched: 0\n");
    assert_eq!(said, format!("added r1\n{line}"));
    assert_eq!(title(&mut browser).await, "From the shell");
    let (done, said) = mcp(&browser, json!({ "add": mock("From MCP") })).await;
    assert!(done && said.starts_with("added r2\nr2  mock 200"), "{said}");
    assert_eq!(title(&mut browser).await, "From MCP");
    let (done, said) = mcp(&browser, json!({ "remove": "r2" })).await;
    assert!(done && !said.contains("r2"), "{said}");
    assert_eq!(title(&mut browser).await, "From the shell");
    let (_, listed) = mcp(&browser, json!({})).await;
    assert_eq!(cli(&browser, &[], None).await, (true, listed.clone()));
    assert!(listed.ends_with("matched: 2\n"), "{listed}");

    // A change leaves a receipt under its action id; a list takes none.
    let shell = |id: &'static str| ["--action", id, "request-rules", &tab.0];
    let rule = mock("Third").to_string();
    let add = [&shell("from-shell")[..], &["add", &rule]].concat();
    assert!(browser.run(&add, None).await.status.success());
    let again = browser.run(&add, None).await;
    let again = String::from_utf8(again.stderr).unwrap();
    assert!(again.contains("DuplicateAction"), "{again}");
    let (done, said) = mcp(&browser, json!({ "remove": "r3", "action": "from-mcp" })).await;
    assert!(
        done && !said.contains("r3") && said.contains("r1"),
        "{said}"
    );
    for id in ["from-shell", "from-mcp"] {
        let receipt = browser.client.automation().receipt(id).await.unwrap();
        assert_eq!(receipt.state, ReceiptState::Done, "{id}");
    }
    assert!(!browser.run(&shell("list"), None).await.status.success());
    let (done, said) = mcp(&browser, json!({ "action": "list" })).await;
    assert!(!done && said.contains("add, remove or clear"), "{said}");

    // Refused without a word of what was sent.
    let secret = "fixture-key-4711";
    for bad in [
        json!({ "url": "*", "action": { "mock": secret } }),
        json!({ "url": "*", "action": { "modify": { "set_headers": { "x": secret } } } }),
    ] {
        for (done, said) in [
            cli(&browser, &["add", &bad.to_string()], None).await,
            mcp(&browser, json!({ "add": bad })).await,
        ] {
            assert!(!done && !said.contains(secret), "{said}");
        }
    }
    let (done, said) = mcp(&browser, json!({ "remove": "r1", "clear": true })).await;
    assert!(!done && said.contains("exclude"), "{said}");

    let (done, said) = cli(&browser, &["clear"], None).await;
    assert!(done, "{said}");
    assert_eq!(said, "no request rules\n");
    assert_eq!(title(&mut browser).await, "From the server");
    browser.stop().await;
}
