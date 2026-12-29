//! #623: a private test tab goes offline and slow from a shell and from MCP,
//! over the connection that brings it back.

use clast_browser_sdk::{
    Client, ErrorCode, NetworkConditions, NetworkState, ReceiptState, WorkspaceEngine,
    WorkspaceOptions,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::workflow::Browser;

async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0; 8192]).await;
                let answer = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\
                    content-length: 19\r\nconnection: close\r\n\r\n<title>Here</title>";
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    base
}

fn said(reply: &Value) -> (bool, String) {
    let text = reply["content"][0]["text"].as_str().unwrap();
    (reply["isError"] != true, text.to_owned())
}

#[tokio::test]
async fn the_cli_and_mcp_take_a_tab_offline_and_back() {
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut browser, base) = (Browser::start_on(private).await, serve().await);
    let tab = browser.client.open_tab(Some(&base)).await.unwrap();
    let other = browser.client.open_tab(None).await.unwrap();
    let shell = |args: &[&str]| {
        let args = [&["emulate-network", &tab.0], args].concat();
        args.into_iter().map(str::to_owned).collect::<Vec<_>>()
    };
    let cli = async |browser: &Browser, args: &[&str]| {
        let args = shell(args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = browser.run(&args, None).await;
        let text = String::from_utf8(out.stderr).unwrap();
        (out.status.success(), text)
    };
    let mcp = async |browser: &Browser, mut arguments: Value| {
        arguments["tab"] = json!(tab.0);
        said(&browser.mcp("emulate_network", arguments).await)
    };

    let (done, why) = cli(&browser, &["offline"]).await;
    assert!(done, "{why}");
    let gone = browser.client.navigate(&tab, &base).await.unwrap_err();
    assert_eq!(gone.code(), Some(ErrorCode::NavigationFailed), "{gone}");
    browser.client.navigate(&other, &base).await.unwrap();

    // What cannot be is refused, and leaves the tab offline.
    for bad in [&["slow", "--latency-ms", "60001"][..], &["fast"], &["slow"]] {
        let (done, why) = cli(&browser, bad).await;
        assert!(!done && !why.is_empty(), "{bad:?}: {why}");
    }
    for bad in [
        json!({ "state": "slow", "download_kbps": 0 }),
        json!({ "state": "online", "latency_ms": 5 }),
        json!({}),
    ] {
        let (done, why) = mcp(&browser, bad.clone()).await;
        assert!(!done && why.starts_with("bad_request: "), "{bad}: {why}");
    }
    // Also by the service itself, for a client that does not check.
    let zero = NetworkConditions {
        state: NetworkState::Slow,
        download_kbps: Some(0),
        ..Default::default()
    };
    let refused = browser
        .client
        .automation()
        .emulate_network(&tab, zero)
        .await;
    assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::BadRequest));
    assert!(browser.client.navigate(&tab, &base).await.is_err());

    let slow = json!({ "state": "slow", "latency_ms": 400, "action": "slow" });
    assert_eq!(
        mcp(&browser, slow).await,
        (true, format!("tab {} is slow", tab.0))
    );
    let receipt = browser.client.automation().receipt("slow").await.unwrap();
    assert_eq!(receipt.state, ReceiptState::Done);
    let from = std::time::Instant::now();
    browser.client.navigate(&tab, &base).await.unwrap();
    assert!(from.elapsed().as_millis() > 390);
    let (done, why) = cli(&browser, &["online"]).await;
    assert!(done, "{why}");
    browser.client.navigate(&tab, &base).await.unwrap();
}

#[tokio::test]
async fn only_a_private_test_workspace_goes_offline() {
    let (mut browser, base) = (Browser::start().await, serve().await);
    let tab = browser.client.open_tab(None).await.unwrap();
    let client: &mut Client = &mut browser.client;
    let offline = NetworkConditions {
        state: NetworkState::Offline,
        ..Default::default()
    };
    let refused = client.automation().emulate_network(&tab, offline).await;
    assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::Forbidden));
    client.navigate(&tab, &base).await.unwrap();
}
