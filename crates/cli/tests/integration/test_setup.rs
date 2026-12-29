//! #618: a tab's setup from a shell and from MCP, on one private workspace.

use clast_browser_sdk::{WorkspaceEngine, WorkspaceOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::workflow::Browser;

/// Serves a page titled by the cookie it was asked with, the stored item and
/// a script's marker, as its first script finds them.
async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).to_lowercase();
                let cookie = request.lines().find_map(|l| l.strip_prefix("cookie: "));
                let body = format!(
                    "<script>document.title = ['{}', localStorage.getItem('k'), window.marker]\
                     .join(' ')</script>",
                    cookie.unwrap_or("none")
                );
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
async fn the_cli_and_mcp_set_up_the_same_tab() {
    let private = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let (mut browser, base) = (Browser::start_on(private).await, serve().await);
    let tab = browser.client.open_tab(None).await.unwrap();
    let title = async |browser: &mut Browser| {
        browser.client.navigate(&tab, &base).await.unwrap();
        browser.client.tab_info(&tab).await.unwrap().title.text
    };
    let cli = async |browser: &Browser, args: &[&str], input: Option<&Value>| {
        let args = [&["test-setup", &tab.0], args].concat();
        let out = browser.run(&args, input).await;
        let text = |bytes| String::from_utf8(bytes).unwrap();
        match out.status.success() {
            true => (true, text(out.stdout)),
            false => (false, text(out.stdout) + &text(out.stderr)),
        }
    };
    let mcp = async |browser: &Browser, mut arguments: Value| {
        arguments["tab"] = json!(tab.0);
        let said = browser.mcp("test_setup", arguments).await;
        let text = said["content"][0]["text"].as_str().unwrap().to_owned();
        (said["isError"] != true, text)
    };

    let cookie = json!({ "cookie": { "origin": base, "name": "sid", "value": "c1" } });
    let (done, said) = cli(&browser, &["add", "-"], Some(&cookie)).await;
    assert_eq!(
        (done, &*said),
        (
            true,
            "cookie set in the workspace\nnothing waits for the tab's next page\n"
        )
    );
    let storage = json!({ "local_storage": { "origin": base, "items": { "k": "seed" } } });
    let (done, said) = mcp(&browser, json!({ "add": storage })).await;
    let waits = format!("s1  local_storage  {base}  keys: k\n");
    assert_eq!((done, said), (true, format!("added s1\n{waits}")));
    let script = json!({ "script": { "source": "window.marker = 'ran'" } });
    let (done, said) = cli(&browser, &["add", &script.to_string()], None).await;
    let runs = "s2  script  any origin  source: 21 bytes\n";
    assert_eq!((done, said), (true, format!("added s2\n{waits}{runs}")));

    assert_eq!(title(&mut browser).await, "sid=c1 seed ran");
    let (_, listed) = mcp(&browser, json!({})).await;
    assert_eq!(listed, runs, "the storage is written");
    assert_eq!(cli(&browser, &[], None).await, (true, listed));
    let (done, said) = mcp(&browser, json!({ "remove": "s2" })).await;
    assert!(done && !said.contains("s2"), "{said}");
    assert_eq!(title(&mut browser).await, "sid=c1 seed");

    // A change takes an action id, a list does not.
    let receipt = async |browser: &Browser, id: &str| {
        let out = browser.run(&["receipt", id], None).await;
        String::from_utf8(out.stdout).unwrap()
    };
    let add = script.to_string();
    let args = ["--action", "cli-1", "test-setup", &tab.0, "add", &add];
    assert!(browser.run(&args, None).await.status.success());
    assert!(receipt(&browser, "cli-1").await.contains("cli-1"));
    let (done, said) = mcp(&browser, json!({ "clear": true, "action": "mcp-1" })).await;
    assert!(done, "{said}");
    assert!(receipt(&browser, "mcp-1").await.contains("mcp-1"));
    let (done, said) = mcp(&browser, json!({ "action": "mcp-2" })).await;
    assert!(!done && said.contains("no action id"), "{said}");
    let args = ["--action", "cli-2", "test-setup", &tab.0];
    assert_eq!(browser.run(&args, None).await.status.code(), Some(2));

    // #624: where the tab is, and who may ask it.
    let zone = json!({ "timezone": "Asia/Tokyo" }).to_string();
    let (done, said) = cli(&browser, &["add", &zone], None).await;
    assert_eq!(
        (done, &*said),
        (true, "added s4\ns4  timezone  Asia/Tokyo\n")
    );
    let at = json!({ "add": { "location": { "latitude": 52.5, "longitude": -1 } } });
    let (done, said) = mcp(&browser, at).await;
    let listed = "s4  timezone  Asia/Tokyo\ns5  location  52.5, -1 within 10 m\n";
    assert_eq!((done, said), (true, format!("added s5\n{listed}")));
    let asks = json!({ "location_permission": { "origin": base, "state": "granted" } });
    let set = format!("location permission set in the workspace\n{listed}");
    let text = asks.to_string();
    let by_cli = cli(&browser, &["add", &text], None).await;
    assert_eq!(by_cli, (true, set.clone()));
    assert_eq!(mcp(&browser, json!({ "add": asks })).await, (true, set));
    for bad in [
        json!({ "timezone": "Mars/X" }),
        json!({ "language": "de_DE" }),
        json!({ "location": { "latitude": 91, "longitude": 0 } }),
        json!({ "location_permission": { "origin": base, "state": "maybe" } }),
    ] {
        let (done, said) = cli(&browser, &["add", &bad.to_string()], None).await;
        assert!(!done, "{bad}: {said}");
        let (done, said) = mcp(&browser, json!({ "add": bad })).await;
        assert!(!done && said.starts_with("bad_request: "), "{bad}: {said}");
    }
    let (_, said) = mcp(&browser, json!({ "remove": "s4" })).await;
    assert_eq!(said, "s5  location  52.5, -1 within 10 m\n");

    // Refused without a word of what was sent.
    let secret = "fixture-key-4711";
    for bad in [
        json!({ "cookie": secret }),
        json!({ "cookie": { "origin": secret, "name": "n", "value": secret } }),
        json!({ "script": { "source": format!("x '{secret}'") } }),
        json!({ "script": { "source": format!("x = /{secret}(/") } }),
    ] {
        for (done, said) in [
            cli(&browser, &["add", &bad.to_string()], None).await,
            mcp(&browser, json!({ "add": bad })).await,
        ] {
            assert!(!done && !said.contains(secret), "{said}");
        }
    }
    let (done, said) = mcp(&browser, json!({ "remove": "s2", "clear": true })).await;
    assert!(!done && said.contains("exclude"), "{said}");
    browser.stop().await;
}
