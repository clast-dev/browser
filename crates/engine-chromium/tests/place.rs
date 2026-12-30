//! #624: a tab of a test workspace is in another timezone, language and
//! location from its first request on, and no other tab is.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{
    Context, DeviceEmulation, Engine, PageScriptValue, SetupItem, TabId, TestSetup, UserAgent,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The `accept-language` header of each request, with its path.
type Languages = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// The hour of one instant, the timezone and language of `Intl`, and that of
/// `navigator`.
const SAYS: &str = "[new Date(Date.UTC(2026, 0, 15, 12)).getHours(), \
    Intl.DateTimeFormat().resolvedOptions().timeZone, \
    Intl.DateTimeFormat().resolvedOptions().locale, navigator.language].join(' ')";
const ASKS: &str = "new Promise((done) => navigator.geolocation.getCurrentPosition( \
    ({ coords: c }) => done([c.latitude, c.longitude, c.accuracy].join(' ')), \
    (e) => done('error ' + e.code), { timeout: 5000 }))";
const TOKYO: &str = "21 Asia/Tokyo de-DE de-DE";

/// `localhost` and `127.0.0.1` are different sites.
async fn serve() -> (u16, Languages) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let languages = Languages::default();
    let log = languages.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let language = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(": ")?;
                    name.eq_ignore_ascii_case("accept-language")
                        .then(|| value.to_owned())
                });
                log.lock().unwrap().push((path.to_owned(), language));
                let script = "text/javascript";
                let (kind, body) = match path {
                    "/worker.js" => (script, format!("postMessage({SAYS})")),
                    "/nested.js" => (script, format!("postMessage({SAYS})")),
                    // Says what its first script and a worker of it found.
                    "/frame" => (
                        "text/html",
                        format!(
                            "<script>parent.postMessage({{ frame: {SAYS} }}, '*');\
                             new Worker('/nested.js').onmessage = (e) =>\
                             parent.postMessage({{ nested: e.data }}, '*');\
                             onmessage = () => parent.postMessage({SAYS}, '*')</script>"
                        ),
                    ),
                    "/parts" => (
                        "text/html",
                        format!(
                            "<script>window.found = {{ page: {SAYS} }};\
                             window.all = new Promise((done) => {{\
                             const add = (more) => {{ Object.assign(found, more);\
                             if (Object.keys(found).length === 4) done(JSON.stringify(found)) }};\
                             onmessage = (e) => add(e.data);\
                             new Worker('/worker.js').onmessage = (e) => add({{ worker: e.data }})\
                             }})</script><iframe src='http://localhost:{port}/frame'></iframe>"
                        ),
                    ),
                    _ => (
                        "text/html",
                        format!(
                            "<title>x</title><script>window.first = {SAYS};\
                             window.position = {ASKS}</script>\
                             <button onclick=\"window.open('/popup')\">open</button>"
                        ),
                    ),
                };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                     cache-control: no-store\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (port, languages)
}

fn asked_in(languages: &Languages, path: &str) -> Option<String> {
    let languages = languages.lock().unwrap();
    let last = languages.iter().rev().find(|(p, _)| p == path);
    last.unwrap_or_else(|| panic!("no request for {path}"))
        .1
        .clone()
}

/// With `isolate_sites` a frame of another site has a renderer, and so a
/// session, of its own.
async fn launch(isolate_sites: bool) -> (Chromium, ChromiumContext) {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        adopt_popups: true,
        isolate_sites,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    (chromium, context)
}

async fn change(
    context: &ChromiumContext,
    tab: &TabId,
    change: SetupChange,
) -> Result<TestSetup, String> {
    context.change_setup(tab, change).await.unwrap()
}

/// Adds the item and answers its id.
async fn add(context: &ChromiumContext, tab: &TabId, item: Value) -> String {
    let item = serde_json::from_value::<SetupItem>(item).unwrap();
    let changed = change(context, tab, SetupChange::Add(item)).await.unwrap();
    changed.added.unwrap_or_default()
}

async fn remove(context: &ChromiumContext, tab: &TabId, id: &str) {
    let gone = SetupChange::Remove(Some(id.to_owned()));
    change(context, tab, gone).await.unwrap();
}

async fn read(context: &ChromiumContext, tab: &TabId, source: &str) -> String {
    let within = Duration::from_secs(10);
    match context.run_page_script(tab, source, within).await.unwrap() {
        (_, PageScriptValue::Returned(Value::String(said))) => said,
        other => panic!("{source}: {other:?}"),
    }
}

/// Opens the popup of the page's button. Answers its tab once the page is
/// there: a script is refused while it loads.
async fn open_popup(context: &ChromiumContext, tab: &TabId) -> TabId {
    let button = context.locate(tab, "button").await.unwrap().unwrap().r#ref;
    let before = context.tab_ids().await;
    context.click(tab, &button).await.unwrap();
    let mut last = None;
    for _ in 0..200 {
        context.settle_popups().await.unwrap();
        if let Some(popup) = context.tab_ids().await.difference(&before).next() {
            let page = context.snapshot(popup).await.map(|page| page.text);
            if page.as_ref().is_ok_and(|text| text.contains("button")) {
                return popup.clone();
            }
            last = Some(page);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no popup with its page: {last:?}");
}

#[tokio::test]
async fn a_tab_is_elsewhere_from_its_first_request() {
    is_elsewhere(false).await;
}

#[tokio::test]
async fn a_tab_with_isolated_frames_is_elsewhere_from_its_first_request() {
    is_elsewhere(true).await;
}

async fn is_elsewhere(isolate_sites: bool) {
    let (port, languages) = serve().await;
    let (_chromium, context) = launch(isolate_sites).await;
    let here = format!("http://127.0.0.1:{port}/parts");
    let (tab, other) = (
        context.open_tab(None).await.unwrap(),
        context.open_tab(None).await.unwrap(),
    );
    let all = async |tab| -> Value {
        context.navigate(tab, &here).await.unwrap();
        serde_json::from_str(&read(&context, tab, "window.all").await).unwrap()
    };
    let own = all(&other).await;
    let own_header = asked_in(&languages, "/parts");
    context.close_tab(&other).await.unwrap();

    add(&context, &tab, json!({ "timezone": "Asia/Tokyo" })).await;
    let language = add(&context, &tab, json!({ "language": "de-DE" })).await;
    let said = all(&tab).await;
    for part in ["page", "worker", "frame", "nested"] {
        assert_eq!(said[part], TOKYO, "{part}: {said}");
        assert_ne!(own[part], TOKYO);
    }
    for path in ["/parts", "/worker.js", "/frame", "/nested.js"] {
        let header = asked_in(&languages, path);
        assert_eq!(header.as_deref(), Some("de-DE,de;q=0.9"), "{path}");
    }

    // Each on its own, also in the page that is open and in its frame, which
    // hears of it a moment later.
    let zone = add(&context, &tab, json!({ "timezone": "America/New_York" })).await;
    let new_york = "7 America/New_York de-DE de-DE";
    assert_eq!(read(&context, &tab, SAYS).await, new_york);
    let ask = "new Promise((done) => {
        onmessage = (e) => done(e.data); frames[0].postMessage(0, '*') })";
    let hears = async {
        while read(&context, &tab, ask).await != new_york {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let heard = tokio::time::timeout(Duration::from_secs(5), hears).await;
    heard.expect("the frame has the new timezone");
    let again = add(&context, &tab, json!({ "timezone": "America/New_York" })).await;
    assert_ne!(again, zone);
    let zone = again;
    let listed = change(&context, &tab, SetupChange::List).await.unwrap();
    assert_eq!(listed.items[1].id, zone);
    let listed: Vec<_> = listed.items.iter().map(|i| i.value.as_deref()).collect();
    assert_eq!(listed, [Some("de-DE"), Some("America/New_York")]);
    remove(&context, &tab, &language).await;
    let said = all(&tab).await;
    assert_eq!(asked_in(&languages, "/parts"), own_header);
    let new_york = own["page"].as_str().unwrap().split(' ').skip(2);
    let new_york = format!("7 America/New_York {}", Vec::from_iter(new_york).join(" "));
    for part in ["page", "worker", "frame", "nested"] {
        assert_eq!(said[part], *new_york, "{part}: {said}");
    }
    remove(&context, &tab, &zone).await;
    assert_eq!(read(&context, &tab, SAYS).await, own["page"]);
    assert_eq!(all(&tab).await, own);
}

/// The other tab is open all along, with a page of the same site.
#[tokio::test]
async fn a_tab_with_a_place_leaves_an_open_tab_as_it_was() {
    let (port, languages) = serve().await;
    let (_chromium, context) = launch(false).await;
    let here = format!("http://127.0.0.1:{port}/");
    let other = context.open_tab(Some(&here)).await.unwrap();
    let own = read(&context, &other, "window.first").await;
    let own_header = asked_in(&languages, "/");
    let tab = context.open_tab(Some(&here)).await.unwrap();
    add(&context, &tab, json!({ "timezone": "Asia/Tokyo" })).await;
    add(&context, &tab, json!({ "language": "de-DE" })).await;
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(read(&context, &tab, "window.first").await, TOKYO);
    assert_eq!(read(&context, &other, SAYS).await, own);
    context.reload(&other).await.unwrap();
    assert_eq!(read(&context, &other, "window.first").await, own);
    assert_eq!(asked_in(&languages, "/"), own_header);

    // A popup shares its opener's process: its own would be the opener's too.
    let popup = open_popup(&context, &tab).await;
    for item in [
        json!({ "timezone": "Europe/Paris" }),
        json!({ "language": "fr-FR" }),
    ] {
        let add = SetupChange::Add(serde_json::from_value(item).unwrap());
        let why = change(&context, &popup, add).await.unwrap_err();
        assert!(why.contains(&tab.0), "{why}");
    }
    let listed = change(&context, &popup, SetupChange::List).await.unwrap();
    assert!(listed.items.is_empty(), "{listed:?}");
    assert_eq!(read(&context, &tab, SAYS).await, TOKYO);
}

#[tokio::test]
async fn a_page_hears_of_a_location_only_with_permission_and_never_of_the_real_one() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch(false).await;
    let origin = format!("http://127.0.0.1:{port}");
    let here = format!("{origin}/");
    let tab = context.open_tab(None).await.unwrap();
    let other = context.open_tab(Some(&here)).await.unwrap();
    let permit =
        |state: &str| json!({ "location_permission": { "origin": origin, "state": state } });
    let denied = "error 1";
    let nowhere = "error 2";
    let berlin = json!({ "latitude": 52.52, "longitude": 13.405, "accuracy": 25 });
    let id = add(&context, &tab, json!({ "location": berlin })).await;
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(read(&context, &tab, "window.position").await, denied);

    assert_eq!(add(&context, &tab, permit("granted")).await, "");
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(
        read(&context, &tab, "window.position").await,
        "52.52 13.405 25"
    );
    // The permission is the workspace's, the location the tab's. A popup asks
    // in its first script.
    assert_eq!(read(&context, &other, ASKS).await, nowhere);
    let popup = open_popup(&context, &tab).await;
    assert_eq!(read(&context, &popup, "window.position").await, nowhere);
    let late = context.open_tab(Some(&here)).await.unwrap();
    assert_eq!(read(&context, &late, "window.position").await, nowhere);

    // Also not after it was somewhere else.
    remove(&context, &tab, &id).await;
    assert_eq!(read(&context, &tab, ASKS).await, nowhere);
    add(&context, &tab, json!({ "location": berlin })).await;
    for state in ["denied", "default"] {
        add(&context, &tab, permit("granted")).await;
        assert_eq!(read(&context, &tab, ASKS).await, "52.52 13.405 25");
        add(&context, &tab, permit(state)).await;
        assert_eq!(read(&context, &tab, ASKS).await, denied, "{state}");
    }
}

#[tokio::test]
async fn a_place_outlives_an_unload_and_a_browser_sleep_and_joins_a_phone() {
    let (port, languages) = serve().await;
    let (chromium, context) = launch(false).await;
    let origin = format!("http://127.0.0.1:{port}");
    let here = format!("{origin}/");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(None).await.unwrap();
    let agent = |of| DeviceEmulation {
        user_agent: Some(of),
        ..Default::default()
    };
    context
        .emulate_device(&tab, None, agent(UserAgent::Mobile))
        .await
        .unwrap();
    add(&context, &tab, json!({ "timezone": "Asia/Tokyo" })).await;
    let language = add(&context, &tab, json!({ "language": "de-DE" })).await;
    let berlin = json!({ "latitude": 52.52, "longitude": 13.405 });
    add(&context, &tab, json!({ "location": berlin })).await;
    let granted = json!({ "origin": origin, "state": "granted" });
    add(&context, &tab, json!({ "location_permission": granted })).await;
    let phone = "String(navigator.userAgent.includes('Mobile'))";
    let there = async |context: &ChromiumContext| {
        assert_eq!(read(context, &tab, "window.first").await, TOKYO);
        let position = read(context, &tab, "window.position").await;
        assert_eq!(position, "52.52 13.405 10");
        assert_eq!(read(context, &tab, phone).await, "true");
        let header = asked_in(&languages, "/");
        assert_eq!(header.as_deref(), Some("de-DE,de;q=0.9"));
    };
    context.navigate(&tab, &here).await.unwrap();
    there(&context).await;
    let other = context.open_tab(None).await.unwrap();
    let listed = change(&context, &tab, SetupChange::List).await.unwrap();
    assert_eq!(listed.items.len(), 3, "listed without loading the tab");
    context.close_tab(&other).await.unwrap();
    context.reload(&tab).await.unwrap();
    there(&context).await;

    let carried = context.carry().await.unwrap();
    let woken = chromium.create_context().await.unwrap();
    woken.adopt_unloaded(carried).await.unwrap();
    woken.reload(&tab).await.unwrap();
    there(&woken).await;

    // Either of the two ends without the other.
    woken
        .emulate_device(&tab, None, agent(UserAgent::Default))
        .await
        .unwrap();
    woken.navigate(&tab, &here).await.unwrap();
    assert_eq!(read(&woken, &tab, phone).await, "false");
    assert_eq!(read(&woken, &tab, "window.first").await, TOKYO);
    woken
        .emulate_device(&tab, None, agent(UserAgent::Mobile))
        .await
        .unwrap();
    remove(&woken, &tab, &language).await;
    woken.navigate(&tab, &here).await.unwrap();
    assert_eq!(read(&woken, &tab, phone).await, "true");
    let first = read(&woken, &tab, "window.first").await;
    assert!(
        first.starts_with("21 Asia/Tokyo ") && !first.contains("de"),
        "{first}"
    );
}

#[tokio::test]
async fn what_the_browser_does_not_know_changes_nothing() {
    let (_chromium, context) = launch(false).await;
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(Some("data:text/html,x")).await.unwrap();
    add(&context, &tab, json!({ "timezone": "Asia/Tokyo" })).await;
    let before = read(&context, &tab, SAYS).await;
    let refuses = async || {
        let kept = change(&context, &tab, SetupChange::List).await;
        for bad in [
            json!({ "timezone": "Mars/Olympus" }),
            json!({ "timezone": "asia/tokyo" }),
            json!({ "language": "xx" }),
            json!({ "language": "zz-ZZ" }),
        ] {
            let bad = SetupChange::Add(serde_json::from_value(bad).unwrap());
            let why = change(&context, &tab, bad).await.unwrap_err();
            assert!(why.contains("is not one the browser knows"), "{why}");
        }
        assert_eq!(change(&context, &tab, SetupChange::List).await, kept);
    };
    refuses().await;
    assert_eq!(read(&context, &tab, SAYS).await, before);
    // An unloaded tab too, before it would load with it.
    context.open_tab(None).await.unwrap();
    refuses().await;
}
