//! #203: a page's scripts listed, searched and read by the public SDK from
//! real Chromium, without a pause, a new request or a credential in a reply.

use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Condition, ErrorCode, PageScripts, Script, ScriptsQuery, Step, Tab, Target,
    WorkspaceEngine, WorkspaceOptions, describe_scripts,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CREDENTIALS: &[&str] = &[
    "fixture-inline-token",
    "fixture-url-token",
    "fixture-bundle-key",
];

pub(crate) struct Service {
    child: Child,
    state: tempfile::TempDir,
    host_token: String,
    pub(crate) client: Client,
}

impl Service {
    pub(crate) async fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path().join("state"))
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
        let (client, host_token) = Self::client_of(state.path()).await;
        Self {
            child,
            state,
            host_token,
            client,
        }
    }

    /// A client of a workspace of its own.
    pub(crate) async fn another_client(&self) -> Client {
        Self::client_of(self.state.path()).await.0
    }

    /// The person's app in the first client's workspace.
    pub(crate) async fn app(&self) -> Client {
        let socket = self.state.path().join("browser.sock");
        Client::connect(&socket, &self.host_token).await.unwrap()
    }

    async fn client_of(state: &std::path::Path) -> (Client, String) {
        let socket = state.join("browser.sock");
        let owner = std::fs::read_to_string(state.join("state/owner-token")).unwrap();
        let mut owner = Client::connect(&socket, &owner).await.unwrap();
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        let client = Client::connect(&socket, &grant.token).await.unwrap();
        (client, grant.host_token)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        crate::processes::stop(&mut self.child);
    }
}

/// One line of 400 KB, the call in the middle.
fn bundle() -> String {
    let filler = "n+=1;".repeat(40_000);
    format!(
        "var n=0;{filler}window.find=q=>fetch('/api/search?q='+q,{{headers:{{apiKey:'fixture-bundle-key'}}}});{filler}\n//# sourceMappingURL=bundle.js.map"
    )
}

/// Serves the fixture and its scripts, and keeps what was asked for.
async fn site() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 1 << 16];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let Some(target) = head.split_whitespace().nth(1) else {
                    return;
                };
                seen.lock().unwrap().push(target.to_owned());
                let page = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/scripts.html");
                let (kind, body) = match target.split('?').next().unwrap() {
                    "/" => ("text/html", std::fs::read_to_string(page).unwrap()),
                    "/once.js" => (
                        "text/javascript",
                        "window.flags = { endpoint: '/api/flags' };".into(),
                    ),
                    "/target.js" => (
                        "text/javascript",
                        "window.moved = () => fetch('/api/moved');".into(),
                    ),
                    "/named.js" => (
                        "text/javascript",
                        "window.named = () => fetch('/api/named');\n//# sourceURL=other-name.js"
                            .into(),
                    ),
                    "/bundle.js" => ("text/javascript", bundle()),
                    "/module.js" => (
                        "text/javascript",
                        "export const load = () => fetch('/api/module');\nwindow.load = load;\n"
                            .into(),
                    ),
                    "/late.js" => (
                        "text/javascript",
                        "export const show = () => { document.getElementById('late').textContent = 'loaded late'; };\nwindow.late = () => fetch('/api/late');"
                            .into(),
                    ),
                    _ => ("text/plain", String::new()),
                };
                let length = body.len();
                let status = match target {
                    "/moved.js" => "302 Found\r\nlocation: /target.js",
                    _ => "200 OK",
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (base, asked)
}

/// Every reply in both forms: none may show a credential.
async fn ask(c: &mut Client, tab: &Tab, query: ScriptsQuery) -> PageScripts {
    let searched = query.search.is_some();
    let reply = c.inspect().scripts(tab, query).await.unwrap();
    let shown = format!("{reply:?}\n{}", describe_scripts(&reply, searched));
    for credential in CREDENTIALS {
        assert!(!shown.contains(credential), "{credential} in {shown}");
    }
    reply
}

fn find(text: &str) -> ScriptsQuery {
    ScriptsQuery {
        search: Some(text.into()),
        ..Default::default()
    }
}

fn named<'a>(list: &'a PageScripts, end: &str) -> &'a Script {
    let found = list.scripts.iter().find(|s| s.url.ends_with(end));
    found.unwrap_or_else(|| panic!("no {end} in {list:?}"))
}

#[tokio::test]
async fn scripts_are_listed_searched_and_read() {
    let mut service = Service::start().await;
    let c = &mut service.client;
    let (base, asked) = site().await;
    let tab = c.open_tab(Some(&format!("{base}/"))).await.unwrap();

    let list = ask(c, &tab, Default::default()).await;
    assert_eq!((list.omitted, list.unread), (0, 0), "{list:?}");
    let bundled = named(&list, "/bundle.js?token=[redacted]");
    assert_eq!(bundled.size, Some(bundle().len() as u64));
    assert_eq!(bundled.source_map.as_deref(), Some("bundle.js.map"));
    assert!(!bundled.inline && !bundled.module);
    assert!(named(&list, "/module.js").module);
    named(&list, "/once.js");
    let inline: Vec<_> = list.scripts.iter().filter(|s| s.inline).collect();
    assert_eq!(inline.len(), 4, "two in the page, two it made: {list:?}");
    let external = list.scripts.iter().filter(|s| !s.inline).count();
    assert_eq!(external, 6, "each script once: {list:?}");
    assert_eq!((inline[0].line, inline[0].column), (3, 9));

    // One line of 400 KB: an excerpt, and the place in it.
    let found = ask(c, &tab, find("/api/search")).await;
    let [m] = &found.matches[..] else {
        panic!("{found:?}");
    };
    assert_eq!(m.script, bundled.id);
    let column = bundle().find("/api/search").unwrap() as u32 + 1;
    assert_eq!((m.line, m.column), (1, column));
    assert!(
        m.excerpt
            .contains("window.find=q=>fetch('/api/search?q='+q")
    );
    assert!(m.excerpt.len() < 200, "{}", m.excerpt);

    // Its source from there, with the key hidden, and where to read on.
    let part = ScriptsQuery {
        script: Some(m.script.clone()),
        line: Some(m.line),
        column: Some(m.column),
        max_bytes: Some(80),
        ..Default::default()
    };
    let part = ask(c, &tab, part).await.source.unwrap();
    assert!(
        part.text
            .starts_with("/api/search?q='+q,{headers:{apiKey:'[redacted]'}});n+=1;"),
        "{part:?}"
    );
    assert_eq!(
        (part.next_line, part.next_column),
        (Some(1), Some(column + 80))
    );

    // Inline, module and added scripts; a credential cannot be searched for.
    for (text, place) in [("/api/once", Some(3)), ("/api/module", Some(1))] {
        let found = ask(c, &tab, find(text)).await;
        let line = found.matches.first().map(|m| m.line);
        assert_eq!(line, place, "{text}: {found:?}");
    }
    // Once where it is written, once in the script made from that.
    for text in ["/api/added", "/api/removed"] {
        assert_eq!(ask(c, &tab, find(text)).await.matches.len(), 2, "{text}");
    }
    // Scripts the browser names in another way than their tags.
    for text in ["/api/moved", "/api/named", "/api/flags"] {
        let found = ask(c, &tab, find(text)).await;
        let times = if text == "/api/flags" { 2 } else { 1 };
        assert_eq!((found.matches.len(), found.unread), (times, 0), "{text}");
    }
    assert!(ask(c, &tab, find("fixture-")).await.matches.is_empty());

    // Capped, with the rest counted.
    let few = ScriptsQuery {
        limit: Some(3),
        ..find("n+=1;")
    };
    let few = ask(c, &tab, few).await;
    assert_eq!((few.matches.len(), few.omitted), (3, 79_997));

    // A script the page loads later.
    assert!(ask(c, &tab, find("/api/late")).await.matches.is_empty());
    let click = Step::Click {
        target: Target::Selector("button".into()),
    };
    let loaded = Step::Wait {
        until: Condition::Text("loaded late".into()),
        timeout_ms: Some(30_000),
    };
    let report = c
        .automation()
        .workflow(&tab, [click, loaded])
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    let before = asked.lock().unwrap().len();
    let late = ask(c, &tab, find("/api/late")).await;
    assert_eq!(late.matches.len(), 1, "{late:?}");
    let relisted = ask(c, &tab, Default::default()).await;
    assert!(named(&relisted, "/late.js").module);
    assert_eq!(named(&relisted, "/module.js"), named(&list, "/module.js"));

    // Nothing was loaded for any of it, and `debugger` stopped nothing.
    let targets = asked.lock().unwrap().clone();
    assert_eq!(targets.len(), before);
    let once = |end: &str| targets.iter().filter(|t| **t == *end).count();
    for script in ["/once.js", "/module.js", "/late.js", "/target.js"] {
        assert_eq!(once(script), 1, "{targets:?}");
    }
    assert_eq!(once("/bundle.js.map"), 0, "{targets:?}");

    let gone = ScriptsQuery {
        script: Some("s0".into()),
        ..Default::default()
    };
    let err = c.inspect().scripts(&tab, gone).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
}
