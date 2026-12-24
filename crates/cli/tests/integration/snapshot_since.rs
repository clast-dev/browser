//! #627: only a snapshot's changes, from a shell and from MCP.

use clast_browser_sdk::{WorkspaceEngine, WorkspaceOptions};
use serde_json::{Value, json};

use super::workflow::Browser;

fn baseline(said: &str) -> String {
    let id = said.lines().find_map(|l| l.strip_prefix("baseline: "));
    id.unwrap_or_else(|| panic!("no baseline: {said}"))
        .to_owned()
}

#[tokio::test]
async fn the_cli_and_mcp_share_a_baseline() {
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let mut browser = Browser::start_on(options).await;
    let rows = "<p>filler text</p>".repeat(40);
    let page = format!(
        "data:text/html,<title>T</title><button onclick=\"this.disabled=true\">Go</button>{rows}"
    );
    let tab = browser.client.open_tab(Some(&page)).await.unwrap();
    let cli = async |browser: &Browser, since: &str| {
        let out = browser
            .run(&["snapshot", &tab.0, "--since", since], None)
            .await;
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let mcp = async |browser: &Browser, since: &str| {
        let arguments: Value = json!({ "tab": tab.0, "since": since });
        let said = browser.mcp("snapshot", arguments).await;
        said["content"][0]["text"].as_str().unwrap().to_owned()
    };

    let first = cli(&browser, "start").await;
    assert!(first.contains("\"filler text\""), "{first}");
    let id = baseline(&first);
    for same in [cli(&browser, &id).await, mcp(&browser, &id).await] {
        assert!(
            same.contains(&format!(
                "no changes in what this snapshot covers\nbaseline: {id}"
            )),
            "{same}"
        );
        assert!(!same.contains("untrusted-page-content"), "{same}");
    }

    let (_, tail) = first.split_once("\"Go\" [ref=").unwrap();
    let button = tail.split_once(']').unwrap().0;
    browser.client.click(&tab, button).await.unwrap();
    for changed in [mcp(&browser, &id).await, cli(&browser, &id).await] {
        assert!(changed.contains("changes: -1 +1 lines"), "{changed}");
        assert!(changed.contains("\n-  - button \"Go\" [ref="), "{changed}");
        assert!(
            changed.contains("\n+  - button \"Go\" [disabled] [ref="),
            "{changed}"
        );
        assert!(
            changed.contains("<<<untrusted-page-content nonce="),
            "{changed}"
        );
        assert!(!changed.contains("\"filler text\""), "{changed}");
        assert_ne!(baseline(&changed), id);
    }

    let gone = mcp(&browser, "0badc0de").await;
    assert!(
        gone.contains("whole snapshot: that baseline expired"),
        "{gone}"
    );
    assert!(gone.contains("\"filler text\""), "{gone}");
    browser.stop().await;
}
