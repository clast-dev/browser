//! The pinned Firefox, downloaded on first run, against local fixtures.
//! Linux only: there is no pinned build for other platforms.
#![cfg(target_os = "linux")]

use std::time::Duration;

use clast_browser_engine::{
    AnchorMatch, Area, Context, Dialog, DialogKind, DriveInput, Driven, Engine, EngineError, Level,
    Popup, Press, TabEventKind, TabId,
};
use clast_browser_engine_chromium::default_cache_dir;
use clast_browser_engine_firefox::FirefoxContext;
use clast_browser_engine_firefox::{Firefox, ensure_firefox};

#[path = "../../../tests/support/cut_snapshot.rs"]
mod cut_snapshot;
#[path = "../../../tests/support/frame_popups.rs"]
mod frame_popups;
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

#[tokio::test]
async fn a_snapshot_says_when_it_is_cut() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    cut_snapshot::assert_says_when_it_is_cut(&context).await;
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

/// A page whose button runs `onclick`, and the button's ref.
async fn asking(context: &FirefoxContext, onclick: &str) -> (TabId, String) {
    let url = format!(
        "data:text/html,<body style='margin:0'><button style='width:100px;height:60px' \
         onclick=\"this.textContent = 'Got ' %2B ({onclick})\">Ask</button>"
    );
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();
    let ask = ref_of(&page.text, r#"button "Ask""#);
    (tab, ask)
}

/// The dialog `result` ended with, which the tab must have open.
async fn opened<T: std::fmt::Debug>(
    context: &FirefoxContext,
    tab: &TabId,
    result: Result<T, EngineError>,
) -> Dialog {
    match result {
        Err(EngineError::DialogOpened(dialog)) => {
            assert_eq!(context.dialog(tab).await.unwrap(), Some(dialog.clone()));
            dialog
        }
        other => panic!("no dialog: {other:?}"),
    }
}

#[tokio::test]
async fn an_agent_answers_the_dialogs_it_opens() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    for (ask, accept, text, got) in [
        ("alert('hi')", true, None, "Got undefined"),
        ("confirm('Sure?')", true, None, "Got true"),
        ("confirm('Sure?')", false, None, "Got false"),
        ("prompt('Name?', 'anon')", true, Some("Ada"), "Got Ada"),
        ("prompt('Name?', 'anon')", true, None, "Got anon"),
        ("prompt('Name?', 'anon')", true, Some(""), "button \"Got\""),
        ("prompt('Name?', 'anon')", false, None, "Got null"),
    ] {
        let (tab, button) = asking(&context, ask).await;
        let clicked = tokio::time::timeout(Duration::from_secs(10), context.click(&tab, &button));
        let clicked = clicked.await.expect("the click does not wait");
        let dialog = opened(&context, &tab, clicked).await;
        assert!(ask.starts_with(dialog.kind.name()), "{dialog:?}");
        assert!(ask.contains(&dialog.message), "{dialog:?}");
        let prompts = ask.starts_with("prompt").then_some("anon");
        assert_eq!(dialog.default_prompt.as_deref(), prompts);
        // Input would wait for the answer.
        let late = context.press(&tab, None, &"a".parse().unwrap()).await;
        assert!(matches!(late, Err(EngineError::DialogOpen(_))), "{late:?}");

        context.answer_dialog(&tab, accept, text).await.unwrap();
        assert_eq!(context.dialog(&tab).await.unwrap(), None, "{ask}");
        until(&context, &tab, got).await;
        let again = context.answer_dialog(&tab, true, None).await;
        assert!(matches!(again, Err(EngineError::NoDialog(_))), "{again:?}");
    }
}

#[tokio::test]
async fn a_dialog_that_follows_another_is_the_next_one() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let (tab, button) = asking(&context, "confirm('First?') %26%26 confirm('Second?')").await;
    let clicked = context.click(&tab, &button).await;
    assert_eq!(opened(&context, &tab, clicked).await.message, "First?");
    let (first, _) = context.identified_dialog(&tab).await.unwrap().unwrap();
    context
        .answer_identified_dialog(&tab, first, true, None)
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while context.dialog(&tab).await.unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "no second dialog");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = context.dialog(&tab).await.unwrap().unwrap();
    assert_eq!(second.message, "Second?");
    let late = context.answer_identified_dialog(&tab, first, true, None);
    let late = late.await;
    assert!(matches!(late, Err(EngineError::NoDialog(_))), "{late:?}");
    assert_eq!(context.dialog(&tab).await.unwrap(), Some(second));
    context.answer_dialog(&tab, false, None).await.unwrap();
    until(&context, &tab, "Got false").await;
}

#[tokio::test]
async fn a_page_asks_before_it_is_left_and_as_it_loads() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let guarded = "data:text/html,<input aria-label=Draft>\
                   <script>onbeforeunload = (e) => e.preventDefault()</script>";
    let tab = context.open_tab(Some(guarded)).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();
    // Firefox asks only once the page was used.
    let draft = ref_of(&page.text, r#"textbox "Draft""#);
    let key = "a".parse().unwrap();
    context.press(&tab, Some(&draft), &key).await.unwrap();
    let next = "data:text/html,Next";
    let left = context.navigate(&tab, next).await;
    assert_eq!(
        opened(&context, &tab, left).await.kind,
        DialogKind::BeforeUnload
    );
    context.answer_dialog(&tab, false, None).await.unwrap();
    until(&context, &tab, "Draft").await;
    let left = context.navigate(&tab, next).await;
    opened(&context, &tab, left).await;
    context.answer_dialog(&tab, true, None).await.unwrap();
    until(&context, &tab, "Next").await;

    let loading = "data:text/html,<script>alert('Hello')</script>Ready";
    let tab = context.open_tab(Some(loading)).await.unwrap();
    let dialog = context.dialog(&tab).await.unwrap().expect("a dialog");
    assert_eq!(
        (dialog.message.as_str(), dialog.url.as_str()),
        ("Hello", loading)
    );
    context.answer_dialog(&tab, true, None).await.unwrap();
    until(&context, &tab, "Ready").await;
}

#[tokio::test]
async fn a_persons_press_opens_a_dialog_and_later_clicks_still_work() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let (tab, _) = asking(&context, "confirm('Sure?')").await;
    let click = DriveInput::Click {
        at: [20.0, 20.0],
        count: 1,
        extend: false,
    };
    let clicked = context.drive_popups(&tab, &click).await;
    opened(&context, &tab, clicked).await;
    context.answer_dialog(&tab, true, None).await.unwrap();
    until(&context, &tab, "Got true").await;

    // A release that must click nothing, cut short by a dialog.
    let page = "data:text/html,<body style='margin:0'><button style='width:100px;height:60px' \
                onclick=\"this.textContent='Clicked'\">Go</button>\
                <script>addEventListener('mouseup', () => alert('Up'), {once: true})</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let down = DriveInput::Down {
        at: [20.0, 20.0],
        count: 1,
    };
    send(&context, &tab, down).await;
    let up = DriveInput::Up {
        at: [-1.0, -1.0],
        count: 1,
    };
    let released = context.drive_popups(&tab, &up).await;
    opened(&context, &tab, released).await;
    context.answer_dialog(&tab, true, None).await.unwrap();
    assert!(until(&context, &tab, "Go").await.contains("Go"));
    send(&context, &tab, click).await;
    until(&context, &tab, "Clicked").await;

    // A frame's dialog carries the frame's address, not the tab's.
    let frame = "data:text/html,<script>alert('Framed')</script>";
    let framed = format!("data:text/html,<iframe src=\"{frame}\"></iframe>");
    let tab = context.open_tab(Some(&framed)).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let dialog = loop {
        match context.dialog(&tab).await.unwrap() {
            Some(dialog) => break dialog,
            None => assert!(std::time::Instant::now() < deadline, "no dialog"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(
        (dialog.message.as_str(), dialog.url.as_str()),
        ("Framed", frame)
    );
    context
        .navigate(&tab, "data:text/html,Gone")
        .await
        .unwrap_err();
    context.answer_dialog(&tab, true, None).await.unwrap();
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
    assert_eq!(a.opener(&popup), Some(opener.clone()));
    assert_eq!(
        a.tab_info(&popup).await.unwrap().opener,
        Some(opener.clone())
    );
    assert_eq!(a.tab_info(&opener).await.unwrap().opener, None);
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
        // Ubuntu 24.04 denies unprivileged namespaces by default, and a
        // minimal system has no `ip`.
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

/// The tab's snapshot once it contains `wanted`.
async fn until(context: &FirefoxContext, tab: &TabId, wanted: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        // A page that is just changing refuses the snapshot.
        let text = match context.snapshot(tab).await {
            Ok(page) if page.text.contains(wanted) => return page.text,
            page => page.map(|p| p.text),
        };
        assert!(
            std::time::Instant::now() < deadline,
            "no {wanted:?} in {text:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn press(context: &FirefoxContext, tab: &TabId, at: [f64; 2], count: u8) -> Driven {
    let down = DriveInput::Down { at, count };
    let pressed = context.drive_popups(tab, &down).await.unwrap();
    let up = DriveInput::Up { at, count };
    match context.drive_popups(tab, &up).await.unwrap() {
        Driven::Done => pressed,
        released => released,
    }
}

async fn send(context: &FirefoxContext, tab: &TabId, input: DriveInput) -> Driven {
    context.drive_popups(tab, &input).await.unwrap()
}

#[tokio::test]
async fn a_person_points_drags_and_double_clicks() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = fixture("drive-pointer.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    // A tab behind another one gets the focus back with the first press.
    context.open_tab(None).await.unwrap();

    for (at, cursor) in [
        ([30.0, 210.0], "pointer"),
        ([30.0, 250.0], "text"),
        ([30.0, 330.0], "crosshair"),
        ([600.0, 500.0], "default"),
    ] {
        let hover = DriveInput::Move { at, pressed: false };
        assert_eq!(
            send(&context, &tab, hover).await,
            Driven::Text(cursor.into())
        );
    }

    let down = DriveInput::Down {
        at: [40.0, 140.0],
        count: 1,
    };
    send(&context, &tab, down).await;
    for x in [60.0, 90.0, 120.0] {
        let pressed = true;
        send(
            &context,
            &tab,
            DriveInput::Move {
                at: [x, 150.0],
                pressed,
            },
        )
        .await;
    }
    let up = DriveInput::Up {
        at: [140.0, 150.0],
        count: 1,
    };
    send(&context, &tab, up).await;
    until(&context, &tab, "knob 120px,130px").await;

    // A drag may end outside the page.
    let down = DriveInput::Down {
        at: [140.0, 150.0],
        count: 1,
    };
    send(&context, &tab, down).await;
    for at in [[-1.0, -1.0], [9000.0, 9000.0]] {
        send(&context, &tab, DriveInput::Move { at, pressed: true }).await;
    }
    let up = DriveInput::Up {
        at: [-1.0, -1.0],
        count: 1,
    };
    send(&context, &tab, up).await;
    until(&context, &tab, "knob -120px,-30px").await;

    let field = [30.0, 250.0];
    press(&context, &tab, field, 1).await;
    send(&context, &tab, DriveInput::Text("Grüße".into())).await;
    press(&context, &tab, field, 1).await;
    press(&context, &tab, field, 2).await;
    until(&context, &tab, "dblclick 2").await;
    // The word is selected: typing replaces it.
    send(&context, &tab, DriveInput::Text("漢字 😀".into())).await;
    let text = until(&context, &tab, "漢字 😀").await;
    assert!(!text.contains("Grüße"), "{text}");
}

/// The page writes what is selected into its title: at the `dblclick`, and in a
/// timer from every second `click`, set before the engine hears of that click.
/// The paragraph with a `keep` prevents the `mousedown` with the whole first one
/// selected, and `ask` opens a dialog at the second click. A key keeps the page
/// busy for three seconds.
const WORDS: &str = "data:text/html,<body style='margin:0;font:20px monospace'>\
    <p style='margin:0'>alpha bravo</p><textarea style='display:block;font:inherit'>delta echo</textarea>\
    <p style='margin:0' id=keep>button</p><p style='margin:0' id=ask>question</p><script>\
    const got = [], field = document.querySelector('textarea');\
    const note = (name) => {\
        const text = document.activeElement === field\
            ? field.value.slice(field.selectionStart, field.selectionEnd) : getSelection();\
        document.title = got.push(name + ':' + text) && got.join(' ');\
    };\
    let clicks = 0;\
    addEventListener('mousedown', (event) => {\
        if (event.target.id !== 'keep') return;\
        event.preventDefault();\
        getSelection().selectAllChildren(document.querySelector('p'));\
    });\
    addEventListener('click', () => { if (++clicks % 2 === 0) setTimeout(() => note('timer')); }, true);\
    addEventListener('click', (event) => {\
        if (event.target.id === 'ask' && clicks === 2) { alert('Sure?'); note('answered'); }\
    });\
    addEventListener('dblclick', (event) => { event.preventDefault(); note('dblclick'); });\
    addEventListener('keydown', () => { for (const t = Date.now() + 3000; Date.now() < t;); });</script>";

async fn title(context: &FirefoxContext, tab: &TabId, wanted: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let title = context.tab_info(tab).await.unwrap().title;
        if title == wanted {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{title:?}, not {wanted:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// #842: the word was selected by a call after the click, so later than the page
/// looked, and after its `dblclick`.
#[tokio::test]
async fn a_double_click_selects_the_word_before_the_page_looks() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    // In the text, in the field, and where the page prevents the press.
    for (y, selected) in [
        (12.0, "dblclick:alpha timer:alpha"),
        (38.0, "dblclick:delta timer:delta"),
        (92.0, "dblclick:alpha bravo timer:alpha bravo"),
    ] {
        for whole in [true, false] {
            let tab = context.open_tab(Some(WORDS)).await.unwrap();
            for count in [1, 2] {
                let at = [20.0, y];
                if whole {
                    send(
                        &context,
                        &tab,
                        DriveInput::Click {
                            at,
                            count,
                            extend: false,
                        },
                    )
                    .await;
                } else {
                    press(&context, &tab, at, count).await;
                }
            }
            title(&context, &tab, selected).await;
            context.close_tab(&tab).await.unwrap();
        }
    }
}

/// Serves a page and, from another site, its frame, below 50 pixels. A click on
/// the page has the frame tell it `holds` and then be busy for five seconds, the
/// second press in the frame for two. Each tells what a double-click there
/// selected.
async fn page_beside_a_busy_frame() -> String {
    let page = "<body>alpha<iframe style='position:absolute;left:0;top:50px;border:0'></iframe><script>\
         onmessage = (event) => document.title = event.data;\
         onclick = () => frames[0].postMessage('', '*');\
         ondblclick = () => document.title = 'page:' + getSelection();</script>";
    let frame = "<body>bravo<script>\
         const busy = (ms) => setTimeout(() => { for (const t = Date.now() + ms; Date.now() < t;); }, 50);\
         onmessage = () => { parent.postMessage('holds', '*'); busy(5000); };\
         let presses = 0;\
         onmousedown = () => ++presses === 2 && busy(2000);\
         ondblclick = () => parent.postMessage('frame:' + getSelection(), '*');\
         parent.postMessage('ready', '*');</script>";
    serve_framed(page, frame).await
}

/// Serves `page` with `frame` from another site in its `<iframe`.
async fn serve_framed(page: &str, frame: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let framed = format!("<iframe src='http://localhost:{port}/frame'");
    let page = page.replace("<iframe", &framed);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let page = page.clone();
            // Firefox also opens connections it sends nothing on.
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let framed = request[..read].starts_with(b"GET /frame");
                let body = if framed { frame } else { &page };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}/")
}

/// The processes of the web pages `firefox` shows.
fn page_processes(firefox: &Firefox) -> Vec<u32> {
    processes(firefox, &["Isolated Web"])
}

/// The processes of `firefox` whose names begin with one of `names`.
fn processes(firefox: &Firefox, names: &[&str]) -> Vec<u32> {
    let ps = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,comm="])
        .output()
        .unwrap();
    let all = String::from_utf8_lossy(&ps.stdout).into_owned();
    let all: Vec<(u32, u32, &str)> = all
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(' ')?;
            let (parent, name) = rest.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, parent.parse().ok()?, name.trim()))
        })
        .collect();
    let mut below = vec![firefox.pid().expect("a running browser")];
    let mut at = 0;
    while let Some(&parent) = below.get(at) {
        below.extend(all.iter().filter(|p| p.1 == parent).map(|p| p.0));
        at += 1;
    }
    let named = all
        .iter()
        .filter(|p| names.iter().any(|name| p.2.starts_with(name)));
    named.map(|p| p.0).filter(|p| below.contains(p)).collect()
}

/// Ends the processes of all pages, `data:` pages too, and waits until `tab`
/// says that it crashed. That also ends the spare processes Firefox keeps for its
/// next page. A page loaded in one before Firefox knows of its end crashes too
/// (#1070), so this waits until Firefox has taken them all off the process list.
async fn crash(firefox: &Firefox, context: &FirefoxContext, tab: &TabId) {
    let pages = processes(firefox, &["Isolated Web", "Web Content"]);
    let killed = std::process::Command::new("kill")
        .arg("-KILL")
        .args(pages.iter().map(u32::to_string))
        .status()
        .unwrap();
    assert!(killed.success());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let told = context.crashed(tab).await.unwrap();
        let listed = |pid: &&u32| std::path::Path::new(&format!("/proc/{pid}")).exists();
        let left: Vec<&u32> = pages.iter().filter(listed).collect();
        if told && left.is_empty() {
            return;
        }
        let late = std::time::Instant::now() > deadline;
        assert!(!late, "told of the crash: {told}, still listed: {left:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// #887: Firefox's crash page takes no `data:` address.
#[tokio::test]
async fn a_crashed_tab_loads_a_data_address() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let web = serve_framed("<title>web</title>", "").await;
    let tab = context.open_tab(Some(&web)).await.unwrap();
    let [one, two] = ["one", "two"].map(|name| format!("data:text/html,<title>{name}</title>"));
    let shows = async |title: &str, url: &str| {
        titles(&context, [&tab], [title]).await;
        assert_eq!(context.tab_info(&tab).await.unwrap().url, url);
        assert!(!context.crashed(&tab).await.unwrap());
    };

    crash(&firefox, &context, &tab).await;
    context.navigate(&tab, &one).await.unwrap();
    shows("one", &one).await;

    crash(&firefox, &context, &tab).await;
    send(&context, &tab, DriveInput::Navigate(two.clone())).await;
    shows("two", &two).await;

    // A refused address leaves the tab as it is, and a reload loads its page.
    crash(&firefox, &context, &tab).await;
    let refused = context.navigate(&tab, "about:config").await;
    assert!(refused.is_err());
    assert!(context.crashed(&tab).await.unwrap());
    send(&context, &tab, DriveInput::Reload).await;
    shows("two", &two).await;
}

/// #884: Firefox gives a screenshot up when the process of a frame ends under
/// it. The frame is busy, so the screenshot still waits for it then.
#[tokio::test]
async fn a_screenshot_outlasts_the_crash_of_a_frame() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "<body style='margin:0;background:rgb(1,2,3)'>\
         <button style='all:unset;width:100px;height:200px'>alpha</button><script>\
         let ready = 0;\
         onmessage = () => document.title = 'ready ' + ++ready;\
         onclick = () => document.body.insertAdjacentHTML('beforeend', `<iframe style='position:absolute;left:0;top:50px'></iframe>`);\
         </script>";
    let frame = "<body>bravo<script>\
         parent.postMessage('', '*');\
         setTimeout(() => { for (;;); }, 50);</script>";
    let url = serve_framed(page, frame).await;
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let button = ref_of(&context.snapshot(&tab).await.unwrap().text, "button");
    let areas = [Area::Viewport, Area::FullPage, Area::Element(button)];
    for (area, ready) in areas.into_iter().zip(["ready 1", "ready 2", "ready 3"]) {
        let before = page_processes(&firefox);
        let at = [5.0, 5.0];
        send(
            &context,
            &tab,
            DriveInput::Click {
                at,
                count: 1,
                extend: false,
            },
        )
        .await;
        title(&context, &tab, ready).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut frames = page_processes(&firefox);
        frames.retain(|pid| !before.contains(pid));
        let [frame] = frames[..] else {
            panic!("the frame has no process of its own: {frames:?}");
        };

        let crash = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let killed = std::process::Command::new("kill")
                .args(["-KILL", &frame.to_string()])
                .status()
                .unwrap();
            assert!(killed.success());
            std::time::Instant::now()
        };
        let shot = async {
            let shot = context.screenshot(&tab, &area).await;
            (shot, std::time::Instant::now())
        };
        let ((shot, taken), crashed) = tokio::join!(shot, crash);
        assert!(taken > crashed, "{area:?} did not wait for the frame");
        let shot = shot.unwrap_or_else(|e| panic!("{area:?}: {e:?}"));
        let mut image = png::Decoder::new(std::io::Cursor::new(shot.png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; image.output_buffer_size().unwrap()];
        image.next_frame(&mut pixels).unwrap();
        assert_eq!(pixels[..3], [1, 2, 3], "{area:?} shows no page");
        assert!(!context.crashed(&tab).await.unwrap());
    }
}

/// #866: the second click waited for the frame, which has nothing to do with it.
#[tokio::test]
async fn a_busy_frame_does_not_hold_back_a_double_click_beside_it() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = page_beside_a_busy_frame().await;
    let at = [20.0, 15.0];
    let whole = vec![DriveInput::Click {
        at,
        count: 2,
        extend: false,
    }];
    let parts = vec![
        DriveInput::Down { at, count: 2 },
        DriveInput::Up { at, count: 2 },
    ];
    for second in [whole, parts] {
        let tab = context.open_tab(Some(&url)).await.unwrap();
        title(&context, &tab, "ready").await;
        send(
            &context,
            &tab,
            DriveInput::Click {
                at,
                count: 1,
                extend: false,
            },
        )
        .await;
        title(&context, &tab, "holds").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        for input in second {
            let began = std::time::Instant::now();
            send(&context, &tab, input.clone()).await;
            let took = began.elapsed();
            println!("{input:?} took {took:?}");
            // Up to half a second, more on a busy machine. The frame holds for 5.
            assert!(took < Duration::from_secs(3), "{input:?} took {took:?}");
        }
        title(&context, &tab, "page:alpha").await;
        context.close_tab(&tab).await.unwrap();
    }
}

/// The frame is busy when the second click comes up and gets it once it goes on.
/// The next input finds the word selected, also when no window shows the page's
/// popups.
#[tokio::test]
async fn a_double_click_in_a_busy_frame_selects_its_word() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = page_beside_a_busy_frame().await;
    for popups in [true, false] {
        let tab = context.open_tab(Some(&url)).await.unwrap();
        title(&context, &tab, "ready").await;
        for count in [1, 2] {
            let at = [20.0, 65.0];
            for input in [DriveInput::Down { at, count }, DriveInput::Up { at, count }] {
                let sent = match popups {
                    true => context.drive_popups(&tab, &input).await,
                    false => context.drive(&tab, &input).await,
                };
                assert_eq!(sent.unwrap(), Driven::Done);
                if matches!(input, DriveInput::Down { .. }) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
        let copied = send(&context, &tab, DriveInput::Copy { cut: false }).await;
        assert_eq!(copied, Driven::Text("bravo".into()), "popups {popups}");
        title(&context, &tab, "frame:bravo").await;
        context.close_tab(&tab).await.unwrap();
    }
}

/// A dialog the second click opens ends the call. No `dblclick` comes while the
/// page still handles that click.
#[tokio::test]
async fn a_double_click_waits_for_a_dialog_of_its_click() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(Some(WORDS)).await.unwrap();
    let click = |count| DriveInput::Click {
        at: [20.0, 116.0],
        count,
        extend: false,
    };
    send(&context, &tab, click(1)).await;
    let cut = context.drive_popups(&tab, &click(2)).await;
    assert!(matches!(cut, Err(EngineError::DialogOpened(_))), "{cut:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    context.answer_dialog(&tab, true, None).await.unwrap();
    title(&context, &tab, "answered: timer:").await;
}

/// A second click whose call ends before the mouse was sent leaves nothing for
/// the next click.
#[tokio::test]
async fn a_double_click_cut_short_does_not_double_the_next_click() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(Some(WORDS)).await.unwrap();
    let at = [20.0, 12.0];
    send(
        &context,
        &tab,
        DriveInput::Click {
            at,
            count: 1,
            extend: false,
        },
    )
    .await;
    // The page is busy while the key is down.
    let key = DriveInput::Key("a".parse().unwrap());
    let second = DriveInput::Click {
        at,
        count: 2,
        extend: false,
    };
    let hangs = context.drive_popups(&tab, &key);
    let cut = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let clicked = context.drive_popups(&tab, &second);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), clicked)
                .await
                .is_err()
        );
    };
    let (typed, ()) = tokio::join!(hangs, cut);
    typed.unwrap();
    send(
        &context,
        &tab,
        DriveInput::Click {
            at,
            count: 1,
            extend: false,
        },
    )
    .await;
    title(&context, &tab, "timer:").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    title(&context, &tab, "timer:").await;
}

#[tokio::test]
async fn a_person_edits_copies_and_pastes() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = fixture("drive-form.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    press(&context, &tab, [40.0, 50.0], 1).await;
    send(&context, &tab, DriveInput::Text("one two".into())).await;
    send(&context, &tab, DriveInput::Key("Mod+A".parse().unwrap())).await;
    let copied = send(&context, &tab, DriveInput::Copy { cut: false }).await;
    assert_eq!(copied, Driven::Text("one two".into()));
    until(&context, &tab, "one two").await;
    let cut = send(&context, &tab, DriveInput::Copy { cut: true }).await;
    assert_eq!(cut, Driven::Text("one two".into()));
    let text = until(&context, &tab, "Query").await;
    assert!(!text.contains("one two"), "{text}");
    send(&context, &tab, DriveInput::Paste("drei vier".into())).await;
    until(&context, &tab, "drei vier").await;

    // A date field takes typed digits.
    press(&context, &tab, [40.0, 175.0], 1).await;
    send(&context, &tab, DriveInput::Text("12242026".into())).await;
    until(&context, &tab, "2026-12-24").await;
}

#[tokio::test]
async fn a_menu_and_a_color_picker_are_the_windows_to_show() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = fixture("drive-popups.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();

    let menu = press(&context, &tab, [40.0, 35.0], 1).await;
    let Driven::Popup(Popup::Select { id, options, .. }) = menu else {
        panic!("a menu, not {menu:?}");
    };
    let labels: Vec<_> = options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Pick one", "Apple", "Lemon", "Lime", "Quince"]);
    let choose = |index| DriveInput::Choose { popup: id, index };
    send(&context, &tab, choose(options[2].index)).await;
    until(&context, &tab, "s:change=lemon").await;
    let again = context.drive(&tab, &choose(0)).await.unwrap_err();
    assert!(
        matches!(again, EngineError::NotInteractable(..)),
        "{again:?}"
    );

    let picker = press(&context, &tab, [40.0, 315.0], 1).await;
    let Driven::Popup(Popup::Color { id, .. }) = picker else {
        panic!("a color picker, not {picker:?}");
    };
    let value = "#336699".to_owned();
    send(&context, &tab, DriveInput::Color { popup: id, value }).await;
    until(&context, &tab, "c:change=#336699").await;

    // Space on what has the focus opens them too.
    let space = || DriveInput::Key("Space".parse().unwrap());
    let picker = context.drive_popups(&tab, &space()).await.unwrap();
    assert!(
        matches!(picker, Driven::Popup(Popup::Color { .. })),
        "{picker:?}"
    );
    press(&context, &tab, [40.0, 35.0], 1).await;
    let menu = context.drive_popups(&tab, &space()).await.unwrap();
    assert!(
        matches!(menu, Driven::Popup(Popup::Select { .. })),
        "{menu:?}"
    );

    // None swallowed the input after it.
    press(&context, &tab, [40.0, 365.0], 1).await;
    send(&context, &tab, DriveInput::Text("after".into())).await;
    let text = until(&context, &tab, ": \"after\"").await;
    assert!(text.contains("\"Note\""), "{text}");
}

#[tokio::test]
async fn a_person_loads_pages_and_sets_the_density() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let base = serve_fixtures().await;
    let tab = context.open_tab(None).await.unwrap();
    for page in ["counter.html", "form.html"] {
        let url = format!("{base}/{page}");
        send(&context, &tab, DriveInput::Navigate(url)).await;
        until(
            &context,
            &tab,
            if page == "form.html" {
                "Name"
            } else {
                "Count: 0"
            },
        )
        .await;
    }
    send(&context, &tab, DriveInput::Back).await;
    until(&context, &tab, "Count: 0").await;
    send(&context, &tab, DriveInput::Forward).await;
    until(&context, &tab, "Name").await;
    let none = context.drive(&tab, &DriveInput::Forward).await.unwrap_err();
    assert!(matches!(none, EngineError::NavigationFailed(_)), "{none:?}");
    send(&context, &tab, DriveInput::Reload).await;
    until(&context, &tab, "Name").await;

    let css = context.viewport(&tab).await.unwrap();
    for (scale, pixels) in [(2.0, css[0] * 2.0), (1.0, css[0])] {
        send(&context, &tab, DriveInput::Scale(scale)).await;
        let shot = context.screenshot(&tab, &Area::Viewport).await.unwrap();
        let png = png::Decoder::new(std::io::Cursor::new(shot.png));
        let width = png.read_info().unwrap().info().width;
        assert_eq!(f64::from(width), pixels);
        assert_eq!(context.viewport(&tab).await.unwrap(), css);
    }
}

/// A page that goes back by itself is one an agent can still read.
#[tokio::test]
async fn a_page_that_goes_back_is_read_like_any_other() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let base = serve_fixtures().await;
    let first = format!("{base}/counter.html");
    let tab = context.open_tab(Some(&first)).await.unwrap();
    let second = "data:text/html,<button onclick='history.back()'>Return</button>";
    context.navigate(&tab, second).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap().text;
    context.click(&tab, &ref_of(&page, "button")).await.unwrap();
    until(&context, &tab, "Count: 0").await;
    assert_eq!(context.tab_info(&tab).await.unwrap().url, first);
}

/// A page that shows a password field as text must not hand the agent what
/// the person typed into it, also when no snapshot saw the field before.
#[tokio::test]
async fn a_password_a_person_typed_stays_masked() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let page = "data:text/html,<title>Login</title><body style='margin:0'>\
        <input id=p type=password aria-label=Secret style='width:200px;height:30px'>\
        <button onclick=\"p.type='text';document.title='Shown'\">Show</button>\
        <script>p.focus()</script>";
    send(&context, &tab, DriveInput::Navigate(page.into())).await;
    titled(&context, &tab, "Login").await;
    send(&context, &tab, DriveInput::Text("hunter2".into())).await;
    for key in ["Tab", "Enter"] {
        send(&context, &tab, DriveInput::Key(key.parse().unwrap())).await;
    }
    titled(&context, &tab, "Shown").await;
    let shown = context.snapshot(&tab).await.unwrap().text;
    assert!(shown.contains("Secret"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
}

/// Waits without a snapshot, which would mark the page's fields itself.
async fn titled(context: &FirefoxContext, tab: &TabId, title: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let now = context.tab_info(tab).await.unwrap().title;
        if now == title {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{now:?}, not {title:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The service lets go of a button at a point outside the page.
#[tokio::test]
async fn a_press_let_go_outside_clicks_nothing() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let button = "<button style='width:300px;height:200px' \
        onclick='parent.postMessage(1,`*`)'>Buy</button>";
    let framed = format!(
        "<iframe style='border:0;width:400px;height:300px' \
        srcdoc=\"<body style='margin:0'>{button}\"></iframe>"
    );
    for shop in [button, &framed] {
        lets_go_quietly(&context, shop).await;
    }
}

async fn lets_go_quietly(context: &FirefoxContext, shop: &str) {
    let page = format!(
        "data:text/html,<body style='margin:0'>{shop}\
        <p>Bought: <b id=n>0</b></p><script>c=0;onmessage=()=>n.textContent=++c</script>"
    );
    let tab = context.open_tab(Some(&page)).await.unwrap();
    let at = [50.0, 50.0];
    send(context, &tab, DriveInput::Down { at, count: 1 }).await;
    let out = [-1.0, -1.0];
    let away = DriveInput::Move {
        at: out,
        pressed: true,
    };
    send(context, &tab, away).await;
    send(context, &tab, DriveInput::Up { at: out, count: 0 }).await;
    until(context, &tab, "\"0\"").await;
    press(context, &tab, at, 1).await;
    until(context, &tab, "\"1\"").await;
}

/// A page and a frame of another site below 50 pixels, which tell each click, as
/// a listener hears it that was there before the engine's calls (#876).
/// The first press in the page has the frame tell it `holds` and then be busy for
/// five seconds. One in the frame moves it, and the drag that follows has it tell
/// `stalls` and be busy for two. A key in the frame has it tell `types` and be
/// busy for three.
async fn page_that_tells_clicks() -> String {
    let page = "<body style='margin:0'>alpha\
         <iframe style='position:absolute;left:0;top:50px;border:0'></iframe><script>\
         const told = [];\
         const tell = (what) => document.title = told.push(what) && told.join(' ');\
         onmessage = ({ data }) => data === 'moves'\
             ? document.querySelector('iframe').style.top = '250px' : tell(data);\
         addEventListener('mousedown', () => frames[0].postMessage('', '*'), { once: true });\
         addEventListener('click', () => tell('page'), true);</script>";
    let frame = "<body>bravo<script>\
         const tell = (what) => parent.postMessage(what, '*');\
         const busy = (ms) => setTimeout(() => { for (const t = Date.now() + ms; Date.now() < t;); }, 50);\
         onmessage = () => { tell('holds'); busy(5000); };\
         onmousedown = () => tell('moves');\
         onkeydown = () => { tell('types'); busy(3000); };\
         onmousemove = (event) => {\
             if (event.buttons) { onmousemove = null; tell('stalls'); busy(2000); }\
         };\
         addEventListener('click', () => tell('frame'), true);\
         tell('ready');</script>";
    serve_framed(page, frame).await
}

/// The button goes down at `down` and comes up outside the page once the frame
/// has told `busy` and is. Then nothing is clicked, and the next press at `next`
/// has `clicked` told. With `cut`, the caller's deadline first cuts short a
/// release in the frame. Answers how long letting go took.
async fn let_go_while(
    down: [f64; 2],
    busy: &str,
    next: [f64; 2],
    clicked: &str,
    popups: bool,
    cut: bool,
) -> Duration {
    let firefox = firefox().await;
    let context = &firefox.create_context().await.unwrap();
    let url = page_that_tells_clicks().await;
    let tab = &context.open_tab(Some(&url)).await.unwrap();
    title(context, tab, "ready").await;
    let drive = async |input| {
        let sent = match popups {
            true => context.drive_popups(tab, &input).await,
            false => context.drive(tab, &input).await,
        };
        assert_eq!(sent.unwrap(), Driven::Done);
    };
    let out = [-1.0, -1.0];
    let away = DriveInput::Move {
        at: out,
        pressed: true,
    };
    drive(DriveInput::Down { at: down, count: 1 }).await;
    let mut told = "ready".to_owned();
    if cut {
        told += " types";
        let cut_short = async {
            title(context, tab, &told).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let up = DriveInput::Up { at: next, count: 1 };
            let up = context.drive_popups(tab, &up);
            let up = tokio::time::timeout(Duration::from_millis(300), up).await;
            assert!(up.is_err(), "{up:?}");
        };
        // The key can be answered only once the frame is free again.
        tokio::join!(drive(DriveInput::Key("a".parse().unwrap())), cut_short);
    }
    let mut began = std::time::Instant::now();
    if busy == "stalls" {
        drive(away.clone()).await;
    }
    told = format!("{told} {busy}");
    title(context, tab, &told).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    if busy == "holds" {
        began = std::time::Instant::now();
        drive(away).await;
    }
    drive(DriveInput::Up { at: out, count: 0 }).await;
    let took = began.elapsed();
    println!("{busy}, popups {popups}: let go after {took:?}");
    title(context, tab, &told).await;
    for input in [
        DriveInput::Down { at: next, count: 1 },
        DriveInput::Up { at: next, count: 1 },
    ] {
        drive(input).await;
    }
    title(context, tab, &format!("{told} {clicked}")).await;
    took
}

/// #873: letting go of a button waited for a frame that has nothing to do with it.
#[tokio::test]
async fn a_busy_frame_does_not_hold_back_a_release_beside_it() {
    let page = [20.0, 15.0];
    let let_go = |popups| let_go_while(page, "holds", page, "page", popups, false);
    let (with, without) = tokio::join!(let_go(true), let_go(false));
    for took in [with, without] {
        // Up to half a second, more on a busy machine. The frame holds for 5.
        assert!(took < Duration::from_secs(3), "let go after {took:?}");
    }
}

/// The frame begins to be busy between the last move and the release, which it
/// could then handle before a script sent to it earlier. It also moved since the
/// press, so the place of the press no longer finds it.
#[tokio::test]
async fn a_release_outside_waits_for_the_busy_frame_it_would_click_in() {
    let (frame, moved) = ([20.0, 65.0], [20.0, 265.0]);
    let let_go = |popups, cut| let_go_while(frame, "stalls", moved, "frame", popups, cut);
    tokio::join!(
        let_go(true, false),
        let_go(false, false),
        let_go(true, true)
    );
}

/// A page whose title lists the mouse events it got.
fn mouse_page() -> String {
    let page = "/tests/mouse-events.html";
    format!("file://{}{page}", env!("CARGO_MANIFEST_DIR"))
}

async fn titles<const N: usize>(context: &FirefoxContext, tabs: [&TabId; N], wanted: [&str; N]) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut shown = Vec::new();
        for tab in tabs {
            shown.push(context.tab_info(tab).await.unwrap().title);
        }
        if shown == wanted {
            return;
        }
        let late = std::time::Instant::now() > deadline;
        assert!(!late, "{shown:?}, not {wanted:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

const AT: [f64; 2] = [50.0, 50.0];

/// #832: Firefox sends the mouse to the tab in front, and to the one a button
/// is down in.
#[tokio::test]
async fn a_hover_and_a_wheel_reach_the_tab_behind_another() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = mouse_page();
    let behind = context.open_tab(Some(&page)).await.unwrap();
    let front = context.open_tab(Some(&page)).await.unwrap();
    let hover = |at| DriveInput::Move { at, pressed: false };
    send(&context, &behind, DriveInput::Text("a".into())).await;
    send(&context, &behind, hover(AT)).await;
    send(&context, &behind, DriveInput::Wheel(AT, [0.0, 40.0])).await;
    titles(&context, [&behind, &front], ["mousemove wheel", "none"]).await;

    send(&context, &behind, DriveInput::Down { at: AT, count: 1 }).await;
    send(&context, &front, hover([60.0, 60.0])).await;
    let up = DriveInput::Up {
        at: [70.0, 70.0],
        count: 1,
    };
    send(&context, &behind, up).await;
    let all = "mousemove wheel mousedown mousemove mouseup click";
    titles(&context, [&behind, &front], [all, "mousemove"]).await;
}

/// The popup that the page of `opener` opens with a key.
async fn popup_of(context: &FirefoxContext, opener: &TabId) -> TabId {
    send(context, opener, DriveInput::Key("b".parse().unwrap())).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let tabs = context.list_tabs().await.unwrap();
        let mut popups = tabs.into_iter().filter(|(id, _)| id != opener);
        if let Some((id, _)) = popups.find(|(_, info)| info.title == "none") {
            return id;
        }
        assert!(std::time::Instant::now() < deadline, "no popup");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

const CLICK: DriveInput = DriveInput::Click {
    at: AT,
    count: 1,
    extend: false,
};
const CLICKED: &str = "mousemove mousedown mouseup click";

/// The rest of a click the opener has not taken yet does not land in the popup.
#[tokio::test]
async fn a_popup_and_its_opener_get_their_own_mouse_events() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let busy = format!("{}?busy=1", mouse_page());
    let opener = context.open_tab(Some(&busy)).await.unwrap();
    let popup = popup_of(&context, &opener).await;
    let first = send(&context, &opener, CLICK);
    let second = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        send(&context, &popup, CLICK).await
    };
    tokio::join!(first, second);
    titles(&context, [&opener, &popup], [CLICKED, CLICKED]).await;
    let hover = DriveInput::Move {
        at: [60.0, 60.0],
        pressed: false,
    };
    send(&context, &opener, hover).await;
    let hovered = &format!("{CLICKED} mousemove");
    titles(&context, [&opener, &popup], [hovered, CLICKED]).await;
}

const PLAIN: Press = Press {
    middle: false,
    platform: false,
    shift: false,
    key: false,
};
const CTRL: Press = Press {
    platform: true,
    ..PLAIN
};
const SHIFT: Press = Press {
    shift: true,
    ..PLAIN
};
const MIDDLE: Press = Press {
    middle: true,
    ..PLAIN
};

async fn click_with(context: &FirefoxContext, tab: &TabId, at: [f64; 2], press: Press) {
    let click = DriveInput::Click {
        at,
        count: 1,
        extend: false,
    };
    let sent = context.drive_press(tab, &click, press, true);
    assert_eq!(sent.await.unwrap(), Driven::Done);
}

/// The titles of the tabs that a click in `opener` opened, closed again: as many
/// as `count`, or more that come within a moment.
async fn opened_by(context: &FirefoxContext, opener: &TabId, count: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let opened = async || {
        let mut tabs = context.list_tabs().await.unwrap();
        tabs.retain(|(_, info)| info.opener.is_some());
        tabs
    };
    let loaded = |title: &str| title.ends_with("visible") || title.ends_with("hidden");
    loop {
        let tabs = opened().await;
        if tabs.len() >= count && tabs.iter().all(|(_, info)| loaded(&info.title)) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{tabs:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut titles = Vec::new();
    for (tab, info) in opened().await {
        assert_eq!(info.opener.as_ref(), Some(opener), "{}", info.title);
        titles.push(info.title);
        context.close_tab(&tab).await.unwrap();
    }
    titles
}

/// Serves `click-keys.html`; the address, and what a click asked for.
async fn click_page() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let asked = std::sync::Arc::<std::sync::Mutex<Vec<String>>>::default();
    let asks = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let asks = asks.clone();
            // Firefox also opens connections it sends nothing on.
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let path = request.split(' ').nth(1).unwrap_or_default();
                if let Some((_, name)) = path.split_once('?') {
                    asks.lock().unwrap().push(name.to_owned());
                }
                let (kind, body) = match path {
                    "/drawing" => (
                        "image/svg+xml",
                        "<svg xmlns='http://www.w3.org/2000/svg'><a href='/?inside'>\
                         <rect width='300' height='40'/></a></svg>",
                    ),
                    _ => ("text/html", include_str!("click-keys.html")),
                };
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nconnection: close");
                let page = format!("{head}\r\ncontent-length: {}\r\n\r\n{body}", body.len());
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });
    (url, asked)
}

/// #1100: one tab for a click, in a window of its own, as its page says. A page
/// that is no tab would be asked for too.
#[tokio::test]
async fn a_click_with_keys_or_the_middle_button_opens_one_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let (page, asked) = click_page().await;
    let tab = context.open_tab(Some(&page)).await.unwrap();
    let both = Press {
        shift: true,
        ..CTRL
    };
    for (row, press, wanted) in [
        (0, CTRL, Some("link")),
        (0, MIDDLE, Some("link")),
        (0, SHIFT, Some("link")),
        (0, both, Some("link")),
        (1, CTRL, Some("own")),
        (1, MIDDLE, None),
        // The page used up the click.
        (2, CTRL, Some("own")),
        (3, PLAIN, Some("scripted")),
        (4, CTRL, Some("stopped")),
        (5, CTRL, None),
        (6, CTRL, None),
        (7, CTRL, Some("drawn")),
        (8, CTRL, Some("link")),
        (9, CTRL, Some("late")),
    ] {
        click_with(&context, &tab, [20.0, 20.0 + 40.0 * f64::from(row)], press).await;
        let opened = opened_by(&context, &tab, wanted.iter().len()).await;
        let shown = wanted.map(|name| format!("{name} visible"));
        assert_eq!(opened, Vec::from_iter(shown), "row {row}, {press:?}");
        let asked = std::mem::take(&mut *asked.lock().unwrap());
        assert_eq!(asked, Vec::from_iter(wanted), "row {row}, {press:?}");
    }
    let drawing = format!("{page}drawing");
    let drawing = context.open_tab(Some(&drawing)).await.unwrap();
    click_with(&context, &drawing, [20.0, 20.0], CTRL).await;
    let opened = opened_by(&context, &drawing, 1).await;
    assert_eq!(opened, ["inside visible"]);
}

#[tokio::test]
async fn a_page_hears_the_keys_held_with_a_press_and_no_key_of_their_own() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = format!(
        "file://{}/tests/click-keys.html",
        env!("CARGO_MANIFEST_DIR")
    );
    let tab = context.open_tab(Some(&page)).await.unwrap();
    let text = |x| [x, 260.0];
    let down = |x| DriveInput::Down {
        at: text(x),
        count: 1,
    };
    let up = |x| DriveInput::Up {
        at: text(x),
        count: 1,
    };
    let mut heard = Vec::new();
    for (input, press, tells) in [
        (down(3.0), PLAIN, "mousedown"),
        (up(3.0), PLAIN, "mouseup click"),
        (down(135.0), SHIFT, "mousedown+shift"),
        (up(135.0), SHIFT, "mouseup+shift click+shift"),
    ] {
        context
            .drive_press(&tab, &input, press, true)
            .await
            .unwrap();
        heard.push(tells);
        titles(&context, [&tab], [&heard.join(" ")]).await;
    }
    let copied = send(&context, &tab, DriveInput::Copy { cut: false }).await;
    assert_eq!(copied, Driven::Text("alpha bravo".into()));

    click_with(&context, &tab, text(3.0), CTRL).await;
    heard.push("mousedown+ctrl mouseup+ctrl click+ctrl");
    click_with(&context, &tab, text(3.0), MIDDLE).await;
    heard.push("mousedown mouseup auxclick");
    let typed = Press { key: true, ..SHIFT };
    let letter = DriveInput::Text("A".into());
    context
        .drive_press(&tab, &letter, typed, true)
        .await
        .unwrap();
    heard.push("keydown keyup");
    // The middle button found no key down, nor does an agent's click.
    let shot = context.snapshot(&tab).await.unwrap().text;
    let button = ref_of(&shot, "button");
    context.click(&tab, &button).await.unwrap();
    heard.push("click");
    titles(&context, [&tab], [&heard.join(" ")]).await;
    let popup = opened_by(&context, &tab, 1).await;
    assert_eq!(popup, ["own visible"]);
}

#[tokio::test]
async fn a_link_in_a_frame_opens_one_tab_for_a_click_with_keys() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "<body style='margin:0'><iframe style='border:0'></iframe>";
    let frame = "<title>none</title><body style='margin:0'>\
        <a style='display:block;height:40px' href=/frame>link</a>\
        <a style='display:block;height:40px' href=/frame onclick=\"window.open('/frame')\">both</a>\
        <a style='display:block;height:40px' href=/frame referrerpolicy=origin>origin</a>\
        <script>if (top === window) document.title = 'link ' + document.visibilityState</script>";
    let tab = context
        .open_tab(Some(&serve_framed(page, frame).await))
        .await
        .unwrap();
    // A frame that may open no page: Firefox opens it, in the same window. With
    // an origin of its own, the frame does not see what it may do (#1116).
    let mut sandboxed = Vec::new();
    for may in ["allow-scripts", "allow-scripts allow-same-origin"] {
        let page = page.replace("<iframe", &format!("<iframe sandbox='{may}'"));
        let page = serve_framed(&page, frame).await;
        sandboxed.push(context.open_tab(Some(&page)).await.unwrap());
    }
    for press in [CTRL, MIDDLE] {
        for y in [20.0, 100.0] {
            click_with(&context, &tab, [20.0, y], press).await;
            assert_eq!(opened_by(&context, &tab, 1).await, ["link visible"]);
            for sandboxed in &sandboxed {
                click_with(&context, sandboxed, [20.0, y], press).await;
                let opened = opened_by(&context, sandboxed, 1).await;
                assert!(
                    opened.len() == 1 && opened[0].starts_with("link "),
                    "{opened:?}"
                );
            }
        }
    }
    // Firefox names no opener for this one, nor for the tab an agent opens
    // meanwhile.
    for sandboxed in &sandboxed {
        let before = context.list_tabs().await.unwrap().len();
        let click = click_with(&context, sandboxed, [20.0, 20.0], SHIFT);
        let (opened, ()) = tokio::join!(context.open_tab(None), click);
        opened.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while context.list_tabs().await.unwrap().len() != before + 2 {
            assert!(std::time::Instant::now() < deadline, "no tab for Shift");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    // A frame that may open pages gets one, too, when it opens its own.
    let opens = page.replace("<iframe", "<iframe sandbox='allow-scripts allow-popups'");
    let opens = context
        .open_tab(Some(&serve_framed(&opens, frame).await))
        .await
        .unwrap();
    for tab in [&tab, &opens] {
        click_with(&context, tab, [20.0, 60.0], CTRL).await;
        assert_eq!(opened_by(&context, tab, 1).await.len(), 1);
    }
}

/// A link with a `referrerpolicy` of its own sends no address at all.
#[tokio::test]
async fn a_click_with_keys_tells_the_new_page_no_more_than_the_link_does() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let links = "<title>none</title><style>body{margin:0}iframe{border:0}\
        a{display:block;height:40px}</style>\
        <a href='/frame'>all</a><a href='/frame' referrerpolicy=origin>origin</a>\
        <a href='/frame' rel=noreferrer>none</a>\
        <script>if (opener || !parent.length) document.title = `from [${document.referrer}] visible`</script>";
    let page = format!("{links}<iframe></iframe>");
    let page = serve_framed(&page, links).await;
    let framed = page.replace("127.0.0.1", "localhost");
    let page = format!("{page}secret?code=1");
    let tab = context.open_tab(Some(&page)).await.unwrap();
    for (y, from) in [
        (20.0, &*page),
        (60.0, ""),
        (100.0, ""),
        (140.0, &format!("{framed}frame")),
        (180.0, ""),
        (220.0, ""),
    ] {
        click_with(&context, &tab, [20.0, y], CTRL).await;
        let opened = opened_by(&context, &tab, 1).await;
        assert_eq!(opened, [format!("from [{from}] visible")], "at {y}");
    }
}

/// A popup that asks for a small window is a tab like any other, and the next
/// Enter presses the button that opened it.
#[tokio::test]
async fn a_popup_has_full_size_and_leaves_the_focus_to_its_opener() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='n++; w ??= open(``, ``, `width=200,height=150`)'>\
        Open</button><script>let n = 0, w = null;\
        setInterval(() => document.title = `${n} ${document.hasFocus()} ${w?.innerWidth}`)</script>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&opener).await.unwrap().text;
    let button = ref_of(&button, "button");
    context.click(&opener, &button).await.unwrap();
    let enter = "Enter".parse().unwrap();
    context.press(&opener, Some(&button), &enter).await.unwrap();
    titles(&context, [&opener], ["2 true 1366"]).await;
}

/// #883: Firefox gives a popup the size its page asked for only some time after
/// it told of the popup, which a host sizes at once.
#[tokio::test]
async fn a_popup_sized_at_once_keeps_the_full_size() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='popups[1]?.resizeTo(800, 600); popups.push(open(``, ``, `width=350,height=250`))'>\
        Open</button><script>const popups = [];\
        const size = w => `${w.innerWidth} ${w.outerHeight}`;\
        setInterval(() => document.title = `${document.hasFocus()} ${popups.map(size)}`)</script>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&opener).await.unwrap().text;
    let button = ref_of(&button, "button");
    let host = async {
        loop {
            context.changed().await;
            context.tab_ids();
        }
    };
    let clicks = async {
        for _ in 0..3 {
            context.click(&opener, &button).await.unwrap();
            // Longer than Firefox takes to apply the size the page asked for.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // The third click resized the second popup, which stays as it is.
        titles(&context, [&opener], ["true 1366 768,800 600,1366 768"]).await;
    };
    tokio::select! { () = host => {}, () = clicks => {} }
}

/// A popup that an agent's click opens leaves the focus where it was: in the
/// tab a person types in.
#[tokio::test]
async fn a_popup_takes_no_focus_from_a_third_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='window.open(``)'>Open</button>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let typed_in = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    send(&context, &typed_in, CLICK).await;
    let button = context.snapshot(&opener).await.unwrap().text;
    let button = ref_of(&button, "button");
    context.click(&opener, &button).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while context.list_tabs().await.unwrap().len() < 3 {
        assert!(std::time::Instant::now() < deadline, "no popup");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // An input waits until the popup's window is settled.
    send(&context, &typed_in, DriveInput::Text("a".into())).await;
    titles(&context, [&typed_in], ["true"]).await;
}

/// Also one that opened with the full size, once Firefox had its time to size it.
#[tokio::test]
async fn a_popup_keeps_the_size_its_page_gives_it_later() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='popups[0]?.resizeTo(800, 600); popups.push(window.open(``))'>\
        Open</button><script>const popups = [];\
        setInterval(() => document.title = popups.map(w => `${w.innerWidth} ${w.outerHeight}`))\
        </script>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&opener).await.unwrap().text;
    let button = ref_of(&button, "button");
    let wheel = || DriveInput::Wheel(AT, [0.0, 40.0]);
    context.click(&opener, &button).await.unwrap();
    titles(&context, [&opener], ["1366 768"]).await;
    // An input waits until the popup is settled.
    send(&context, &opener, wheel()).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    context.click(&opener, &button).await.unwrap();
    send(&context, &opener, wheel()).await;
    titles(&context, [&opener], ["800 600,1366 768"]).await;
}

/// #886: Firefox opens a window with the size that one was given last.
#[tokio::test]
async fn a_tab_takes_no_size_from_a_popup_its_page_resized() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='popups[0] ? popups[0].resizeTo(800, 600) : popups.push(window.open(``))'>\
        Open</button><script>const popups = [];\
        setInterval(() => document.title = popups.map(w => `${w.outerWidth} ${w.outerHeight}`))\
        </script>";
    let size = "data:text/html,<script>document.title = `${outerWidth} ${outerHeight}`</script>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&opener).await.unwrap().text;
    let button = ref_of(&button, "button");
    context.click(&opener, &button).await.unwrap();
    titles(&context, [&opener], ["1366 768"]).await;
    // An input waits until the popup is settled, which ends after 5 seconds.
    let wheel = DriveInput::Wheel(AT, [0.0, 40.0]);
    send(&context, &opener, wheel).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    context.click(&opener, &button).await.unwrap();
    titles(&context, [&opener], ["800 600"]).await;

    let tab = context.open_tab(Some(size)).await.unwrap();
    titles(&context, [&tab], ["1366 768"]).await;
    // Longer than the opener takes to show another size.
    tokio::time::sleep(Duration::from_millis(500)).await;
    titles(&context, [&opener], ["800 600"]).await;
}

/// Firefox sizes the first of several popups only once the last has loaded.
#[tokio::test]
async fn popups_of_three_tabs_at_once_all_get_the_full_size() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='popups.push(open(``, ``, `width=350,height=250`))'>\
        Open</button><script>const popups = [];\
        setInterval(() => document.title = popups.map(w => `${w.innerWidth} ${w.outerHeight}`))\
        </script>";
    let mut openers = Vec::new();
    for _ in 0..3 {
        let tab = context.open_tab(Some(page)).await.unwrap();
        let button = context.snapshot(&tab).await.unwrap().text;
        openers.push((ref_of(&button, "button"), tab));
    }
    let host = async {
        loop {
            context.changed().await;
            context.tab_ids();
        }
    };
    let clicks = async {
        for _ in 0..4 {
            let clicks = openers
                .iter()
                .map(|(button, tab)| context.click(tab, button));
            for clicked in futures_util::future::join_all(clicks).await {
                clicked.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let full = "1366 768,1366 768,1366 768,1366 768";
        let openers = [&openers[0].1, &openers[1].1, &openers[2].1];
        titles(&context, openers, [full; 3]).await;
    };
    tokio::select! { () = host => {}, () = clicks => {} }
}

/// A tab that opens while a popup is settled comes to the front all the same.
#[tokio::test]
async fn a_tab_opened_beside_a_popup_gets_the_focus() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page =
        "data:text/html,<button onclick='open(``, ``, `width=350,height=250`)'>Open</button>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let button = context.snapshot(&opener).await.unwrap().text;
    let button = ref_of(&button, "button");
    for wait in [0, 20, 40, 60, 80, 100] {
        let host = async {
            loop {
                context.changed().await;
                context.tab_ids();
            }
        };
        let both = async {
            let new = async {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                context.open_tab(Some(FOCUS_PAGE)).await.unwrap()
            };
            let (clicked, new) = tokio::join!(context.click(&opener, &button), new);
            clicked.unwrap();
            // Longer than it takes to settle the popup.
            tokio::time::sleep(Duration::from_millis(400)).await;
            println!("opened {wait} ms after the click");
            titles(&context, [&new], ["true"]).await;
        };
        tokio::select! { () = host => {}, () = both => {} }
    }
}

/// The tab an agent opens takes neither the focus nor a drag from the one a
/// person is in.
#[tokio::test]
async fn an_agents_new_tab_leaves_the_person_in_theirs() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let typed_in = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let new = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    titles(&context, [&typed_in, &new], ["false", "true"]).await;
    send(&context, &typed_in, CLICK).await;
    let new = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    titles(&context, [&typed_in, &new], ["true", "false"]).await;

    let held = context.open_tab(Some(&mouse_page())).await.unwrap();
    send(&context, &held, DriveInput::Down { at: AT, count: 1 }).await;
    let new = context.open_tab(Some(&mouse_page())).await.unwrap();
    let at = [90.0, 90.0];
    send(&context, &held, DriveInput::Move { at, pressed: true }).await;
    send(&context, &held, DriveInput::Up { at, count: 1 }).await;
    let dragged = "mousemove mousedown mousemove mouseup click";
    titles(&context, [&held, &new], [dragged, "none"]).await;
}

/// Counts the times it was hidden and shown again and its other sizes.
const REST_PAGE: &str = "data:text/html,<input><button onclick='alert()'>Ask</button><script>\
    let hidden = 0, shown = 0, sizes = 0, frames = 0;\
    addEventListener('resize', () => sizes++);\
    document.addEventListener('visibilitychange', () => document.hidden ? hidden++ : shown++);\
    (function draw() { frames++; requestAnimationFrame(draw); })();\
    setInterval(() => document.title = `${document.visibilityState} ${hidden} ${shown} ${sizes}`);\
    </script>";

/// #878: the page of a tab nobody uses goes to rest, and the next call wakes it
/// as it was. The person in another tab notices neither.
#[tokio::test]
async fn an_unused_tab_rests_until_its_next_call() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let person = context.open_tab(Some(&mouse_page())).await.unwrap();
    let resting = context.open_tab(Some(REST_PAGE)).await.unwrap();
    let snapshot = context.snapshot(&resting).await.unwrap().text;
    let field = ref_of(&snapshot, "textbox");
    context.fill(&resting, &field, "kept").await.unwrap();
    let long = Duration::from_secs(600);
    assert_eq!(context.freeze_idle(long).await.unwrap(), []);

    // A button that is down keeps the tab, and the drag, as they are.
    let down = DriveInput::Down { at: AT, count: 1 };
    send(&context, &person, down).await;
    let rested = context.freeze_idle(Duration::ZERO).await.unwrap();
    assert_eq!(rested, std::slice::from_ref(&resting));
    titles(&context, [&resting], ["hidden 1 0 0"]).await;
    assert_eq!(context.freeze_idle(Duration::ZERO).await.unwrap(), []);

    context.type_text(&resting, &field, " on").await.unwrap();
    titles(&context, [&resting], ["visible 1 1 0"]).await;
    let snapshot = context.snapshot(&resting).await.unwrap().text;
    assert!(snapshot.contains("kept on"), "{snapshot}");

    let at = [90.0, 90.0];
    send(&context, &person, DriveInput::Move { at, pressed: true }).await;
    send(&context, &person, DriveInput::Up { at, count: 1 }).await;
    let dragged = "mousemove mousedown mousemove mouseup click";
    titles(&context, [&person], [dragged]).await;

    // So does a dialog, and a pick.
    let button = ref_of(&snapshot, "button");
    let asked = context.click(&resting, &button).await;
    assert!(
        matches!(asked, Err(EngineError::DialogOpened(_))),
        "{asked:?}"
    );
    context.pick_start(&person).await.unwrap();
    assert_eq!(context.freeze_idle(Duration::ZERO).await.unwrap(), []);
    context.answer_dialog(&resting, true, None).await.unwrap();
    context.pick_cancel(&person).await.unwrap();
    assert_eq!(context.freeze_idle(Duration::ZERO).await.unwrap().len(), 2);
}

/// A page at rest that opens a dialog runs again once that is answered.
#[tokio::test]
async fn an_answered_dialog_wakes_its_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<script>document.onvisibilitychange = () => {\
        if (document.hidden) alert('Hidden');\
        document.title = document.visibilityState;\
        }</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    let rested = context.freeze_idle(Duration::ZERO).await.unwrap();
    assert_eq!(rested, std::slice::from_ref(&tab));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while context.dialog(&tab).await.unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "no dialog");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    context.answer_dialog(&tab, true, None).await.unwrap();
    title(&context, &tab, "visible").await;
}

/// A popup that asked for a small window keeps the size it got, and a page that
/// hangs goes to rest and wakes like another.
#[tokio::test]
async fn a_popup_and_a_hung_page_rest_too() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='open(``, ``, `width=200,height=150`)'>Open</button>\
        <button onclick='setTimeout(() => {\
            for (const t = Date.now() + 5000; Date.now() < t;);\
        }, 100)'>Hang</button>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let snapshot = context.snapshot(&opener).await.unwrap().text;
    let open = ref_of(&snapshot, r#"button "Open""#);
    context.click(&opener, &open).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let popup = loop {
        let tabs = context.list_tabs().await.unwrap();
        if let Some((popup, _)) = tabs.into_iter().find(|(id, _)| *id != opener) {
            break popup;
        }
        assert!(std::time::Instant::now() < deadline, "no popup");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Its window has its size by then.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let size = context.viewport(&popup).await.unwrap();

    let hang = ref_of(&snapshot, r#"button "Hang""#);
    context.click(&opener, &hang).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let began = std::time::Instant::now();
    let rested = context.freeze_idle(Duration::ZERO).await.unwrap();
    assert_eq!(rested, [opener.clone(), popup.clone()]);
    context.wake(&opener).await.unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "waited for the page"
    );
    assert_eq!(context.viewport(&popup).await.unwrap(), size);
}

/// A hand back cancels what the person composed with an empty composition. One
/// that comes late, also when the page got other input since, takes the focus
/// from no tab they went on to. Their own empty one takes the tab.
#[tokio::test]
async fn a_late_cancel_leaves_the_person_in_the_tab_they_went_on_to() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let left = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let typed_in = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let compose = |text: &str| DriveInput::Compose {
        text: text.into(),
        selection: None,
    };
    for since in [None, Some(CLICK), Some(DriveInput::Paste("kana".into()))] {
        send(&context, &left, CLICK).await;
        send(&context, &left, compose("kana")).await;
        if let Some(since) = since {
            send(&context, &left, since).await;
        }
        send(&context, &typed_in, CLICK).await;
        titles(&context, [&left, &typed_in], ["false", "true"]).await;
        context.undo(&left, &compose("")).await.unwrap();
        // Time for the focus to move.
        tokio::time::sleep(Duration::from_millis(300)).await;
        titles(&context, [&left, &typed_in], ["false", "true"]).await;
    }
    send(&context, &left, compose("")).await;
    titles(&context, [&left, &typed_in], ["true", "false"]).await;
}

/// #1180: the service cancels a composition that may never have begun.
#[tokio::test]
async fn a_cancel_with_nothing_composed_brings_no_tab_to_the_front() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let behind = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let shown = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    titles(&context, [&behind, &shown], ["false", "true"]).await;
    let cancel = DriveInput::Compose {
        text: String::new(),
        selection: None,
    };
    context.undo(&behind, &cancel).await.unwrap();
    // Time for the focus to move.
    tokio::time::sleep(Duration::from_millis(300)).await;
    titles(&context, [&behind, &shown], ["false", "true"]).await;
}

/// Controls of `keys-behind.html` with the key to press each with. The last one
/// opens a popup, and gets no second one when the key comes up.
const CONTROLS: [(&str, &str); 16] = [
    (r#"button "Plain""#, "Enter"),
    (r#"button "Plain""#, "Space"),
    (r#"button "Plain""#, "Shift+Enter"),
    (r#"button "Plain""#, "Alt+Enter"),
    (r#"button "Plain""#, "Meta+Enter"),
    (r#"button "Leaves""#, "Enter"),
    (r#"button "Prevents""#, "Enter"),
    (r#"button "Prevents""#, "Space"),
    (r#"button "Moves""#, "Enter"),
    (r#"button "Moves""#, "Space"),
    (r#"button "Later""#, "Enter"),
    (r#"button "Later""#, "Space"),
    (r#"checkbox "Check""#, "Enter"),
    (r#"checkbox "Check""#, "Space"),
    (r#"link "Link""#, "Enter"),
    (r#"button "Opens""#, "Enter"),
];
const PRESSED: &str = "plain plain plain plain plain leaves later later check link";

fn keys_page() -> String {
    let page = "/tests/keys-behind.html";
    format!("file://{}{page}", env!("CARGO_MANIFEST_DIR"))
}

/// Presses `controls` as an agent does.
async fn press_all(context: &FirefoxContext, tab: &TabId, controls: &[(&str, &str)]) {
    let page = context.snapshot(tab).await.unwrap().text;
    for (line, key) in controls {
        let (r, key) = (ref_of(&page, line), key.parse().unwrap());
        context.press(tab, Some(&r), &key).await.unwrap();
    }
}

/// #845: Firefox presses a button with a key and tells of a focus only in the tab
/// that has the focus. An agent's input gives it to its tab.
#[tokio::test]
async fn an_agents_keys_work_in_a_tab_behind_another() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let behind = context.open_tab(Some(&keys_page())).await.unwrap();
    let front = context.open_tab(Some(&keys_page())).await.unwrap();
    press_all(&context, &behind, &CONTROLS).await;
    let pressed = &format!("focus {PRESSED} opens opened refused");
    titles(&context, [&behind, &front], [pressed, ""]).await;
    press_all(&context, &front, &[(r#"textbox "Editor""#, "x")]).await;
    titles(&context, [&behind, &front], [pressed, r#""x""#]).await;
}

/// The same while a person types in another tab, whose page does not notice.
#[tokio::test]
async fn an_agents_keys_take_no_focus_from_a_person() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<input autofocus><script>\
        const got = []; for (const type of ['focus', 'blur', 'keydown', 'click'])\
        addEventListener(type, () => { got.push(type); document.title = got.join(` `) })\
        </script>";
    let typed_in = context.open_tab(Some(page)).await.unwrap();
    let behind = context.open_tab(Some(&keys_page())).await.unwrap();
    send(&context, &typed_in, CLICK).await;
    send(&context, &typed_in, DriveInput::Text("a".into())).await;
    let before = &context.tab_info(&typed_in).await.unwrap().title;
    assert!(before.ends_with("focus click keydown"), "{before}");
    let (opens, others) = CONTROLS.split_last().unwrap();
    press_all(&context, &behind, others).await;
    titles(&context, [&behind], [PRESSED]).await;
    send(&context, &typed_in, DriveInput::Text("b".into())).await;
    titles(&context, [&typed_in], [&format!("{before} keydown")]).await;
    press_all(&context, &behind, &[*opens]).await;
    let pressed = &format!("{PRESSED} opens opened refused");
    titles(&context, [&behind], [pressed]).await;

    // An agent acts in the person's tab again: they handed it back.
    press_all(&context, &typed_in, &[("textbox", "c")]).await;
    press_all(&context, &behind, &CONTROLS[..1]).await;
    titles(&context, [&behind], [&format!("{pressed} focus plain")]).await;
}

/// In a frame, too, the engine presses what Firefox would: a button, unless its
/// handler moves the focus out of the frame.
#[tokio::test]
async fn an_agents_key_presses_in_a_frame_unless_the_focus_leaves_it() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let persons = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    for (handler, behind_a_person, wanted) in [
        ("", false, "click up"),
        ("parent.field.focus()", false, ""),
        ("", true, "click up"),
        ("parent.field.focus()", true, ""),
    ] {
        let page = format!(
            "data:text/html,<input id=field><iframe srcdoc=\"<button onkeypress='{handler}' \
            onkeyup='event.key === `Enter` %26%26 parent.got(`up`)' \
            onclick='parent.got(`click`)'>Go</button>\"></iframe><script>\
            var got = (what) => document.title = `${{document.title}} ${{what}}`</script>"
        );
        let tab = context.open_tab(Some(&page)).await.unwrap();
        if behind_a_person {
            send(&context, &persons, CLICK).await;
        }
        let field = context.snapshot(&tab).await.unwrap().text;
        let field = ref_of(&field, "textbox");
        let (into, enter) = ("Tab".parse().unwrap(), "Enter".parse().unwrap());
        context.press(&tab, Some(&field), &into).await.unwrap();
        context.press(&tab, None, &enter).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        titles(&context, [&tab], [wanted]).await;
    }
    titles(&context, [&persons], ["true"]).await;
}

/// Of a person's click and an agent's key in two tabs at once, neither is lost or
/// doubled.
#[tokio::test]
async fn an_agents_key_and_a_persons_click_cross() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<button onclick='document.title = ++n'>Count</button>\
        <script>let n = 0</script>";
    let agents = context.open_tab(Some(page)).await.unwrap();
    let page = "data:text/html,<input><script>let n = 0;\
        onclick = (event) => { n += event.isTrusted };\
        setInterval(() => document.title = `${document.hasFocus()} ${n}`)</script>";
    let persons = context.open_tab(Some(page)).await.unwrap();
    let text = context.snapshot(&agents).await.unwrap().text;
    let (count, enter) = (ref_of(&text, "button"), "Enter".parse().unwrap());
    let text = context.snapshot(&persons).await.unwrap().text;
    let field = ref_of(&text, "textbox");
    for round in 1..=12_u64 {
        // Handed back: the agent's next key gives its tab the focus.
        context.click(&persons, &field).await.unwrap();
        let click = async {
            tokio::time::sleep(Duration::from_millis(round * 3)).await;
            send(&context, &persons, CLICK).await;
        };
        let (pressed, ()) = tokio::join!(context.press(&agents, Some(&count), &enter), click);
        pressed.unwrap();
        let (agents_got, persons_got) = (round.to_string(), format!("true {round}"));
        titles(&context, [&agents, &persons], [&agents_got, &persons_got]).await;
    }
}

/// A press that its deadline cuts short in a page that hangs: the next one waits
/// until its keys are up, and gets its own.
#[tokio::test]
async fn an_agents_next_key_waits_for_one_that_was_cut_short() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(Some(&keys_page())).await.unwrap();
    let text = context.snapshot(&tab).await.unwrap().text;
    let hangs = ref_of(&text, r#"button "Hangs""#);
    let shift = "Shift+Enter".parse().unwrap();
    let first = context.press(&tab, Some(&hangs), &shift);
    let cut = tokio::time::timeout(Duration::from_millis(1200), first).await;
    assert!(cut.is_err(), "{cut:?}");
    context.press(&tab, None, &shift).await.unwrap();
    let both = "hangs Enter-up Shift-up hangs Enter-up Shift-up";
    titles(&context, [&tab], [both]).await;
}

/// A dialog that the key opens leaves no key down, in front or behind a person's
/// tab, and the next key presses its control once.
#[tokio::test]
async fn an_agents_key_that_opens_a_dialog_is_over_with_it() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(Some(&keys_page())).await.unwrap();
    let persons = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let text = context.snapshot(&tab).await.unwrap().text;
    let asks = ref_of(&text, r#"button "Asks""#);
    for (key, pressed) in [
        ("Shift+Enter", "asks \"x\" focus plain"),
        (
            "Shift+Space",
            "asks \"x\" focus plain asks \"xx\" focus plain",
        ),
    ] {
        let cut = context
            .press(&tab, Some(&asks), &key.parse().unwrap())
            .await;
        let opened = matches!(cut, Err(EngineError::DialogOpened(_)));
        assert!(opened, "{key}: {cut:?}");
        context.answer_dialog(&tab, true, None).await.unwrap();
        press_all(&context, &tab, &[(r#"textbox "Editor""#, "x")]).await;
        press_all(&context, &tab, &CONTROLS[..1]).await;
        titles(&context, [&tab], [pressed]).await;
    }
    send(&context, &persons, CLICK).await;
    let shift = "Shift+Enter".parse().unwrap();
    let cut = context.press(&tab, Some(&asks), &shift).await;
    assert!(matches!(cut, Err(EngineError::DialogOpened(_))), "{cut:?}");
    context.answer_dialog(&tab, true, None).await.unwrap();
    press_all(&context, &tab, &[(r#"textbox "Editor""#, "x")]).await;
    let all = "asks \"x\" focus plain asks \"xx\" focus plain asks \"xxx\"";
    titles(&context, [&tab, &persons], [all, "true"]).await;
}

/// The rest of a click that a dialog cut short waits for the answer, and lands
/// in its own page.
#[tokio::test]
async fn a_click_a_dialog_cut_short_ends_in_its_own_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let asks = format!("{}?alert", mouse_page());
    let opener = context.open_tab(Some(&asks)).await.unwrap();
    let popup = popup_of(&context, &opener).await;
    let cut = context.drive(&opener, &CLICK).await.unwrap_err();
    assert!(matches!(cut, EngineError::DialogOpened(_)), "{cut:?}");
    send(&context, &popup, CLICK).await;
    context.answer_dialog(&opener, true, None).await.unwrap();
    titles(&context, [&opener, &popup], [CLICKED, CLICKED]).await;
}

/// A page that hangs takes the press of a click late. The button held in
/// another tab meanwhile stays there, and so do its moves.
#[tokio::test]
async fn a_late_press_takes_no_drag_from_another_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let busy = format!("{}?busy=2", mouse_page());
    let late = context.open_tab(Some(&busy)).await.unwrap();
    // Files share a process and would hang together.
    let page = include_str!("mouse-events.html").replace('\n', "%0A");
    let page = format!("data:text/html,{page}");
    let held = context.open_tab(Some(&page)).await.unwrap();
    let drag = async {
        let after = async |ms| tokio::time::sleep(Duration::from_millis(ms)).await;
        after(500).await;
        send(&context, &held, DriveInput::Down { at: AT, count: 1 }).await;
        // The late page hangs on its press now.
        after(900).await;
        let at = [54.0, 54.0];
        send(&context, &held, DriveInput::Move { at, pressed: true }).await;
        after(1200).await;
        send(&context, &held, DriveInput::Up { at, count: 1 }).await;
    };
    tokio::join!(send(&context, &late, CLICK), drag);
    let dragged = "mousemove mousedown mousemove mouseup click";
    titles(&context, [&late, &held], [CLICKED, dragged]).await;
}

/// A page whose title tells whether it has the focus. Its `h` key hangs it for a
/// second, 200 ms later.
const FOCUS_PAGE: &str = "data:text/html,<input><script>\
    setInterval(() => document.title = document.hasFocus());\
    onkeydown = (event) => event.key === 'h' && setTimeout(() => {\
        const until = Date.now() + 1000; while (Date.now() < until);\
    }, 200);\
    </script>";

/// The tab a person went on to keeps the focus when an input of theirs waited
/// for the page before, which was busy.
#[tokio::test]
async fn a_late_input_leaves_the_focus_in_the_next_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let earlier = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let next = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    send(&context, &earlier, CLICK).await;
    send(&context, &earlier, DriveInput::Text("h".into())).await;
    let click = async |tab, after| {
        tokio::time::sleep(Duration::from_millis(after)).await;
        send(&context, tab, CLICK).await
    };
    tokio::join!(click(&earlier, 400), click(&next, 600));
    titles(&context, [&earlier, &next], ["false", "true"]).await;
}

/// The same when the button left down in the tab before comes up late.
#[tokio::test]
async fn a_late_release_leaves_the_focus_in_the_next_tab() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let earlier = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    let next = context.open_tab(Some(FOCUS_PAGE)).await.unwrap();
    // From the person's window, and from the service.
    for undo in [false, true] {
        send(&context, &earlier, DriveInput::Down { at: AT, count: 1 }).await;
        titles(&context, [&earlier, &next], ["true", "false"]).await;
        send(&context, &next, CLICK).await;
        let at = [-1.0, -1.0];
        for input in [
            DriveInput::Move { at, pressed: true },
            DriveInput::Up { at, count: 0 },
        ] {
            let sent = match undo {
                true => context.undo(&earlier, &input).await,
                false => context.drive(&earlier, &input).await,
            };
            sent.unwrap();
        }
        titles(&context, [&earlier, &next], ["false", "true"]).await;
    }
}

/// A touchpad scrolls by fractions of a pixel.
#[tokio::test]
async fn small_scrolls_add_up() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<body style='height:5000px'><p id=n style='position:fixed'></p>\\
        <script>onscroll=()=>n.textContent='at '+Math.round(scrollY)</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    for _ in 0..40 {
        let wheel = DriveInput::Wheel([50.0, 50.0], [0.0, 0.25]);
        send(&context, &tab, wheel).await;
    }
    until(&context, &tab, "at 10").await;
}

#[tokio::test]
async fn text_with_a_line_break_submits_nothing() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<title>Form</title><body style='margin:0'>\
        <form onsubmit=\"document.title='Sent';return false\">\
        <input aria-label=Name style='width:200px;height:30px'></form>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    press(&context, &tab, [20.0, 15.0], 1).await;
    send(&context, &tab, DriveInput::Text("one\ntwo".into())).await;
    until(&context, &tab, "two").await;
    assert_eq!(context.tab_info(&tab).await.unwrap().title, "Form");
}

#[tokio::test]
async fn a_frame_of_another_origin_in_a_shadow_root_takes_edits_and_double_clicks() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<body style='margin:0'><div id=h></div><script>\
        h.attachShadow({mode:'open'}).innerHTML=\"<iframe style='border:0' \
        src='data:text/html,<body style=margin:0><input style=width:200px;height:30px>\
        <script>oncopy=()=>setTimeout(()=>{for(const t=Date.now()+700;Date.now()<t;);})<\\/script>'>\"</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    press(&context, &tab, [20.0, 15.0], 1).await;
    send(&context, &tab, DriveInput::Paste("framed".into())).await;
    send(&context, &tab, DriveInput::Key("Mod+A".parse().unwrap())).await;
    let copied = send(&context, &tab, DriveInput::Copy { cut: false }).await;
    assert_eq!(copied, Driven::Text("framed".into()));

    // A double-click selects the word there.
    send(&context, &tab, DriveInput::Text("one two".into())).await;
    press(&context, &tab, [12.0, 15.0], 1).await;
    press(&context, &tab, [12.0, 15.0], 2).await;
    let copied = send(&context, &tab, DriveInput::Copy { cut: false }).await;
    assert_eq!(copied, Driven::Text("one".into()));

    // Also while the frame, busy after each copy, takes long to answer.
    let copied = send(&context, &tab, DriveInput::Copy { cut: false }).await;
    assert_eq!(copied, Driven::Text("one".into()));
}

/// Serves `/page`, links to a `/204` and to a `/never` that gets no answer,
/// and `/slow`, a page whose image never comes.
async fn slow_server() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let body = match request.split(' ').nth(1) {
                    Some("/page") => {
                        "<body style='margin:0'><style>a, button {display: block; height: 40px}</style>\
                         <a href=/204>Nothing</a><a href=/never>Never</a>\
                         <button onclick=\"this.textContent += '!'\">Count</button>"
                    }
                    Some("/slow") => "<body>Slow<img src=/never>",
                    Some("/unfinished") => {
                        "<body style='margin:0'><style>a {display: block; height: 40px}</style>\
                         <a href=/204>Nothing</a><a href='data:text/html,x'>Blocked</a>\
                         <img src=/never>"
                    }
                    Some("/204") => "",
                    _ => return std::future::pending().await,
                };
                let status = if body.is_empty() {
                    "204 No Content"
                } else {
                    "200 OK"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    origin
}

/// Waits until the tab says it is `opening` another page and `loading`.
async fn loads(context: &FirefoxContext, tab: &TabId, opening: bool, loading: bool) {
    let wanted = (opening, loading);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let now = (
            context.opening(tab).await.unwrap(),
            context.loading(tab).await.unwrap(),
        );
        if now == wanted {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{now:?}, not {wanted:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_tab_knows_that_it_loads_and_a_person_can_stop_it() {
    let base = slow_server().await;
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = format!("{base}/page");
    let tab = context.open_tab(Some(&page)).await.unwrap();
    loads(&context, &tab, false, false).await;
    let click = |y| DriveInput::Click {
        at: [10.0, y],
        count: 1,
        extend: false,
    };

    // The page stays while the server says nothing, and takes no input.
    let started = std::time::Instant::now();
    let never = DriveInput::Navigate(format!("{base}/never"));
    send(&context, &tab, never).await;
    assert!(started.elapsed() < Duration::from_secs(5), "it waited");
    loads(&context, &tab, true, true).await;
    send(&context, &tab, click(100.0)).await;
    send(&context, &tab, DriveInput::Stop).await;
    loads(&context, &tab, false, false).await;
    send(&context, &tab, click(100.0)).await;
    let text = until(&context, &tab, "Count!").await;
    assert!(!text.contains("Count!!"), "{text}");

    // The same from a link; a newer load takes the place of the first.
    let started = std::time::Instant::now();
    send(&context, &tab, click(60.0)).await;
    loads(&context, &tab, true, true).await;
    let slow = DriveInput::Navigate(format!("{base}/slow"));
    send(&context, &tab, slow).await;
    assert!(started.elapsed() < Duration::from_secs(5), "it waited");
    loads(&context, &tab, false, true).await;
    until(&context, &tab, "Slow").await;
    send(&context, &tab, DriveInput::Stop).await;
    loads(&context, &tab, false, false).await;

    // A server without a page to show leaves the one there is.
    context.navigate(&tab, &page).await.unwrap();
    send(&context, &tab, click(10.0)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    loads(&context, &tab, false, false).await;
    send(&context, &tab, click(100.0)).await;
    until(&context, &tab, "Count!").await;

    // Nor does a page that cannot load count as loading.
    let refused = DriveInput::Navigate("http://127.0.0.1:1/".into());
    let _ = context.drive_popups(&tab, &refused).await;
    loads(&context, &tab, false, false).await;
}

/// A link stops the load of its page, also when no other page comes.
#[tokio::test]
async fn a_link_without_a_page_ends_the_load_of_its_own() {
    let base = slow_server().await;
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    for y in [20.0, 60.0] {
        let page = DriveInput::Navigate(format!("{base}/unfinished"));
        send(&context, &tab, page).await;
        until(&context, &tab, "Blocked").await;
        loads(&context, &tab, false, true).await;
        press(&context, &tab, [10.0, y], 1).await;
        loads(&context, &tab, false, false).await;
    }
}

/// A page with one link in each row of 40 pixels, and a button that counts its
/// presses in the title. `/away` redirects to another app.
async fn page_with_links(links: &[&str]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rows: String = links
        .iter()
        .map(|link| format!("<div style='height:40px'>{link}</div>"))
        .collect();
    let page = format!(
        "<title>0</title><style>body{{margin:0}}a{{display:block;height:40px}}\
         iframe{{border:0;height:40px}}</style>{rows}<button style='height:40px' \
         onclick='document.title = ++document.title'>Count</button>"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let page = page.clone();
            // #1200: Firefox also opens connections it sends nothing on.
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let response = if request[..read].starts_with(b"GET /away ") {
                    "HTTP/1.1 302 Found\r\nlocation: myapp://done?code=1\r\n\
                     content-length: 0\r\nconnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{page}",
                        page.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    origin
}

/// #1114: Firefox asked which app opens a mail address, in a dialog nobody saw,
/// and the tab waited for a page that never came.
#[tokio::test]
async fn a_link_to_another_app_leaves_the_tab_its_input() {
    // `mailto:` aside, Firefox asks only when there is an app for the link. So
    // the test runs itself again with one for `tel:`.
    const APPS: &str = "CLAST_TEST_APPS";
    let Some(apps) = std::env::var_os(APPS) else {
        let apps = tempfile::tempdir().unwrap();
        std::fs::create_dir(apps.path().join("applications")).unwrap();
        let called = apps.path().join("called");
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Caller\n\
             Exec=sh -c \"touch '{}'\" caller %u\nMimeType=x-scheme-handler/tel;\n",
            called.display()
        );
        std::fs::write(apps.path().join("applications/caller.desktop"), entry).unwrap();
        let default = "[Default Applications]\nx-scheme-handler/tel=caller.desktop\n";
        std::fs::write(apps.path().join("mimeapps.list"), default).unwrap();
        let test = "a_link_to_another_app_leaves_the_tab_its_input";
        let again = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture"])
            .env(APPS, apps.path())
            .env("XDG_CONFIG_HOME", apps.path())
            .env("XDG_DATA_HOME", apps.path())
            .kill_on_drop(true)
            .status();
        // The first run of all may download Firefox.
        let again = tokio::time::timeout(Duration::from_secs(300), again).await;
        assert!(again.expect("the test ends").unwrap().success());
        assert!(apps.path().join("done").exists(), "no test ran");
        return;
    };
    let apps = std::path::PathBuf::from(apps);
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let links = [
        ("<a href='mailto:a@a.test'>Mail</a>", "mailto"),
        ("<a href='tel:123'>Call</a>", "tel"),
        ("<a href='news:a.test'>News</a>", "news"),
        (
            "<iframe srcdoc=\"<style>body{margin:0}a{display:block;height:40px}</style>\
             <a href='sms:123'>Text</a>\"></iframe>",
            "sms",
        ),
        ("<a href='/away'>Redirect</a>", "myapp"),
        ("<a target='_blank' href='irc:a.test'>Tab</a>", "irc"),
    ];
    let origin = page_with_links(&links.map(|(link, _)| link)).await;
    let tab = context.open_tab(Some(&origin)).await.unwrap();
    let count = links.len() as f64 * 40.0 + 20.0;
    for (row, (link, scheme)) in links.into_iter().enumerate() {
        let wanted = format!("Not opened: a {scheme}: link. Links to other apps are off.");
        press(&context, &tab, [10.0, row as f64 * 40.0 + 20.0], 1).await;
        // A new tab stays empty, and has the message.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (last, told) = loop {
            let last = context.tab_ids().pop().unwrap();
            let console = context.console(&last).await.unwrap().entries;
            if let Some(told) = console.into_iter().find(|entry| entry.text == wanted) {
                break (last, told);
            }
            assert!(std::time::Instant::now() < deadline, "{link} logs nothing");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(told.level, Level::Warning);
        for tab in [&tab, &last] {
            assert!(!context.loading(tab).await.unwrap(), "{link}");
        }
        press(&context, &tab, [10.0, count], 1).await;
        title(&context, &tab, &(row + 1).to_string()).await;
    }
    assert_eq!(context.tab_ids().len(), 2);
    assert!(!apps.join("called").exists(), "the app started");
    std::fs::write(apps.join("done"), "").unwrap();
}

/// The bar Firefox tells of a refused popup in would resize the page.
/// #1148: Firefox does not follow a page's link to most `data:` addresses, and
/// does not say so.
#[tokio::test]
async fn a_link_to_a_data_address_leaves_the_tab_its_input() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let links = [
        "<a href='data:text/html,Blocked'>Page</a>",
        "<a href='data:image/gif,x'>Picture</a>",
    ];
    let origin = page_with_links(&links).await;
    let tab = context.open_tab(Some(&origin)).await.unwrap();
    press(&context, &tab, [10.0, 20.0], 1).await;
    loads(&context, &tab, true, true).await;
    loads(&context, &tab, false, false).await;
    press(&context, &tab, [10.0, 100.0], 1).await;
    title(&context, &tab, "1").await;
    press(&context, &tab, [10.0, 60.0], 1).await;
    title(&context, &tab, "(GIF Image)").await;

    context
        .navigate(&tab, "data:text/html,<title>Asked for</title>")
        .await
        .unwrap();
    let info = context.tab_info(&tab).await.unwrap();
    assert_eq!(info.title, "Asked for");
    loads(&context, &tab, false, false).await;

    // A step within a page brings none, and the next link is the page's again.
    let page = "data:text/html,<body style='margin:0'><a style='display:block;height:40px' \
        href='data:text/html,Blocked'>Page</a>";
    context.navigate(&tab, page).await.unwrap();
    context.navigate(&tab, &format!("{page}#x")).await.unwrap();
    press(&context, &tab, [10.0, 20.0], 1).await;
    loads(&context, &tab, true, true).await;
    loads(&context, &tab, false, false).await;
}

#[tokio::test]
async fn a_refused_popup_leaves_the_page_its_size() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<title>same size</title><script>\
                onresize = () => document.title = 'resized';\
                const refused = window.open('about:blank') === null;\
                document.write(refused ? 'refused' : 'opened')</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    until(&context, &tab, "refused").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let info = context.tab_info(&tab).await.unwrap();
    assert_eq!(info.title, "same size");
}

#[tokio::test]
async fn popups_in_frames_are_the_windows_to_show() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    frame_popups::popups_in_frames_are_the_windows_to_show(&context).await;
}

#[tokio::test]
async fn a_menu_pressed_in_a_busy_frame_opens_later() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let first = frame_popups::a_menu_pressed_in_a_busy_frame_opens_later(&context).await;
    // The press waits until the frame is armed: sent earlier, it can be handled
    // before the arming.
    assert!(matches!(first, Some(Popup::Select { .. })), "{first:?}");
}

/// What a dialog interrupts leaves a frame's menus as they were: an agent
/// opens them later.
#[tokio::test]
async fn a_dialog_in_a_frame_leaves_none_of_its_popups_closed() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let frame = "data:text/html,<body style='margin:0'><button style='width:100px;height:60px' \
                 onclick='alert(1)'>Ask</button>\
                 <input type=color style='display:block;width:100px;height:60px'>\
                 <script>addEventListener('click', (e) => setTimeout(() => \
                 top.postMessage(e.target.localName + (e.defaultPrevented ? ' kept,' : ' free,'), '*')))</script>";
    let page = format!(
        "data:text/html,<body style='margin:0'><iframe style='border:0' src=\"{}\"></iframe>\
         <script>onmessage = (e) => {{document.title += e.data}}</script>",
        frame.replace('<', "%3C")
    );
    let tab = context.open_tab(Some(&page)).await.unwrap();
    let click = DriveInput::Click {
        at: [20.0, 20.0],
        count: 1,
        extend: false,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    // Not into a frame that is not painted yet.
    while context.dialog(&tab).await.unwrap().is_none() {
        let _ = context.drive_popups(&tab, &click).await;
        assert!(std::time::Instant::now() < deadline, "no dialog");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    context.answer_dialog(&tab, true, None).await.unwrap();
    titled(&context, &tab, "button free,").await;
    // Not from a client that shows popups itself.
    let color = DriveInput::Click {
        at: [20.0, 90.0],
        count: 1,
        extend: false,
    };
    context.drive(&tab, &color).await.unwrap();
    titled(&context, &tab, "button free,input free,").await;
}

#[tokio::test]
async fn a_busy_frame_is_not_left_armed() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    frame_popups::a_busy_frame_is_not_left_armed(&context).await;
}

#[tokio::test]
async fn composed_text_shows_until_it_is_committed_or_cancelled() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = "data:text/html,<body style='margin:0'><input style='width:200px;height:40px' autofocus>\
               <p contenteditable style='margin:60px 0 0'>Edit </p>\
               <script>const root = document.documentElement;\
               new MutationObserver(() => {document.title = root.children.length})\
               .observe(root, {childList: true})</script>";
    let tab = context.open_tab(Some(url)).await.unwrap();
    let shot = || async {
        let shot = context.screenshot(&tab, &Area::Viewport).await.unwrap();
        shot.png
    };
    let compose = |text: &str| DriveInput::Compose {
        text: text.into(),
        selection: None,
    };
    for (at, name) in [([50.0, 20.0], "textbox"), ([10.0, 110.0], "Edit")] {
        press(&context, &tab, at, 1).await;
        send(&context, &tab, compose("かんじ")).await;
        let page = context.snapshot(&tab).await.unwrap().text;
        assert!(page.contains(name) && !page.contains("かんじ"), "{page}");
        let first = shot().await;
        send(&context, &tab, compose("漢字漢字漢字")).await;
        assert!(
            first != shot().await,
            "{name}: the text shown did not change"
        );
        send(&context, &tab, DriveInput::Text("漢字".into())).await;
        until(&context, &tab, "漢字").await;
    }
    // Cancelled: nothing stays in the page.
    press(&context, &tab, [50.0, 20.0], 1).await;
    send(&context, &tab, compose("ない")).await;
    titled(&context, &tab, "3").await;
    send(&context, &tab, compose("")).await;
    titled(&context, &tab, "2").await;
}

/// The preview follows its field, and goes when the text that ends the
/// composition is dropped because another page is on its way.
#[tokio::test]
async fn composed_text_follows_its_field_and_ends_with_a_dropped_commit() {
    let base = slow_server().await;
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    // The title: how many elements the root has, and for a third one whether
    // it shows and how far under the field it is.
    let url = "data:text/html,<body style='margin:0;height:5000px'>\
               <input style='display:block;margin-top:300px;width:200px;height:40px'><script>\
               const root = document.documentElement;\
               const tell = () => requestAnimationFrame(() => {\
                   const shown = root.children[2];\
                   const under = shown && Math.round(shown.getBoundingClientRect().top\
                       - document.querySelector('input').getBoundingClientRect().bottom);\
                   document.title = root.children.length\
                       + (shown ? ' ' + getComputedStyle(shown).visibility + ' ' + under : '');\
               });\
               new MutationObserver(tell).observe(root, {childList: true});\
               onscroll = () => {\
                   tell();\
                   if (scrollY > 900) setTimeout(() => {location.href = 'BASE/never'}, 500);\
               }</script>";
    let url = url.replace("BASE", &base);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    press(&context, &tab, [50.0, 320.0], 1).await;
    let compose = DriveInput::Compose {
        text: "kana".into(),
        selection: None,
    };
    send(&context, &tab, compose).await;
    titled(&context, &tab, "3 visible 0").await;
    let wheel = |dy| DriveInput::Wheel([400.0, 200.0], [0.0, dy]);
    send(&context, &tab, wheel(100.0)).await;
    titled(&context, &tab, "3 visible 0").await;
    send(&context, &tab, wheel(1000.0)).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let title = context.tab_info(&tab).await.unwrap().title;
        if title.starts_with("3 hidden") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{title}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The page itself leaves once it lies there, and gets no answer.
    loads(&context, &tab, true, true).await;
    send(&context, &tab, DriveInput::Text("kana".into())).await;
    titled(&context, &tab, "2").await;
}

/// How the tab's pick ended.
async fn pick_end(context: &FirefoxContext, tab: &TabId) -> TabEventKind {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut ends = context.pick_ends(tab).unwrap();
        if let Some(end) = ends.pop() {
            assert!(ends.is_empty(), "one result for a pick: {ends:?}, {end:?}");
            assert!(!context.picking(tab).await.unwrap());
            return end;
        }
        assert!(std::time::Instant::now() < deadline, "the pick did not end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_person_picks_an_element_and_the_page_gets_no_click() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = fixture("picked-heading.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();
    let remove = ref_of(&page.text, r#"button "Remove heading""#);

    // The heading, which no snapshot numbers, inside a link.
    context.pick_start(&tab).await.unwrap();
    let again = context.pick_start(&tab).await.unwrap_err();
    assert!(matches!(again, EngineError::Busy(_)), "{again}");
    let started = std::time::Instant::now();
    press(&context, &tab, [40.0, 25.0], 1).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a press the picker takes is not waited for: {:?}",
        started.elapsed()
    );
    let TabEventKind::Picked {
        r#ref: heading,
        bounds,
        revision,
        anchor,
        ..
    } = pick_end(&context, &tab).await
    else {
        panic!("the click did not pick");
    };
    assert_eq!(revision, page.revision);
    assert!(bounds.width > 100.0 && bounds.height > 10.0, "{bounds:?}");
    assert!(anchor.is_some_and(|a| a.contains("Count: 0")));
    let now = context.tab_info(&tab).await.unwrap();
    assert!(
        !now.url.contains('#'),
        "the link stays inactive: {}",
        now.url
    );
    let picked = context.snapshot_root(&tab, &heading).await.unwrap();
    assert!(picked.text.contains("Count: 0"), "{}", picked.text);
    context.click(&tab, &heading).await.unwrap();
    let now = context.tab_info(&tab).await.unwrap();
    assert!(now.url.ends_with('#'), "the link takes it: {}", now.url);

    // The button by the ref the snapshot gave it, with its click kept.
    context.pick_start(&tab).await.unwrap();
    let TabEventKind::Picked { r#ref, .. } = ({
        press(&context, &tab, [40.0, 58.0], 1).await;
        pick_end(&context, &tab).await
    }) else {
        panic!("the click did not pick");
    };
    assert_eq!(r#ref, remove);
    let page = context.snapshot(&tab).await.unwrap();
    assert!(page.text.contains("Count: 0"), "{}", page.text);
    assert!(context.console(&tab).await.unwrap().entries.is_empty());

    // The page takes input again.
    context.click(&tab, &remove).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();
    assert!(!page.text.contains("Count: 0"), "{}", page.text);
    let gone = context.click(&tab, &heading).await.unwrap_err();
    assert!(matches!(gone, EngineError::StaleRef(_)), "{gone}");
}

/// Each pick runs its own script, and the keys of the next one walk on from
/// what the last one picked.
#[tokio::test]
async fn walking_starts_at_the_last_pick() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = fixture("note-group.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let page = context.snapshot(&tab).await.unwrap();

    context.pick_start(&tab).await.unwrap();
    press(&context, &tab, [40.0, 76.0], 1).await;
    let end = pick_end(&context, &tab).await;
    let save = ref_of(&page.text, r#"button "Save""#);
    assert!(
        matches!(&end, TabEventKind::Picked { r#ref, extend: false, in_row: true, .. }
            if *r#ref == save),
        "{end:?}"
    );

    context.pick_start(&tab).await.unwrap();
    for key in ["ArrowRight", "Shift+Enter"] {
        send(&context, &tab, DriveInput::Key(key.parse().unwrap())).await;
    }
    let end = pick_end(&context, &tab).await;
    let archive = ref_of(&page.text, r#"button "Archive""#);
    assert!(
        matches!(&end, TabEventKind::Picked { r#ref, extend: true, .. } if *r#ref == archive),
        "{end:?}"
    );
}

/// A disabled button and a frame are picked like any element, and neither the
/// page, whose own listener is older than the pick, nor a page in a frame hears
/// of the press (#981, #751).
#[tokio::test]
async fn no_page_sees_the_click_that_picks() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = "data:text/html,<title>none</title><style>* { margin: 0 }\
        body > * { position: absolute; left: 0; width: 200px; height: 40px; border: 0 }</style>\
        <script>hear = (what) => document.title += ' ' + what;\
        for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click',\
        'auxclick', 'contextmenu']) addEventListener(type, () => hear(type), true);\
        onmessage = (e) => hear(e.data);</script>\
        <button id=off disabled style='top: 0'>off</button>\
        <iframe id=same style='top: 50px' srcdoc=\"<style>* { margin: 0 }</style>\
        <button style='width: 200px; height: 40px' onmousedown='parent.hear(1)'>in</button>\">\
        </iframe><iframe id=other style='top: 100px' src=\"data:text/html,<body\
        onmousedown='parent.postMessage(2, `*`)'>in\"></iframe>\
        <video id=film controls style='top: 150px'></video>\
        <button id=on style='top: 200px'>on</button>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    for (id, y) in [
        ("off", 20.0),
        ("same", 70.0),
        ("other", 120.0),
        ("film", 170.0),
        ("on", 220.0),
    ] {
        let at = [20.0, y];
        let click = vec![DriveInput::Click {
            at,
            count: 1,
            extend: false,
        }];
        let press = vec![
            DriveInput::Down { at, count: 1 },
            DriveInput::Up { at, count: 1 },
        ];
        for inputs in [click, press] {
            context.pick_start(&tab).await.unwrap();
            send(&context, &tab, DriveInput::RightClick { at }).await;
            for input in inputs {
                send(&context, &tab, input).await;
            }
            let end = pick_end(&context, &tab).await;
            let TabEventKind::Picked {
                anchor: Some(anchor),
                ..
            } = end
            else {
                panic!("{id}: {end:?}");
            };
            assert!(anchor.contains(&format!("\"{id}\"")), "{id}: {anchor}");
        }
    }
    titles(&context, [&tab], ["none"]).await;
    // The page has its clicks again.
    let at = [20.0, 70.0];
    send(
        &context,
        &tab,
        DriveInput::Click {
            at,
            count: 1,
            extend: false,
        },
    )
    .await;
    titles(&context, [&tab], ["none 1"]).await;
}

/// A press belongs to the pick it was made for: not to the page, not to the
/// next pick, and not to the page while another one is on its way.
#[tokio::test]
async fn a_press_stays_with_its_pick() {
    let base = slow_server().await;
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let page = format!("{base}/page");
    let tab = context.open_tab(Some(&page)).await.unwrap();
    loads(&context, &tab, false, false).await;
    let at = [10.0, 100.0];
    let down = || DriveInput::Down { at, count: 1 };
    let up = || DriveInput::Up { at, count: 1 };
    context.pick_start(&tab).await.unwrap();
    send(&context, &tab, down()).await;
    context.pick_cancel(&tab).await.unwrap();
    let end = pick_end(&context, &tab).await;
    assert_eq!(end, TabEventKind::PickCancelled);
    context.pick_start(&tab).await.unwrap();
    send(&context, &tab, up()).await;
    assert!(context.picking(&tab).await.unwrap(), "no pick gets it");

    // The page stays while the server says nothing.
    send(&context, &tab, down()).await;
    let never = DriveInput::Navigate(format!("{base}/never"));
    send(&context, &tab, never).await;
    loads(&context, &tab, true, true).await;
    send(&context, &tab, up()).await;
    let end = pick_end(&context, &tab).await;
    assert!(matches!(end, TabEventKind::Picked { .. }), "{end:?}");
    context.pick_start(&tab).await.unwrap();
    send(
        &context,
        &tab,
        DriveInput::Click {
            at,
            count: 1,
            extend: false,
        },
    )
    .await;
    let end = pick_end(&context, &tab).await;
    assert!(matches!(end, TabEventKind::Picked { .. }), "{end:?}");
    send(&context, &tab, DriveInput::Stop).await;
    loads(&context, &tab, false, false).await;
    let page = context.snapshot(&tab).await.unwrap().text;
    assert!(page.contains("\"Count\""), "{page}");
}

#[tokio::test]
async fn an_anchor_finds_its_element_in_a_later_document() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let load = async |body: &str| {
        let page = format!("data:text/html,<body style='margin:0'>{body}");
        context.navigate(&tab, &page).await.unwrap();
    };
    let plain = "<p style='margin:0'>Orders</p>";
    load(plain).await;
    context.pick_start(&tab).await.unwrap();
    press(&context, &tab, [20.0, 8.0], 1).await;
    let TabEventKind::Picked {
        r#ref: picked,
        anchor: Some(anchor),
        ..
    } = pick_end(&context, &tab).await
    else {
        panic!("the click did not pick");
    };
    let find = async || context.find_anchor(&tab, &anchor).await.unwrap();
    let lookup = async |anchor: &str| context.lookup_anchor(&tab, anchor).await;
    // The ref the pick gave it, while it is the same element.
    assert_eq!(find().await.as_ref(), Some(&picked));

    load(&format!("<div>New</div>{plain}")).await;
    let found = find().await.unwrap();
    assert_ne!(found, picked);
    let same = AnchorMatch::Found {
        r#ref: found.clone(),
    };
    assert_eq!(lookup(&anchor).await.unwrap(), same);
    let shown = context.snapshot_root(&tab, &found).await.unwrap().text;
    assert!(
        shown.contains("Orders") && !shown.contains("New"),
        "{shown}"
    );

    load(&plain.repeat(2)).await;
    assert_eq!(find().await, None);
    assert_eq!(lookup(&anchor).await.unwrap(), AnchorMatch::Ambiguous);
    let stale = context.snapshot_root(&tab, &found).await.unwrap_err();
    assert!(matches!(stale, EngineError::StaleRef(_)), "{stale}");
    load("<p>Other</p>").await;
    assert_eq!(find().await, None);
    assert_eq!(lookup(&anchor).await.unwrap(), AnchorMatch::Missing);
    let invalid = lookup("{").await.unwrap_err();
    assert!(matches!(invalid, EngineError::InvalidAnchor), "{invalid}");

    // No ref is left for it. A snapshot gives out 512, and a page holds 2048.
    load(&format!("{plain}{}", "<button></button>".repeat(2048))).await;
    for _ in 0..4 {
        context.snapshot(&tab).await.unwrap();
    }
    assert_eq!(find().await, None);
    let full = lookup(&anchor).await.unwrap_err();
    assert!(full.to_string().contains("too many"), "{full}");
}

#[tokio::test]
async fn a_pick_ends_with_escape_a_cancel_and_the_page() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    let url = fixture("counter.html");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let cancelled = |end| assert!(matches!(end, TabEventKind::PickCancelled), "{end:?}");

    context.pick_start(&tab).await.unwrap();
    send(&context, &tab, DriveInput::Key("Escape".parse().unwrap())).await;
    cancelled(pick_end(&context, &tab).await);

    context.pick_start(&tab).await.unwrap();
    context.pick_cancel(&tab).await.unwrap();
    cancelled(pick_end(&context, &tab).await);
    context.pick_cancel(&tab).await.unwrap();

    context.pick_start(&tab).await.unwrap();
    context
        .navigate(&tab, &fixture("picked-heading.html"))
        .await
        .unwrap();
    cancelled(pick_end(&context, &tab).await);
    context.navigate(&tab, &url).await.unwrap();

    // A start cut short anywhere leaves no pick and no overlay that takes a
    // click.
    let mut count = 0;
    for ms in [1, 2, 4, 8, 16] {
        let start = context.pick_start(&tab);
        if let Ok(started) = tokio::time::timeout(Duration::from_millis(ms), start).await {
            started.unwrap();
            context.pick_cancel(&tab).await.unwrap();
            cancelled(pick_end(&context, &tab).await);
        }
        assert!(!context.picking(&tab).await.unwrap());
        press(&context, &tab, [40.0, 90.0], 1).await;
        count += 1;
        until(&context, &tab, &format!("Count: {count}")).await;
        assert!(context.pick_ends(&tab).unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_pick_on_a_busy_page_ends_at_once_and_none_starts_behind_a_dialog() {
    let firefox = firefox().await;
    let context = firefox.create_context().await.unwrap();
    // Busy for 3 seconds after a scroll, which the picker leaves to the page.
    let page = "data:text/html,<body style='margin:0;height:3000px'>\
                <button style='width:100px;height:60px'\
                onclick=\"this.textContent = 'Clicked'\">Go</button><script>\
                addEventListener('wheel', () => setTimeout(() => {\
                const end = Date.now() %2B 3000; while (Date.now() < end); }, 50))</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    context.pick_start(&tab).await.unwrap();
    let wheel = DriveInput::Wheel([50.0, 200.0], [0.0, 1.0]);
    send(&context, &tab, wheel).await;
    loop {
        let read = tokio::time::timeout(Duration::from_millis(200), context.tab_info(&tab));
        if read.await.is_err() {
            break;
        }
    }
    let asked = std::time::Instant::now();
    context.pick_cancel(&tab).await.unwrap();
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "the cancel waited for the page: {:?}",
        asked.elapsed()
    );
    let end = pick_end(&context, &tab).await;
    assert!(matches!(end, TabEventKind::PickCancelled), "{end:?}");
    press(&context, &tab, [20.0, 20.0], 1).await;
    until(&context, &tab, "Clicked").await;

    let (tab, button) = asking(&context, "alert('Hi')").await;
    let clicked = context.click(&tab, &button).await;
    opened(&context, &tab, clicked).await;
    let refused = context.pick_start(&tab).await.unwrap_err();
    assert!(matches!(refused, EngineError::DialogOpen(_)), "{refused}");
    context.answer_dialog(&tab, true, None).await.unwrap();
    context.pick_start(&tab).await.unwrap();
}
