use std::slice::from_ref;
use std::time::Duration;

use clast_browser_engine::{Context, Engine, EngineError, TabEventKind};
use clast_browser_engine_webkit::{HiddenThrottling, StoreId, WebKitEngine, hidden_throttling};
use tokio::sync::broadcast::error::TryRecvError;

use super::{fixture_url, parity, ref_of};

pub(super) async fn exercise_tabs(engine: &WebKitEngine) {
    viewport_is_scoped_to_one_tab(engine).await;
    a_tab_gets_every_throttling_switch(engine).await;
    back_forward_and_reload_move_through_the_tabs_history(engine).await;
    fragment_history_preserves_the_document(engine).await;
    stop_interrupts_a_held_load(engine).await;
    a_persistent_store_keeps_cookies_until_removed(engine).await;
    a_blank_link_opens_a_listed_tab_that_names_its_opener(engine).await;
    a_page_opens_one_tab_per_click_and_none_on_load(engine).await;
    a_popup_that_loads_nothing_is_announced(engine).await;
}

async fn viewport_is_scoped_to_one_tab(engine: &WebKitEngine) {
    use clast_browser_engine::{Area, Capability, TabId, Viewport};

    async fn dimensions(context: &impl Context, tab: &TabId) -> (u32, u32) {
        let shot = context.screenshot(tab, &Area::Viewport).await.unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(shot.png));
        decoder.read_info().unwrap().info().size()
    }

    let context = engine.create_context().await.unwrap();
    let page = Some("data:text/html,<h1>Viewport</h1>");
    let tab = context.open_tab(page).await.unwrap();
    let other = context.open_tab(page).await.unwrap();
    let automatic = dimensions(&context, &tab).await;
    let size = Viewport::new(393, 852, 3.0);
    context.set_viewport(&tab, Some(size)).await.unwrap();
    assert!(engine.capabilities().contains(&Capability::SetViewport));
    assert_eq!(dimensions(&context, &tab).await, (1179, 2556));
    let report = "data:text/html,<script>document.write(\
                  [innerWidth,innerHeight,devicePixelRatio].join('x'))</script>";
    context.navigate(&tab, report).await.unwrap();
    let snapshot = context.snapshot(&tab).await.unwrap();
    assert!(snapshot.text.contains("393x852x3"), "{}", snapshot.text);
    assert_eq!(dimensions(&context, &other).await, automatic);
    context
        .set_viewport(&tab, Some(Viewport::new(640, 480, 1.0)))
        .await
        .unwrap();
    assert_eq!(dimensions(&context, &tab).await, (640, 480));
    context.set_viewport(&tab, None).await.unwrap();
    assert_eq!(dimensions(&context, &tab).await, automatic);
    println!("viewport_is_scoped_to_one_tab passed");
}

/// #534: a popup whose `javascript:` URL loads no document still sends one
/// update, which is how a host hears of it.
async fn a_popup_that_loads_nothing_is_announced(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let mut updates = context.tab_updates();
    let page =
        "data:text/html,<button onclick=\"window.open('javascript:void(0)')\">Open blank</button>";
    let opener = context.open_tab(Some(page)).await.unwrap();
    let snapshot = context.snapshot(&opener).await.unwrap();
    let line = snapshot
        .text
        .lines()
        .find(|l| l.contains("Open blank"))
        .unwrap();
    context.click(&opener, ref_of(line)).await.unwrap();
    let (popup, metadata) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (tab, metadata) = updates.recv().await.unwrap();
            if tab != opener {
                return (tab, metadata);
            }
        }
    })
    .await
    .expect("the popup sends an update");
    assert_eq!(metadata.info.opener.as_ref(), Some(&opener), "{metadata:?}");
    assert!(
        context
            .list_tabs()
            .await
            .unwrap()
            .iter()
            .any(|(t, _)| *t == popup),
        "the popup is listed"
    );
    println!("a_popup_that_loads_nothing_is_announced passed");
}

/// Polls the context's tabs until `done` accepts them or 10 s passed.
async fn tabs_until(
    context: &impl Context,
    done: impl Fn(&[(clast_browser_engine::TabId, clast_browser_engine::TabInfo)]) -> bool,
) -> Vec<(clast_browser_engine::TabId, clast_browser_engine::TabInfo)> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let tabs = context.list_tabs().await.unwrap();
        if done(&tabs) || std::time::Instant::now() >= deadline {
            return tabs;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// #534: a `target="_blank"` link a click follows opens a listed tab that
/// names its opener, with `noopener` too.
async fn a_blank_link_opens_a_listed_tab_that_names_its_opener(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let opener = context
        .open_tab(Some(&fixture_url("popup-link.html")))
        .await
        .unwrap();
    let page = context.snapshot(&opener).await.unwrap();
    for (link, url, count) in [
        ("Open in a new tab", "popup-target.html", 2),
        ("Open without opener", "popup-target.html?noopener", 3),
    ] {
        let line = page.text.lines().find(|l| l.contains(link)).unwrap();
        context.click(&opener, ref_of(line)).await.unwrap();
        let tabs = tabs_until(&context, |tabs| {
            tabs.iter().any(|(_, info)| info.url.ends_with(url))
        })
        .await;
        assert_eq!(tabs.len(), count, "{link}: {tabs:?}");
        let (popup, info) = tabs.iter().find(|(_, i)| i.url.ends_with(url)).unwrap();
        assert_eq!(info.opener.as_ref(), Some(&opener), "{link}: {info:?}");
        assert_eq!(tabs[0].1.opener, None, "{tabs:?}");
        let snapshot = context.snapshot(popup).await.unwrap();
        assert!(snapshot.text.contains("Inside popup"), "{snapshot:?}");
    }
    println!("a_blank_link_opens_a_listed_tab_that_names_its_opener passed");
}

/// #534: a page opens no tab without a click, and one click opens one. Each
/// refused attempt is reported on the tab that made it (#596), up to a few a
/// second.
async fn a_page_opens_one_tab_per_click_and_none_on_load(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let mut events = context.events().unwrap();
    let mut refused = async || {
        let mut tabs = Vec::new();
        // Longer than a report takes, so that one too many shows.
        tokio::time::sleep(Duration::from_millis(500)).await;
        loop {
            match events.try_recv() {
                Ok(event) if event.kind == TabEventKind::PopupRefused => tabs.push(event.tab),
                Ok(_) => {}
                Err(TryRecvError::Empty) => return tabs,
                Err(error) => panic!("{error}"),
            }
        }
    };
    let opener = context
        .open_tab(Some(&fixture_url("popup-on-load.html")))
        .await
        .unwrap();
    let page = context.snapshot(&opener).await.unwrap();
    let line = page.text.lines().find(|l| l.contains("Open two")).unwrap();
    assert_eq!(refused().await, from_ref(&opener), "the window on load");
    context.click(&opener, ref_of(line)).await.unwrap();
    let tabs = tabs_until(&context, |tabs| {
        tabs.iter().any(|(_, info)| info.url.ends_with("?one"))
    })
    .await;
    assert!(
        tabs.iter().any(|(_, i)| i.url.ends_with("?one")),
        "{tabs:?}"
    );
    // The second open and the one on load would have come by now.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let urls: Vec<_> = context
        .list_tabs()
        .await
        .unwrap()
        .into_iter()
        .map(|(_, info)| info.url.rsplit('/').next().unwrap().to_owned())
        .collect();
    assert_eq!(urls, ["popup-on-load.html", "popup-target.html?one"]);
    assert_eq!(
        refused().await,
        from_ref(&opener),
        "the click's second window"
    );

    // `noopener` gives the page no window for a tab that did open.
    let page = "data:text/html,<button onclick=\"open('about:blank', '', 'noopener')\">Open</button>\
                <p id=p></p><script>p.textContent = open.name + ' ' + open</script>";
    let quiet = context.open_tab(Some(page)).await.unwrap();
    let page = context.snapshot(&quiet).await.unwrap().text;
    // The page's `open` is wrapped. It keeps its name and calls itself native,
    // though not by that name.
    assert!(page.contains("open function "), "{page}");
    assert!(page.contains("{ [native code] }"), "{page}");
    let line = page.lines().find(|l| l.contains("button")).unwrap();
    context.click(&quiet, ref_of(line)).await.unwrap();
    assert_eq!(tabs_until(&context, |tabs| tabs.len() == 4).await.len(), 4);
    assert_eq!(refused().await, [], "a tab that opened");

    // A page that never stops trying is reported for as long, but slowly.
    let page = "data:text/html,<script>const many = () => { for (let i = 0; i < 1000; i++) \
                open('about:blank') }; many(); setInterval(many, 10)</script>";
    let many = context.open_tab(Some(page)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let reported = refused().await;
    context.close_tab(&many).await.unwrap();
    assert!(
        (6..=25).contains(&reported.len()) && reported.iter().all(|tab| *tab == many),
        "{} reports in about 3 s",
        reported.len()
    );
    refused().await;
    assert_eq!(context.list_tabs().await.unwrap().len(), 4);

    // `noopener` gives it none for a frame that it reused either.
    let page = "data:text/html,<p id=p></p>\
                <iframe name=report onload=\"p.textContent += 'loaded '\"></iframe>\
                <script>open('data:text/html,Report', 'report', 'noopener')</script>";
    context.navigate(&quiet, page).await.unwrap();
    assert_eq!(refused().await, [], "a frame that was reused");
    let page = context.snapshot(&quiet).await.unwrap().text;
    assert!(
        page.contains("loaded loaded"),
        "the frame's own load and the call's: {page}"
    );
    let page = "data:text/html,<script>open('about:blank', 'nobody', 'noopener=0'); \
                open('about:blank', '_blank', null)</script>";
    context.navigate(&quiet, page).await.unwrap();
    assert_eq!(refused().await, [quiet.clone(), quiet.clone()], "no frame");

    // A page that rewrites its document takes the listeners of its window.
    let page = "data:text/html,<script>onload = () => setTimeout(() => { document.open(); \
                document.write('Rewritten'); document.close(); open('about:blank') })</script>";
    context.navigate(&quiet, page).await.unwrap();
    assert_eq!(refused().await, from_ref(&quiet), "in a rewritten document");

    // `document.open` opens a window past the wrapper, which hides nothing.
    let page = "data:text/html,<button onclick=\"document.open('about:blank', '_blank', '')\">\
                Open</button>";
    context.navigate(&quiet, page).await.unwrap();
    let page = context.snapshot(&quiet).await.unwrap().text;
    let line = page.lines().find(|l| l.contains("button")).unwrap();
    context.click(&quiet, ref_of(line)).await.unwrap();
    let page = "data:text/html,<script>open('about:blank')</script>";
    context.navigate(&quiet, page).await.unwrap();
    assert_eq!(refused().await, [quiet], "after document.open");
    assert_eq!(context.list_tabs().await.unwrap().len(), 5);

    // A refused window leaves the page's own navigation alone.
    let leaving = context
        .open_tab(Some(&fixture_url("popup-form-while-leaving.html")))
        .await
        .unwrap();
    let tabs = tabs_until(&context, |tabs| {
        tabs.iter()
            .any(|(_, info)| info.url.ends_with("other.html"))
    })
    .await;
    let (left, _) = tabs.last().unwrap();
    assert!(
        *left == leaving && tabs[5].1.url.ends_with("other.html"),
        "{tabs:?}"
    );
    println!("a_page_opens_one_tab_per_click_and_none_on_load passed");
}

/// Fails when a macOS update drops or changes a WebKit switch;
/// `hidden_host` times what the switches do to a covered page.
async fn a_tab_gets_every_throttling_switch(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    context.open_tab(None).await.unwrap();
    assert_eq!(hidden_throttling(), HiddenThrottling::Full);
    println!("a_tab_gets_every_throttling_switch passed");
}

async fn back_forward_and_reload_move_through_the_tabs_history(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let counter = fixture_url("counter.html");
    let other = fixture_url("other.html");
    let tab = context.open_tab(Some(&counter)).await.unwrap();
    let first = context.tab_info(&tab).await.unwrap();
    assert!(!first.can_go_back && !first.can_go_forward, "{first:?}");
    assert!(matches!(
        context.back(&tab).await,
        Err(EngineError::NavigationFailed(message)) if message == "no history entry"
    ));

    context.navigate(&tab, &other).await.unwrap();
    let second = context.tab_info(&tab).await.unwrap();
    assert!(second.can_go_back && !second.can_go_forward, "{second:?}");
    context.back(&tab).await.unwrap();
    let back = context.tab_info(&tab).await.unwrap();
    assert_eq!(
        (back.url.as_str(), back.title.as_str()),
        (counter.as_str(), "Counter")
    );
    assert!(back.can_go_forward && !back.can_go_back, "{back:?}");
    assert_eq!(back.revision, second.revision + 1);
    context.forward(&tab).await.unwrap();
    let forward = context.tab_info(&tab).await.unwrap();
    assert_eq!(forward.url, other);
    assert_eq!(forward.revision, back.revision + 1);
    assert!(matches!(
        context.forward(&tab).await,
        Err(EngineError::NavigationFailed(message)) if message == "no history entry"
    ));
    assert_eq!(
        context.tab_info(&tab).await.unwrap().revision,
        forward.revision
    );

    context.back(&tab).await.unwrap();
    let before = context.snapshot(&tab).await.unwrap();
    let button = before
        .text
        .lines()
        .find(|line| line.contains("Add one"))
        .unwrap();
    context.click(&tab, ref_of(button)).await.unwrap();
    assert!(
        context
            .snapshot(&tab)
            .await
            .unwrap()
            .text
            .contains("Count: 1")
    );
    context.reload(&tab).await.unwrap();
    let reloaded = context.snapshot(&tab).await.unwrap();
    assert_eq!(reloaded.revision, before.revision + 1);
    assert_eq!(reloaded.url, counter);
    assert!(reloaded.text.contains("Count: 0"));
    println!("back_forward_and_reload_move_through_the_tabs_history passed");
}

/// #920: the same parity fixtures and expectations the Chromium engine runs.
pub(super) async fn snapshots_read_and_act_like_every_other_engine(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    parity::assert_parity("webkit", &context, fixture_url).await;
    // A scope never shows what the full snapshot hides: a light-DOM button
    // no slot takes is not rendered, so scoping to it yields no ref.
    let tab = context
        .open_tab(Some(&fixture_url("parity/shadow.html")))
        .await
        .unwrap();
    let unslotted = context
        .locate(&tab, "#unslotted")
        .await
        .expect("locate the unslotted button")
        .expect("the unslotted button exists")
        .r#ref;
    let scoped = context.snapshot_root(&tab, &unslotted).await.unwrap();
    assert!(!scoped.text.contains("[ref="), "{}", scoped.text);
    println!("snapshots_read_and_act_like_every_other_engine passed");
}

async fn fragment_history_preserves_the_document(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let url = fixture_url("tall.html");
    let fragment = format!("{url}#later");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let revision = context.tab_info(&tab).await.unwrap().revision;
    context.navigate(&tab, &fragment).await.unwrap();
    for (forward, expected) in [(false, url), (true, fragment)] {
        let step = async {
            if forward {
                context.forward(&tab).await
            } else {
                context.back(&tab).await
            }
        };
        tokio::time::timeout(Duration::from_secs(4), step)
            .await
            .expect("fragment history waited for a new document")
            .unwrap();
        let info = context.tab_info(&tab).await.unwrap();
        assert_eq!((info.url, info.revision), (expected, revision));
        assert_eq!((info.can_go_back, info.can_go_forward), (forward, !forward));
    }
    println!("fragment_history_preserves_the_document passed");
}

async fn stop_interrupts_a_held_load(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let initial = fixture_url("counter.html");
    let tab = context.open_tab(Some(&initial)).await.unwrap();
    let before = context.tab_info(&tab).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held = format!("http://{}/held", listener.local_addr().unwrap());
    let (navigation, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(context.navigate(&tab, &held), async {
            let (_stream, _) = listener.accept().await.unwrap();
            context.stop(&tab).await.unwrap();
        })
    })
    .await
    .expect("stop waited for the held load");
    assert!(matches!(
        navigation,
        Err(EngineError::NavigationFailed(message)) if message == "load stopped"
    ));
    let after = context.tab_info(&tab).await.unwrap();
    assert_eq!((after.url, after.revision), (initial, before.revision));
    context.reload(&tab).await.unwrap();
    println!("stop_interrupts_a_held_load passed");
}

/// A persistent store keeps a cookie for the next context in it, and only
/// for that store; removing the store deletes the cookie.
async fn a_persistent_store_keeps_cookies_until_removed(engine: &WebKitEngine) {
    if !objc2::available!(macos = 14.0) {
        println!("skipped a_persistent_store_keeps_cookies_until_removed (macOS 14 or later)");
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..n]).into_owned();
            let cookie = request
                .lines()
                .find_map(|l| l.strip_prefix("Cookie: "))
                .unwrap_or("none")
                .to_owned();
            let set = if request.starts_with("GET /set ") {
                "Set-Cookie: login=kept; Max-Age=3600; Path=/\r\n"
            } else {
                ""
            };
            let body = format!("<title>Cookie</title><p>cookie {cookie}</p>");
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{set}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    let store = StoreId::parse(&format!("{:032x}", std::process::id() as u128 + 1)).unwrap();
    let other =
        StoreId::parse(&format!("{:032x}", u128::MAX - std::process::id() as u128)).unwrap();
    let cookie_in = |store: Option<StoreId>, path: &'static str| {
        let url = format!("{base}{path}");
        async move {
            let context = match store {
                Some(store) => engine.create_context_in(store).await.unwrap(),
                None => engine.create_context().await.unwrap(),
            };
            let tab = context.open_tab(Some(&url)).await.unwrap();
            let text = context.snapshot(&tab).await.unwrap().text;
            context.close_tab(&tab).await.unwrap();
            text
        }
    };
    cookie_in(Some(store), "/set").await;
    let kept = cookie_in(Some(store), "/read").await;
    assert!(kept.contains("cookie login=kept"), "{kept}");
    let elsewhere = cookie_in(Some(other), "/read").await;
    assert!(elsewhere.contains("cookie none"), "{elsewhere}");
    let ephemeral = cookie_in(None, "/read").await;
    assert!(ephemeral.contains("cookie none"), "{ephemeral}");
    engine.remove_store(store).await.unwrap();
    let removed = cookie_in(Some(store), "/read").await;
    assert!(removed.contains("cookie none"), "{removed}");
    engine.remove_store(store).await.unwrap();
    engine.remove_store(other).await.unwrap();
    server.abort();
    println!("a_persistent_store_keeps_cookies_until_removed passed");
}
