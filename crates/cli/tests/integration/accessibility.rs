//! #626: a shell and MCP get the same accessibility check of one tab.

use clast_browser_sdk::{AccessibilityReport, WorkspaceEngine, WorkspaceOptions};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::workflow::Browser;

async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0; 4096]).await;
            let body = include_str!("../../../engine-chromium/tests/fixtures/accessibility.html");
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    base
}

#[tokio::test]
async fn the_cli_and_mcp_report_the_same_findings() {
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut browser, base) = (Browser::start_on(private).await, serve().await);
    let tab = browser.client.open_tab(Some(&base)).await.unwrap();
    let cli = async |args: &[&str]| {
        let out = browser
            .run(&[&["accessibility", &tab.0], args].concat(), None)
            .await;
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let text = cli(&[]).await;
    assert!(text.starts_with("complete: 11 problems in "), "{text}");
    assert!(text.contains("\n- document_title: page: "), "{text}");
    let said = browser.mcp("accessibility", json!({ "tab": tab.0 })).await;
    assert_eq!(said["content"][0]["text"], text.trim_end());

    let report: AccessibilityReport = serde_json::from_str(&cli(&["--json"]).await).unwrap();
    assert!(report.complete);
    let map = report
        .findings
        .iter()
        .find(|f| f.rule.name() == "image_alt");
    let r = map.unwrap().r#ref.as_deref().unwrap();
    assert!(
        text.contains(&format!("\n- image_alt: image [ref={r}]: ")),
        "{text}"
    );
    let inspected = browser.run(&["inspect", &tab.0, r], None).await;
    let inspected = String::from_utf8(inspected.stdout).unwrap();
    assert!(inspected.contains("<img id=\"map\""), "{inspected}");
    browser.stop().await;
}
