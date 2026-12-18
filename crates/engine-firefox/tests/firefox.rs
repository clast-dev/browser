//! The pinned Firefox, downloaded on first run, against local fixtures.
//! Linux only: there is no pinned build for other platforms.
#![cfg(target_os = "linux")]

use std::time::Duration;

use clast_browser_engine::{Area, Context, Engine, EngineError, Level};
use clast_browser_engine_chromium::default_cache_dir;
use clast_browser_engine_firefox::{Firefox, ensure_firefox};

#[path = "../../../tests/support/parity.rs"]
mod parity;

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
        .canonicalize()
        .expect("find fixture");
    format!("file://{}", path.display())
}

async fn firefox() -> Firefox {
    let exe = tokio::task::spawn_blocking(|| ensure_firefox(&default_cache_dir()))
        .await
        .unwrap()
        .expect("install the pinned Firefox");
    Firefox::launch(&exe).await.expect("start Firefox")
}

/// The ref of the first snapshot line that starts with `line`.
fn ref_of(snapshot: &str, line: &str) -> String {
    let found = snapshot
        .lines()
        .find(|l| l.trim_start().trim_start_matches("- ").starts_with(line))
        .unwrap_or_else(|| panic!("no {line:?} in\n{snapshot}"));
    let start = found.find("[ref=").expect("a ref") + 5;
    found[start..].split(']').next().unwrap().to_owned()
}

#[tokio::test]
async fn snapshots_read_and_act_like_every_other_engine() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    parity::assert_parity("firefox", &context, fixture).await;
}

/// Serves `fixtures/` over HTTP on a loopback port; the origin.
async fn serve_fixtures() -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let root = root.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.ok()?;
                let path = line.split(' ').nth(1)?.trim_start_matches('/').to_owned();
                // Read the headers so the browser sees a clean close.
                let mut header = String::new();
                while stream.read_line(&mut header).await.ok()? > 2 {
                    header.clear();
                }
                let file = (!path.contains("..")).then(|| std::fs::read(root.join(&path)).ok());
                let response = match file.flatten() {
                    Some(body) => [
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes(),
                        body,
                    ]
                    .concat(),
                    None => b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_vec(),
                };
                stream.get_mut().write_all(&response).await.ok()
            });
        }
    });
    origin
}

#[tokio::test]
async fn an_agent_fills_presses_and_clicks_in_a_page() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context
        .open_tab(Some(&fixture("editing.html")))
        .await
        .unwrap();
    let info = context.tab_info(&tab).await.unwrap();
    assert_eq!(info.title, "Editing");
    assert!(info.url.ends_with("editing.html"), "{}", info.url);

    let page = context.snapshot(&tab).await.unwrap();
    let name = ref_of(&page.text, r#"textbox "Name""#);
    let shot = context
        .screenshot(&tab, &Area::Element(name.clone()))
        .await
        .unwrap();
    let field = png::Decoder::new(std::io::Cursor::new(&shot.png))
        .read_info()
        .unwrap();
    assert!(
        (10..400).contains(&field.info().width),
        "{}",
        field.info().width
    );
    assert_eq!(context.fill(&tab, &name, "Ada").await.unwrap(), "Ada");
    assert_eq!(context.fill(&tab, &name, "").await.unwrap(), "");
    let code = ref_of(&page.text, r#"textbox "Code""#);
    context.type_text(&tab, &code, "abc").await.unwrap();
    assert_eq!(context.fill(&tab, &code, "xy").await.unwrap(), "XY");

    context.fill(&tab, &name, "Grace").await.unwrap();
    context
        .press(&tab, Some(&name), &"Enter".parse().unwrap())
        .await
        .unwrap();
    let after = context.snapshot(&tab).await.unwrap();
    assert!(after.text.contains("Submitted Grace"), "{}", after.text);
    assert!(after.text.contains("trusted Enter"), "{}", after.text);
    assert!(!after.text.contains("untrusted"), "{}", after.text);

    let agree = ref_of(&after.text, r#"checkbox "Agree""#);
    context.click(&tab, &agree).await.unwrap();
    let checked = context.snapshot(&tab).await.unwrap();
    assert!(
        checked.text.contains(r#"checkbox "Agree" [checked]"#),
        "{}",
        checked.text
    );

    // A fragment keeps the document: same revision, new URL.
    let before = context.tab_info(&tab).await.unwrap();
    context
        .navigate(&tab, &format!("{}#notes", fixture("editing.html")))
        .await
        .unwrap();
    let fragment = context.tab_info(&tab).await.unwrap();
    assert_eq!(fragment.revision, before.revision);
    assert!(
        fragment.url.ends_with("editing.html#notes"),
        "{}",
        fragment.url
    );
    assert!(
        context
            .snapshot(&tab)
            .await
            .unwrap()
            .url
            .ends_with("#notes")
    );

    // A new document makes the old refs stale, never unknown.
    context
        .navigate(&tab, &fixture("editing.html"))
        .await
        .unwrap();
    let revision = context.tab_info(&tab).await.unwrap().revision;
    assert!(revision > page.revision);
    match context.click(&tab, &agree).await {
        Err(EngineError::StaleRef(r)) => assert_eq!(r, agree),
        other => panic!("expected a stale ref, got {other:?}"),
    }
    match context.click(&tab, "e999999999").await {
        Err(EngineError::UnknownRef(_)) => {}
        other => panic!("expected an unknown ref, got {other:?}"),
    }
}

#[tokio::test]
async fn screenshots_console_and_network_are_read_from_the_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    // Firefox reports network events for HTTP, not for file: URLs.
    let origin = serve_fixtures().await;
    let tab = context
        .open_tab(Some(&format!("{origin}/evidence.html")))
        .await
        .unwrap();
    // Wait for the page's last log and request rather than a fixed time.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let console = context.console(&tab).await.unwrap().entries;
            let requests = context.network(&tab).await.unwrap().entries;
            let thrown = console
                .iter()
                .any(|m| m.text.contains("thrown from evidence"));
            let answered = requests
                .iter()
                .any(|r| r.url.ends_with("/missing.json") && r.status.is_some());
            if thrown && answered {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the page logs and requests within 10 s");

    let console = context.console(&tab).await.unwrap().entries;
    let has = |level, text: &str| {
        console
            .iter()
            .any(|m| m.level == level && m.text.contains(text))
    };
    assert!(has(Level::Info, "hello from evidence"), "{console:?}");
    assert!(has(Level::Warning, "careful"), "{console:?}");
    assert!(has(Level::Error, "thrown from evidence"), "{console:?}");
    let requests = context.network(&tab).await.unwrap().entries;
    let status = |path: &str| {
        requests
            .iter()
            .find(|r| r.url.ends_with(path))
            .and_then(|r| r.status)
    };
    assert_eq!(status("/evidence.html"), Some(200), "{requests:?}");
    assert_eq!(status("/missing.json"), Some(404), "{requests:?}");

    for area in [Area::Viewport, Area::FullPage] {
        let shot = context.screenshot(&tab, &area).await.unwrap();
        let image = png::Decoder::new(std::io::Cursor::new(&shot.png))
            .read_info()
            .unwrap();
        assert!(image.info().width > 100, "{area:?}");
    }
}

#[tokio::test]
async fn a_dialog_never_hangs_the_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url =
        "data:text/html,<button onclick=\"alert('hi');this.textContent='After'\">Ask</button>";
    let tab = context.open_tab(Some(url)).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();
    let ask = ref_of(&page.text, r#"button "Ask""#);
    tokio::time::timeout(Duration::from_secs(10), context.click(&tab, &ask))
        .await
        .expect("a click that opens an alert returns")
        .unwrap();
    let after = tokio::time::timeout(Duration::from_secs(10), context.snapshot(&tab))
        .await
        .expect("the tab still answers")
        .unwrap();
    assert!(after.text.contains(r#"button "After""#), "{}", after.text);
}

#[tokio::test]
async fn a_long_url_snapshots_and_a_tall_element_is_captured_whole() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    // Over 8 KiB of URL, and a button three viewports tall.
    let padding = "x".repeat(10_000);
    let url = format!(
        "data:text/html,<button style='height:3000px;width:200px'>Tall</button><!--{padding}-->"
    );
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();
    assert_eq!(page.url, url);
    let tall = ref_of(&page.text, r#"button "Tall""#);
    let shot = context
        .screenshot(&tab, &Area::Element(tall))
        .await
        .unwrap();
    let image = png::Decoder::new(std::io::Cursor::new(&shot.png))
        .read_info()
        .unwrap();
    assert_eq!((image.info().width, image.info().height), (200, 3000));
}

#[tokio::test]
async fn contexts_keep_their_own_tabs_and_a_killed_browser_says_so() {
    let firefox = firefox().await;
    let (a, b) = (
        firefox.create_context().await.unwrap(),
        firefox.create_context().await.unwrap(),
    );
    let tab = a.open_tab(None).await.unwrap();
    assert_eq!(a.list_tabs().await.unwrap().len(), 1);
    assert!(b.list_tabs().await.unwrap().is_empty());
    a.close_tab(&tab).await.unwrap();
    assert!(matches!(
        a.tab_info(&tab).await,
        Err(EngineError::UnknownTab(_))
    ));

    let tab = b.open_tab(None).await.unwrap();
    assert!(!firefox.exited());
    // The same signal the service watches for a crash.
    let pid = firefox.pid().expect("a running browser");
    let killed = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !firefox.exited() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the engine notices the browser is gone");
    let err = b.snapshot(&tab).await.unwrap_err();
    assert!(matches!(err, EngineError::Crashed(_)), "{err:?}");
}

#[tokio::test]
async fn a_popup_a_page_opens_is_a_tab_of_its_context_only() {
    let firefox = firefox().await;
    let (a, b) = (
        firefox.create_context().await.unwrap(),
        firefox.create_context().await.unwrap(),
    );
    let opener = a
        .open_tab(Some(&fixture("popup-opener.html")))
        .await
        .unwrap();
    let page = a.snapshot(&opener).await.unwrap();
    a.click(&opener, &ref_of(&page.text, r#"button "Open popup""#))
        .await
        .unwrap();

    let popup = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let tabs = a.list_tabs().await.unwrap();
            // The document may still be loading: wait for its title.
            if let Some((id, _)) = tabs.iter().find(|(_, info)| {
                info.url.ends_with("popup-target.html") && info.title == "Popup target"
            }) {
                assert_eq!(tabs.len(), 2, "{tabs:?}");
                assert_ne!(*id, opener);
                break id.clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the popup is listed");
    let page = a.snapshot(&popup).await.unwrap();
    assert!(page.text.contains("Inside popup"), "{}", page.text);
    assert!(b.list_tabs().await.unwrap().is_empty());

    // Listed once: a second list does not make another tab of it.
    assert_eq!(a.list_tabs().await.unwrap().len(), 2);
    a.close_tab(&popup).await.unwrap();
    assert_eq!(a.list_tabs().await.unwrap().len(), 1);
    assert!(matches!(
        a.snapshot(&popup).await,
        Err(EngineError::UnknownTab(_))
    ));
}

/// A container or VPN that starts on the machine does not end the load of a
/// page that is slow to answer. Runs itself again in its own network
/// namespace, so the new interface is seen by this Firefox only.
#[tokio::test]
async fn a_network_change_does_not_end_a_slow_load() {
    const INSIDE: &str = "CLAST_TEST_OWN_NETWORK";
    if std::env::var_os(INSIDE).is_none() {
        // Ubuntu 24.04 can deny unprivileged namespaces (forks' CI runner),
        // and a minimal system has no `ip`.
        let possible = std::process::Command::new("unshare")
            .args(["--map-root-user", "--net", "ip", "link", "set", "lo", "up"])
            .status()
            .is_ok_and(|status| status.success());
        if !possible {
            eprintln!("skipped: needs `unshare`, `ip` and unprivileged namespaces");
            return;
        }
        // The namespace has no internet, so install Firefox first.
        tokio::task::spawn_blocking(|| ensure_firefox(&default_cache_dir()))
            .await
            .unwrap()
            .expect("install the pinned Firefox");
        let status = tokio::process::Command::new("unshare")
            .args(["--map-root-user", "--net"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "a_network_change_does_not_end_a_slow_load"])
            .arg("--nocapture")
            .env(INSIDE, "1")
            .status()
            .await
            .expect("run unshare");
        assert!(status.success(), "in its own network: {status}");
        return;
    }

    let ip = |args: &str| {
        let status = std::process::Command::new("ip")
            .args(args.split(' '))
            .status()
            .expect("run ip");
        assert!(status.success(), "ip {args}: {status}");
    };
    ip("link set lo up");
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hang", listener.local_addr().unwrap());

    let change = async {
        let _held = listener.accept().await.unwrap();
        ip("link add slow0 type dummy");
        ip("address add 10.9.9.1/24 dev slow0");
        ip("link set slow0 up");
        // Firefox's own limit is 5 seconds.
        tokio::time::sleep(Duration::from_secs(12)).await;
    };
    tokio::select! {
        ended = context.navigate(&tab, &url) => panic!("the load ended: {ended:?}"),
        () = change => {}
    }
}
