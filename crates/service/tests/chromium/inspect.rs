//! #201: an element's HTML and selectors, read by the public SDK from real
//! Chromium: in order of stability, usable in a workflow as they are, and
//! without a credential of the page. What the page script reads is checked on
//! every engine by `tests/support/inspect.rs`.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, ElementPlace, ErrorCode, FindBy, Inspected, SecretValue, SelectorCandidate, Step, Tab,
    Target, Text, WorkspaceEngine, WorkspaceOptions, describe_inspected,
};

const PASSWORD: &str = "pä\"ss<w&rd 1";
const SECRET: &str = "wörk/flow \"secret\"";

struct Service {
    child: Child,
    _state: tempfile::TempDir,
    client: Client,
}

impl Service {
    async fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let dir = state.path().join("state");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(&dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // The first run downloads the pinned Chromium.
        let deadline = Instant::now() + Duration::from_secs(600);
        while clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
        {
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let owner = std::fs::read_to_string(dir.join("owner-token")).unwrap();
        let mut owner = Client::connect(&socket, &owner).await.unwrap();
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        let client = Client::connect(&socket, &grant.token).await.unwrap();
        Self {
            child,
            _state: state,
            client,
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        crate::processes::stop(&mut self.child);
    }
}

async fn inspect(c: &mut Client, tab: &Tab, selector: &str) -> Inspected {
    let target = Target::Selector(selector.into());
    let found = c.inspect().element(tab, target, None, None).await;
    found.unwrap_or_else(|e| panic!("{selector}: {e}"))
}

fn fixture() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/inspect.html");
    crate::file_url::file_url(path)
}

#[tokio::test]
async fn chromium_workspace_reports_its_declared_capabilities() {
    let mut service = Service::start().await;
    let reply = service.client.workspace_capabilities().await.unwrap();
    assert_eq!(
        reply.capabilities,
        clast_browser_engine_chromium::CAPABILITIES
    );
}

#[tokio::test]
async fn an_element_shows_its_html_and_selectors_a_workflow_takes() {
    let mut service = Service::start().await;
    let c = &mut service.client;
    let tab = c.open_tab(Some(&fixture())).await.unwrap();

    let snapshot = c.snapshot(&tab).await.unwrap().content.text;
    let line = snapshot
        .lines()
        .find(|l| l.contains("\"Buy now\""))
        .unwrap();
    let (_, r) = line.split_once("[ref=").unwrap();
    let target = Target::Ref(r.split(']').next().unwrap().to_owned());
    let buy = c.inspect().element(&tab, target, None, None).await.unwrap();
    assert_eq!(buy.place, ElementPlace::Document);
    assert_eq!(
        buy.html,
        r#"<button data-testid="buy" class="css-1x2y3z primary" id=":r5:">Buy now</button>"#
    );
    let first = &buy.candidates[0];
    let test_id = r#"[data-testid="buy"]"#.to_owned();
    assert_eq!(first.by, FindBy::TestId { selector: test_id });
    assert!(first.unique && first.matches == 1);
    let role = FindBy::Role {
        role: "button".into(),
        name: "Buy now".into(),
    };
    let role = buy.candidates.iter().find(|c| c.by == role).unwrap();
    assert!(role.matches == 1 && !role.unique);
    assert!(buy.candidates.last().unwrap().generated);

    // The page's title tells that something changed on it: the click that
    // a unique selector of the reply takes, and not the inspections.
    assert_eq!(c.tab_info(&tab).await.unwrap().title.text, "unchanged");
    // A heading has a name and no ref. A span has neither.
    let heading = FindBy::Role {
        role: "heading".into(),
        name: "Results".into(),
    };
    assert_eq!(inspect(c, &tab, "h2").await.candidates[0].by, heading);
    let is_role = |c: &SelectorCandidate| matches!(c.by, FindBy::Role { .. });
    assert!(
        !inspect(c, &tab, "span")
            .await
            .candidates
            .iter()
            .any(is_role)
    );
    let row = inspect(c, &tab, "li.row").await;
    assert_eq!(row.matched.as_ref().unwrap().matches, 3);
    assert_eq!(row.matched.as_ref().unwrap().first.len(), 3);
    assert_eq!(row.similar.as_ref().unwrap().selector, "#results > li");
    let unique = row.candidates.iter().find(|c| c.unique).unwrap();
    let FindBy::Structure { selector } = &unique.by else {
        panic!("{unique:?}")
    };
    let click = Step::Click {
        target: Target::Selector(selector.clone()),
    };
    let report = c.automation().workflow(&tab, [click]).await.unwrap();
    assert_eq!(report.failed, None);

    let none = Target::Selector("video".into());
    let none = c
        .inspect()
        .element(&tab, none, None, None)
        .await
        .unwrap_err();
    assert_eq!(none.code(), Some(ErrorCode::NoMatch));
    let invalid = Target::Selector("a[".into());
    let invalid = c
        .inspect()
        .element(&tab, invalid, None, None)
        .await
        .unwrap_err();
    assert_eq!(invalid.code(), Some(ErrorCode::BadRequest));
    let shadowed = describe_inspected(&inspect(c, &tab, ".inner").await);
    assert!(shadowed.starts_with("inside a shadow root: "), "{shadowed}");
}

#[tokio::test]
async fn no_credential_of_the_page_shows() {
    let mut service = Service::start().await;
    let c = &mut service.client;
    let tab = c.open_tab(Some(&fixture())).await.unwrap();
    let fill = |selector: &str, text| Step::Fill {
        target: Target::Selector(selector.into()),
        text,
    };
    let mut all = String::new();
    // Before any input, when only the page knows what its fields hold.
    // The first three are links whose accessible name is a password: from
    // their text, another element and a style sheet.
    for selector in [
        "#named",
        "#labelled",
        "#styled",
        "x-login",
        "main",
        "dl",
        "dt",
    ] {
        let found = inspect(c, &tab, selector).await;
        assert!(found.candidates.iter().any(|c| c.unique), "{selector}");
        all += &serde_json::to_string(&found).unwrap();
    }
    // A closed shadow root is reached only by a ref.
    let snapshot = c.snapshot(&tab).await.unwrap().content.text;
    let (_, eye) = snapshot.split_once("\"Eye ").unwrap();
    let (_, r) = eye.split_once("[ref=").unwrap();
    let target = Target::Ref(r.split(']').next().unwrap().to_owned());
    let eye = c.inspect().element(&tab, target, None, None).await.unwrap();
    assert_eq!(eye.html, "<button>Eye [secret]</button>");
    all += &serde_json::to_string(&eye).unwrap();
    for text in [Text::Secret("s".into()), Text::Plain(PASSWORD.into())] {
        // The page mirrors the field into an attribute and a text.
        let report = c
            .automation()
            .workflow_with_secrets(
                &tab,
                [fill("[name=word]", text)],
                [("s".into(), SecretValue(SECRET.into()))].into(),
            )
            .await
            .unwrap();
        assert_eq!(report.failed, None, "{report:?}");
        for selector in [
            "html", "head", "meta", "main", "form", "input", "li", "#echo",
        ] {
            for (depth, max) in [(None, None), (Some(20), Some(1 << 18))] {
                let target = Target::Selector(selector.into());
                let found = c.inspect().element(&tab, target, depth, max).await.unwrap();
                all += &serde_json::to_string(&found).unwrap();
                all += &describe_inspected(&found);
            }
        }
    }
    for hidden in ["fixture-", "flow", "w&rd", "w&amp;rd", "ss<", "ss&lt;"] {
        let shown = all.split_once(hidden).map(|(_, after)| after);
        let shown = shown.map(|after| after.chars().take(80).collect::<String>());
        assert_eq!(shown, None, "{hidden} shows");
    }
    assert!(all.contains("echo [secret]"), "{all}");
    assert!(all.contains("/p/2?token=[redacted]"), "names stay");

    // A cut never shows more than asked.
    let target = Target::Selector("main".into());
    let cut = c
        .inspect()
        .element(&tab, target, None, Some(20))
        .await
        .unwrap();
    assert!(cut.truncated && cut.html.len() <= 20, "{}", cut.html);
    let target = Target::Selector("li.row".into());
    let cut = c
        .inspect()
        .element(&tab, target, None, Some(6))
        .await
        .unwrap();
    assert_eq!(cut.matched.unwrap().first, ["<li cl…"; 3]);
}
