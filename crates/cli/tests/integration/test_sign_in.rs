//! #619: a sign-in saved from a shell is restored over MCP, and the reverse.

use clast_browser_sdk::{WorkspaceEngine, WorkspaceOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::workflow::Browser;

const SECRET: &str = "fixture-session-4711";

/// `/login` signs in; the page's title says who is.
async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let (cookie, body) = match request.starts_with("GET /login ") {
                    true => (
                        format!("set-cookie: sid={SECRET}; Path=/; HttpOnly\r\n"),
                        "<script>localStorage.setItem('name', 'Ada')</script>".to_owned(),
                    ),
                    false => (
                        String::new(),
                        format!(
                            "<script>document.title = '{} ' + localStorage.getItem('name')</script>",
                            request.contains(SECRET)
                        ),
                    ),
                };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n{cookie}content-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    origin
}

async fn cli(browser: &Browser, args: &[&str]) -> (bool, String, String) {
    let out = browser.run(args, None).await;
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let said = (out.status.success(), text(out.stdout), text(out.stderr));
    assert!(!format!("{said:?}").contains(SECRET), "{said:?}");
    said
}

async fn mcp(browser: &Browser, arguments: Value) -> (bool, String) {
    let said = browser.mcp("test_sign_in", arguments).await;
    let text = said["content"][0]["text"].as_str().unwrap().to_owned();
    assert!(!text.contains(SECRET), "{text}");
    (said["isError"] != true, text)
}

/// Opens `url` in the workspace's only tab and answers the list with its title.
async fn title(browser: &Browser, url: &str) -> String {
    let (opened, _, said) = cli(browser, &["open", url]).await;
    assert!(opened, "{said}");
    cli(browser, &["tabs"]).await.1
}

#[tokio::test]
async fn a_shell_and_mcp_reuse_each_others_saved_sign_in() {
    let private = || WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut browser, origin) = (Browser::start_on(private()).await, serve().await);
    title(&browser, &format!("{origin}/login")).await;
    let (saved, id, said) = cli(&browser, &["test-sign-in", "save", &origin]).await;
    assert!(saved, "{said}");
    let id = id.trim();
    assert_eq!(id.len(), 32, "only the id is on standard output");
    let holds = format!("{origin}: 1 cookies, 1 localStorage items; deleted in 7 days");
    assert_eq!(said.lines().next(), Some(&*format!("saved {holds}")));

    browser.switch(private()).await;
    let (restored, said) = mcp(&browser, json!({ "restore": id })).await;
    assert_eq!((restored, said), (true, format!("restored {holds}")));
    assert!(title(&browser, &origin).await.contains("true Ada"));
    let (saved, said) = mcp(&browser, json!({ "save": [origin] })).await;
    assert!(saved && said.ends_with(&holds), "{said}");
    let again = said
        .lines()
        .next()
        .unwrap()
        .strip_prefix("saved ")
        .unwrap()
        .to_owned();

    browser.switch(private()).await;
    // The id from standard input stays out of the process list.
    let restore = ["test-sign-in", "restore", "-"];
    let out = browser.run_typed(&restore, &format!("{again}\n")).await;
    let said = String::from_utf8(out.stdout).unwrap();
    assert_eq!(said.trim(), format!("restored {holds}"));
    assert!(title(&browser, &origin).await.contains("true Ada"));

    assert!(cli(&browser, &["test-sign-in", "delete", id]).await.0);
    assert_eq!(
        mcp(&browser, json!({ "delete": again })).await,
        (true, "deleted".to_owned())
    );
    browser.switch(private()).await;
    let (restored, said) = mcp(&browser, json!({ "restore": id })).await;
    assert!(!restored && said.starts_with("unknown_signin"), "{said}");
    assert!(title(&browser, &origin).await.contains("false null"));

    // Refused before anything connects.
    for bad in [json!({}), json!({ "save": [origin], "restore": id })] {
        let (done, said) = mcp(&browser, bad).await;
        assert!(!done && said.contains("one of save, restore or delete"));
    }
    let out = browser.run(&["test-sign-in", "save"], None).await;
    assert_eq!(out.status.code(), Some(2));
    browser.stop().await;
}
