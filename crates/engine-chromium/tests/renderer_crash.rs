//! A tab whose renderer process died (#641, #660).
#![cfg(unix)]

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use clast_browser_engine::request_rules::RuleChange;
use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{
    Area, Context, DeviceEmulation, DriveInput, Engine, EngineError, NetworkConditions,
    NetworkState, PageScriptValue, TabId, Touch, UserAgent, Viewport,
};
use clast_browser_engine_chromium::{Chromium, LaunchOptions, default_cache_dir, ensure_chrome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn launch() -> Chromium {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        adopt_popups: true,
        ..LaunchOptions::default()
    };
    Chromium::launch(&exe, &opts).await.unwrap()
}

/// Serves a page that paints once, `/slow` only after 300 ms, and at `/shown`
/// one that asks for `/visible` whenever it is shown, as does `/shown-loading`,
/// which never finishes loading. Each asks anew: a step through the history
/// takes a request it made before from the cache.
async fn serve() -> u16 {
    serve_counting(Arc::default()).await
}

/// As [`serve`]; `visible` counts the requests for `/visible`.
async fn serve_counting(visible: Arc<AtomicUsize>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let visible = visible.clone();
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let n = stream.read(&mut head).await.unwrap_or(0);
                if head[..n].starts_with(b"GET /slow") {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                if head[..n].starts_with(b"GET /never") {
                    return std::future::pending().await;
                }
                if head[..n].starts_with(b"GET /visible") {
                    visible.fetch_add(1, Ordering::Relaxed);
                }
                let mut kind = "text/html";
                let body = if head[..n].starts_with(b"GET /worker.js") {
                    kind = "text/javascript";
                    "onactivate = (e) => e.waitUntil(clients.claim());
                     onfetch = (e) => { if (e.request.url.endsWith('/answer'))
                         e.respondWith(new Response('from the worker'));
                         if (e.request.url.endsWith('/asks'))
                             e.respondWith(fetch('/answer?' + Math.random(), { cache: 'no-store' })
                                 .then((r) => r.text(), () => 'kept')
                                 .then((text) => new Response(`<title>${text}</title>`,
                                     { headers: { 'content-type': 'text/html' } }))); }"
                } else if head[..n].starts_with(b"GET /answer") {
                    "from the server"
                } else if head[..n].starts_with(b"GET /worked") {
                    "<title>-</title><script>(async () => {
                         if (!localStorage.worker) {
                             const taken = new Promise((done) =>
                                 navigator.serviceWorker.oncontrollerchange = done);
                             await navigator.serviceWorker.register('/worker.js');
                             await taken;
                             localStorage.worker = true;
                         }
                         document.title = await (await fetch('/answer')).text();
                     })()</script>"
                } else if head[..n].starts_with(b"GET /language") {
                    let head = String::from_utf8_lossy(&head[..n]).to_lowercase();
                    let language = head
                        .lines()
                        .find_map(|l| l.strip_prefix("accept-language: "));
                    &format!("<title>{}</title>", language.unwrap_or_default())
                } else if head[..n].starts_with(b"GET /shown-loading") {
                    "<img src=/never><script>(document.onvisibilitychange = () => document.hidden || fetch('/visible?' + Math.random()))()</script>"
                } else if head[..n].starts_with(b"GET /shown") {
                    "<title>here</title><script>(document.onvisibilitychange = () => document.hidden || fetch('/visible?' + Math.random()))()</script>"
                } else {
                    "<title>here</title><h1>still</h1><a href=/ target=_blank rel=opener>open</a>"
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

/// Kills every renderer of `chromium`.
fn kill_renderers(chromium: &Chromium) {
    kill_renderers_of(chromium.pid());
}

fn kill_renderers_of(browser: u32) {
    let renderers = renderers_of(browser);
    assert!(!renderers.is_empty());
    signal("-KILL", &renderers);
}

fn renderers_of(browser: u32) -> Vec<String> {
    let ps = Command::new("ps")
        .args(["-axo", "pid=,ppid=,args="])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&ps.stdout);
    let rows: Vec<(&str, &str, bool)> = text
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, parent) = (words.next()?, words.next()?);
            Some((pid, parent, line.contains("--type=renderer")))
        })
        .collect();
    let browser = browser.to_string();
    let mut below = vec![browser.as_str()];
    let mut next = 0;
    while let Some(&parent) = below.get(next) {
        below.extend(rows.iter().filter(|r| r.1 == parent).map(|r| r.0));
        next += 1;
    }
    rows.iter()
        .filter(|(pid, _, renderer)| *renderer && below.contains(pid))
        .map(|(pid, ..)| (*pid).to_owned())
        .collect()
}

/// Sends `signal` to all of `pids`. `kill` fails when one ended by itself
/// meanwhile, and reaches the others.
fn signal(signal: &str, pids: &[String]) {
    Command::new("kill")
        .arg(signal)
        .args(pids)
        .status()
        .unwrap();
}

/// Mostly long enough for Chromium to report a crash.
async fn crash_reported() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

async fn within_two_seconds(
    load: impl Future<Output = Result<(), EngineError>>,
) -> Result<(), EngineError> {
    tokio::time::timeout(Duration::from_secs(2), load)
        .await
        .expect("the load still waits after 2 s")
}

/// Runs `load` on a crashed tab, again if the first ends with the crash: a
/// busy machine can take longer than [`crash_reported`] to report it.
async fn past_the_crash(load: impl AsyncFn() -> Result<(), EngineError>) {
    let first = within_two_seconds(load()).await;
    if let Err(EngineError::NavigationFailed(_)) = first {
        within_two_seconds(load()).await.unwrap();
    } else {
        first.unwrap();
    }
}

/// Chromium hands the page to the dying renderer and then drops the load.
#[tokio::test]
async fn a_load_right_after_a_crash_ends_at_once() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    for reload in [false, true] {
        for _ in 0..20 {
            let tab = context.open_tab(Some(&url)).await.unwrap();
            kill_renderers(&chromium);
            let load = async {
                match reload {
                    true => context.reload(&tab).await,
                    false => context.navigate(&tab, &url).await,
                }
            };
            match within_two_seconds(load).await {
                Ok(()) => assert_eq!(context.tab_info(&tab).await.unwrap().title, "here"),
                Err(EngineError::NavigationFailed(_)) => {}
                Err(e) => panic!("{e}"),
            }
            within_two_seconds(context.navigate(&tab, &url))
                .await
                .unwrap();
            assert_eq!(context.tab_info(&tab).await.unwrap().title, "here");
            context.close_tab(&tab).await.unwrap();
        }
    }
}

/// The new site has its own renderer: the crash of the page the tab leaves
/// must not fail the load.
#[tokio::test]
async fn a_load_of_another_site_outlives_the_crash_of_the_page_before() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let port = serve().await;
    let (url, other) = (
        format!("http://127.0.0.1:{port}/"),
        format!("http://localhost:{port}/slow"),
    );
    let tab = context.open_tab(Some(&url)).await.unwrap();
    kill_renderers(&chromium);
    within_two_seconds(context.navigate(&tab, &other))
        .await
        .unwrap();
    assert_eq!(context.tab_info(&tab).await.unwrap().url, other);
    assert!(!context.crashed(&tab).await.unwrap());
    context.snapshot(&tab).await.unwrap();
}

/// Nothing answers for the page any more. A popup and its opener share a
/// renderer, so both say so, each until it loads a page.
#[tokio::test]
async fn a_crashed_tab_and_its_popup_say_so_until_they_load_a_page() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let opener = context.open_tab(Some(&url)).await.unwrap();
    let text = context.snapshot(&opener).await.unwrap().text;
    let link = text.split_once("[ref=").unwrap().1;
    let link = link.split_once(']').unwrap().0;
    context.click(&opener, link).await.unwrap();
    let popup = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let tabs = context.list_tabs().await.unwrap();
            let popup = tabs.into_iter().find(|(_, t)| t.opener.is_some());
            if let Some((tab, info)) = popup
                && info.title == "here"
                && !context.loading(&tab).await.unwrap()
            {
                break tab;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no popup");
    context.snapshot(&popup).await.unwrap();

    kill_renderers(&chromium);
    let crashed = |reply: Result<(), EngineError>| {
        assert!(matches!(reply, Err(EngineError::PageCrashed)), "{reply:?}");
    };
    for tab in [&opener, &popup] {
        tokio::time::timeout(Duration::from_secs(1), async {
            crashed(context.snapshot(tab).await.map(drop));
            assert!(context.crashed(tab).await.unwrap());
            crashed(context.screenshot(tab, &Area::Viewport).await.map(drop));
            crashed(context.press(tab, None, &"a".parse().unwrap()).await);
            let script = context.run_page_script(tab, "1", Duration::from_secs(5));
            crashed(script.await.map(drop));
            assert_eq!(context.tab_info(tab).await.unwrap().url, url);
        })
        .await
        .expect("a call on a crashed tab waits");
    }
    crashed(context.click(&opener, link).await);
    // The browser traces without the page.
    let dir = tempfile::tempdir().unwrap();
    context.trace_start(&opener).await.unwrap();
    let trace = dir.path().join("trace.json");
    context.trace_stop(&opener, &trace).await.unwrap();

    past_the_crash(async || context.navigate(&opener, &url).await).await;
    assert!(!context.crashed(&opener).await.unwrap());
    assert!(context.crashed(&popup).await.unwrap());
    context.snapshot(&opener).await.unwrap();
    context.screenshot(&opener, &Area::Viewport).await.unwrap();
    past_the_crash(async || context.reload(&popup).await).await;
    assert!(!context.crashed(&popup).await.unwrap());
    context.snapshot(&popup).await.unwrap();
}

#[tokio::test]
async fn a_page_script_running_at_the_crash_names_it() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let limit = Duration::from_secs(20);
    let source = "document.title = 'running'; await new Promise(() => {})";
    let script = context.run_page_script(&tab, source, limit);
    let kill = async {
        while context.tab_info(&tab).await.unwrap().title != "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        kill_renderers(&chromium);
    };
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(script, kill).0
    })
    .await
    .expect("the script waits for its limit");
    assert!(matches!(ended, Err(EngineError::PageCrashed)), "{ended:?}");
    past_the_crash(async || context.navigate(&tab, &url).await).await;
    context.run_page_script(&tab, "1", limit).await.unwrap();
}

#[tokio::test]
async fn a_crashed_tab_goes_back() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    context.navigate(&tab, &format!("{url}two")).await.unwrap();
    kill_renderers(&chromium);
    crash_reported().await;
    past_the_crash(async || context.back(&tab).await).await;
    assert_eq!(context.tab_info(&tab).await.unwrap().url, url);
}

/// Chromium fails the capture before it reports the crash.
#[tokio::test]
async fn a_screenshot_sent_at_the_crash_names_it() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    for _ in 0..10 {
        kill_renderers(&chromium);
        let shot = context.screenshot(&tab, &Area::Viewport).await;
        assert!(matches!(shot, Err(EngineError::PageCrashed)), "{shot:?}");
        crash_reported().await;
        past_the_crash(async || context.navigate(&tab, &url).await).await;
    }
}

/// The button a person held went with the page, so the next one can be
/// captured.
#[tokio::test]
async fn a_drag_cut_off_by_a_crash_holds_no_button() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let at = [5.0, 5.0];
    let down = DriveInput::Down { at, count: 1 };
    context.drive(&tab, &down).await.unwrap();
    kill_renderers(&chromium);
    crash_reported().await;
    let up = context.drive(&tab, &DriveInput::Up { at, count: 1 }).await;
    assert!(matches!(up, Err(EngineError::PageCrashed)), "{up:?}");
    past_the_crash(async || context.navigate(&tab, &url).await).await;
    context.screenshot(&tab, &Area::Viewport).await.unwrap();
}

/// Chromium runs a script it was given before the crash in the next page too,
/// so one that could not be removed stays listed.
#[tokio::test]
async fn a_startup_script_outlives_a_crash_until_it_is_removed() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let source = "addEventListener('load', () => document.title = 'script')";
    let item = serde_json::json!({ "script": { "source": source } });
    let add = SetupChange::Add(serde_json::from_value(item).unwrap());
    let change = async |change| context.change_setup(&tab, change).await;
    change(add).await.unwrap().unwrap();
    let title = async || {
        past_the_crash(async || context.navigate(&tab, &url).await).await;
        context.tab_info(&tab).await.unwrap().title
    };
    kill_renderers(&chromium);
    let removed = change(SetupChange::Remove(None)).await;
    assert!(matches!(removed, Err(EngineError::PageCrashed)));
    let listed = change(SetupChange::List).await.unwrap().unwrap();
    assert_eq!(listed.items.len(), 1);
    assert_eq!(title().await, "script");
    change(SetupChange::Remove(None)).await.unwrap().unwrap();
    assert_eq!(title().await, "here");
}

/// #622: a page that crashed gets what was set before, and nothing of a change
/// that was refused.
#[tokio::test]
async fn a_device_outlives_a_crash_but_not_a_refused_change_of_it() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let mobile = DeviceEmulation {
        touch: None,
        user_agent: Some(UserAgent::Mobile),
    };
    let desk = Some(Viewport::new(1000, 700, 1.0));
    context.emulate_device(&tab, desk, mobile).await.unwrap();
    kill_renderers(&chromium);
    crash_reported().await;
    let touch = DeviceEmulation {
        touch: Some(Touch::On),
        user_agent: Some(UserAgent::Default),
    };
    for size in [None, Some(Viewport::new(400, 800, 1.0))] {
        let refused = context.emulate_device(&tab, size, touch).await;
        assert!(
            matches!(refused, Err(EngineError::PageCrashed)),
            "{refused:?}"
        );
    }
    past_the_crash(async || context.navigate(&tab, &url).await).await;
    let read =
        "[navigator.maxTouchPoints, navigator.userAgent.includes('Mobile'), innerWidth].join()";
    let within = Duration::from_secs(5);
    let (_, device) = context.run_page_script(&tab, read, within).await.unwrap();
    assert!(
        matches!(&device, PageScriptValue::Returned(v) if v == "0,true,1000"),
        "{device:?}"
    );
    // A tap would fail or go unheard: the click is the mouse's.
    let listen = "onpointerdown = (e) => { document.title = e.pointerType }; 0";
    context.run_page_script(&tab, listen, within).await.unwrap();
    let page = context.locate(&tab, "body").await.unwrap().unwrap().r#ref;
    context.click(&tab, &page).await.unwrap();
    // The page says: the browser can hear of a new title a moment later.
    let title = context.run_page_script(&tab, "document.title", within);
    let (_, clicked) = title.await.unwrap();
    assert!(
        matches!(&clicked, PageScriptValue::Returned(v) if v == "mouse"),
        "{clicked:?}"
    );
}

/// #623: a crashed tab takes no other network, and its next page has the one
/// it was on, also when it is the same page again.
#[tokio::test]
async fn an_offline_tab_stays_so_after_a_crash() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let on = |state| NetworkConditions {
        state,
        ..Default::default()
    };
    let (offline, online) = (on(NetworkState::Offline), on(NetworkState::Online));
    // They need no network, so they bring a renderer back.
    let pages = ["one", "two"].map(|title| format!("data:text/html,<title>{title}</title>"));
    for next in &pages {
        let tab = context.open_tab(Some(&pages[0])).await.unwrap();
        context.emulate_network(&tab, offline).await.unwrap();
        // At once: Chromium has yet to report the crash.
        kill_renderers(&chromium);
        let refused = context.emulate_network(&tab, online).await;
        assert!(
            matches!(refused, Err(EngineError::PageCrashed)),
            "{refused:?}"
        );
        past_the_crash(async || context.navigate(&tab, next).await).await;
        let within = Duration::from_secs(5);
        let read = "navigator.onLine";
        let (_, said) = context.run_page_script(&tab, read, within).await.unwrap();
        assert!(
            matches!(&said, PageScriptValue::Returned(v) if v == false),
            "{next}: {said:?}"
        );
        let gone = context.navigate(&tab, &url).await.unwrap_err();
        assert!(gone.to_string().contains("INTERNET_DISCONNECTED"), "{gone}");
        context.emulate_network(&tab, online).await.unwrap();
        context.navigate(&tab, &url).await.unwrap();
        context.close_tab(&tab).await.unwrap();
    }
}

/// #624: a page that crashes as its place changes leaves the next page in the
/// one that the tab lists, in what the browser says and in what the page reads.
#[tokio::test]
async fn a_place_refused_by_a_crash_leaves_the_one_before() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let origin = format!("http://127.0.0.1:{}", serve().await);
    let url = format!("{origin}/language");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let change = async |item: serde_json::Value| {
        let add = SetupChange::Add(serde_json::from_value(item).unwrap());
        context.change_setup(&tab, add).await
    };
    let at = |latitude| serde_json::json!({ "location": { "latitude": latitude, "longitude": 2 } });
    for item in [
        serde_json::json!({ "location_permission": { "origin": origin, "state": "granted" } }),
        serde_json::json!({ "language": "de-DE" }),
        serde_json::json!({ "timezone": "Asia/Tokyo" }),
        at(1),
    ] {
        change(item).await.unwrap().unwrap();
    }
    for item in [
        serde_json::json!({ "language": "fr-FR" }),
        serde_json::json!({ "timezone": "Europe/Paris" }),
        at(5),
    ] {
        // Between the look at the page and the change: Chromium takes some of
        // the change, and has yet to report the crash.
        let (pid, kills) = (chromium.pid(), Arc::new(AtomicUsize::new(0)));
        let killed = kills.clone();
        let crash = move || {
            killed.fetch_add(1, Ordering::Relaxed);
            kill_renderers_of(pid);
            Ok(())
        };
        let refused = clast_browser_engine::checking_start(crash, change(item.clone())).await;
        assert_eq!(kills.load(Ordering::Relaxed), 1);
        // Chromium takes a location without the page.
        let latitude = match refused {
            Ok(Ok(_)) if item.get("location").is_some() => 5,
            Err(EngineError::PageCrashed) => 1,
            other => panic!("{item}: {other:?}"),
        };
        past_the_crash(async || context.navigate(&tab, &url).await).await;
        assert_eq!(
            context.tab_info(&tab).await.unwrap().title,
            "de-de,de;q=0.9"
        );
        let read = "new Promise((done) => navigator.geolocation.getCurrentPosition((p) =>
            done([Intl.DateTimeFormat().resolvedOptions().timeZone,
            Intl.DateTimeFormat().resolvedOptions().locale, navigator.language,
            p.coords.latitude].join(' '))))";
        let within = Duration::from_secs(5);
        let (_, said) = context.run_page_script(&tab, read, within).await.unwrap();
        assert!(
            matches!(&said, PageScriptValue::Returned(v)
                if *v == format!("Asia/Tokyo de-DE de-DE {latitude}")),
            "{item}: {said:?}"
        );
    }
}

/// #624: what a crash keeps from being cleared is still listed, scripts too:
/// the next page still runs them.
#[tokio::test]
async fn a_clear_refused_by_a_crash_keeps_every_item() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    for item in [
        serde_json::json!({ "script": { "source": "window.marker = 'ran'" } }),
        serde_json::json!({ "timezone": "Asia/Tokyo" }),
    ] {
        let add = SetupChange::Add(serde_json::from_value(item).unwrap());
        context.change_setup(&tab, add).await.unwrap().unwrap();
    }
    let list = async || {
        let listed = context.change_setup(&tab, SetupChange::List).await;
        listed.unwrap().unwrap().items
    };
    let before = list().await;
    let pid = chromium.pid();
    let crash = move || {
        kill_renderers_of(pid);
        Ok(())
    };
    let clear = context.change_setup(&tab, SetupChange::Remove(None));
    let refused = clast_browser_engine::checking_start(crash, clear).await;
    assert!(
        matches!(refused, Err(EngineError::PageCrashed)),
        "{refused:?}"
    );
    assert_eq!(list().await, before);
    past_the_crash(async || context.navigate(&tab, &url).await).await;
    let read = "window.marker + ' ' + Intl.DateTimeFormat().resolvedOptions().timeZone";
    let within = Duration::from_secs(5);
    let (_, said) = context.run_page_script(&tab, read, within).await.unwrap();
    assert!(
        matches!(&said, PageScriptValue::Returned(v) if v == "ran Asia/Tokyo"),
        "{said:?}"
    );
}

/// #617: rules outlive a crash, and a crashed tab holds up no change of them
/// and no close.
#[tokio::test]
async fn request_rules_outlive_a_crash() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let change = async |change| {
        let changed = context.change_request_rules(&tab, change);
        let changed = tokio::time::timeout(Duration::from_secs(5), changed).await;
        changed.expect("the change still waits after 5 s")
    };
    let mock = || {
        let action = serde_json::json!({ "mock": {
            "status": 200, "headers": { "content-type": "text/html" }, "body": "<title>mocked</title>",
        } });
        let rule = serde_json::json!({ "url": "*/mocked", "action": action });
        RuleChange::Add(serde_json::from_value(rule).unwrap())
    };
    let title = async |url: &str| {
        past_the_crash(async || context.navigate(&tab, url).await).await;
        context.tab_info(&tab).await.unwrap().title
    };
    kill_renderers(&chromium);
    let added = change(mock()).await;
    assert!(matches!(added, Err(EngineError::PageCrashed)), "{added:?}");
    let listed = change(RuleChange::List).await.unwrap().unwrap();
    assert!(listed.rules.is_empty(), "a failed add adds nothing");
    let mocked = format!("{url}mocked");
    assert_eq!(title(&mocked).await, "here");

    change(mock()).await.unwrap().unwrap();
    kill_renderers(&chromium);
    crash_reported().await;
    assert_eq!(title(&mocked).await, "mocked");
    kill_renderers(&chromium);
    crash_reported().await;
    let closed = within_two_seconds(context.close_tab(&tab)).await;
    closed.unwrap();
}

/// #617: a service worker answers again once the rules are gone, also when
/// they went while the page had crashed.
#[tokio::test]
async fn rules_cleared_on_a_crashed_tab_let_its_service_worker_answer() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/worked", serve().await);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let answer = async || {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let title = context.tab_info(&tab).await.unwrap().title;
            if title != "-" || tokio::time::Instant::now() > deadline {
                return title;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let load = async || past_the_crash(async || context.navigate(&tab, &url).await).await;
    assert_eq!(answer().await, "from the worker");
    let rule = serde_json::json!({ "url": "*/never", "action": "block" });
    let add = RuleChange::Add(serde_json::from_value(rule).unwrap());
    let change = async |change| {
        let changed = context.change_request_rules(&tab, change).await;
        changed.unwrap().unwrap()
    };
    change(add).await;
    load().await;
    assert_eq!(answer().await, "from the server");
    kill_renderers(&chromium);
    crash_reported().await;
    change(RuleChange::Remove(None)).await;
    // The first page back may ask before its renderer hears of the change.
    load().await;
    load().await;
    assert_eq!(answer().await, "from the worker");
}

/// #1146: Chromium takes no conditions for a worker that does not run, and
/// starts it with the ones it had.
#[tokio::test]
async fn a_service_worker_that_stopped_starts_with_the_network_of_its_tabs() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let origin = format!("http://127.0.0.1:{}", serve().await);
    let (worked, asks) = (format!("{origin}/worked"), format!("{origin}/asks"));
    let on = async |tab: &TabId, state| {
        let conditions = NetworkConditions {
            state,
            latency_ms: (state == NetworkState::Slow).then_some(1),
            ..Default::default()
        };
        context.emulate_network(tab, conditions).await.unwrap();
    };
    let shows = async |tab: &TabId, title: &str| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while context.tab_info(tab).await.unwrap().title != title {
            assert!(tokio::time::Instant::now() < deadline, "never {title}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let load = async |tab: &TabId, url: &str| {
        let loads = async {
            // On a busy machine the crash may show only now, in the page or in
            // the worker, for which the server answers then.
            loop {
                match context.navigate(tab, url).await {
                    Ok(()) => {}
                    Err(EngineError::NavigationFailed(_)) => continue,
                    Err(e) => panic!("{url}: {e:?}"),
                }
                let title = context.tab_info(tab).await.unwrap().title;
                if title != "here" {
                    return title;
                }
            }
        };
        let within = tokio::time::timeout(Duration::from_secs(20), loads);
        within.await.expect("the load still waits after 20 s")
    };
    let asked = async |tab: &TabId| load(tab, &asks).await;
    let tab = context.open_tab(Some(&worked)).await.unwrap();
    shows(&tab, "from the worker").await;
    for round in 0..3 {
        // It starts for the offline tab.
        on(&tab, NetworkState::Offline).await;
        kill_renderers(&chromium);
        crash_reported().await;
        assert_eq!(asked(&tab).await, "kept", "{round}");
        // And for the first visit of another one, after it stopped with a
        // page that was back.
        on(&tab, NetworkState::Online).await;
        kill_renderers(&chromium);
        crash_reported().await;
        let first = context.open_tab(None).await.unwrap();
        on(&first, NetworkState::Offline).await;
        assert_eq!(asked(&first).await, "kept", "{round}");
        context.close_tab(&first).await.unwrap();
        assert_eq!(asked(&tab).await, "from the server", "{round}");
        on(&tab, NetworkState::Offline).await;
        // And for the one that is back, after it stopped offline.
        kill_renderers(&chromium);
        crash_reported().await;
        let blank = "data:text/html,<title>blank</title>";
        load(&tab, blank).await;
        on(&tab, NetworkState::Online).await;
        assert_eq!(asked(&tab).await, "from the server", "{round}");
        // And for the first visit of another one.
        kill_renderers(&chromium);
        crash_reported().await;
        let other = context.open_tab(None).await.unwrap();
        on(&other, NetworkState::Offline).await;
        assert_eq!(asked(&other).await, "kept", "{round}");
        // And for one that is left with it, after it stopped offline.
        assert_eq!(asked(&tab).await, "kept", "{round}");
        on(&tab, NetworkState::Slow).await;
        kill_renderers(&chromium);
        crash_reported().await;
        context.close_tab(&other).await.unwrap();
        assert_eq!(asked(&tab).await, "from the server", "{round}");
        on(&tab, NetworkState::Online).await;
    }
}

/// #1161: Chromium hands a load to a worker whose process is about to die, and
/// then loses it. Here that process hears nothing more before its end.
#[tokio::test]
async fn a_load_that_its_dying_service_worker_never_took_is_asked_again() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let origin = format!("http://127.0.0.1:{}", serve().await);
    let (worked, asks) = (format!("{origin}/worked"), format!("{origin}/asks"));
    let titled = async |tab: &TabId, title: &str| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while context.tab_info(tab).await.unwrap().title != title {
            assert!(tokio::time::Instant::now() < deadline, "never {title}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    for back in [false, true] {
        let site = context.open_tab(Some(&worked)).await.unwrap();
        titled(&site, "from the worker").await;
        let of_site = renderers_of(chromium.pid());
        // In a process of its own, which stays.
        let blank = "data:text/html,<title>blank</title>";
        let tab = context
            .open_tab(Some(if back { &asks } else { blank }))
            .await
            .unwrap();
        if back {
            context.navigate(&tab, blank).await.unwrap();
        }
        signal("-STOP", &of_site);
        let dies = async {
            crash_reported().await;
            signal("-KILL", &of_site);
        };
        let load = async {
            match back {
                true => context.back(&tab).await,
                false => context.navigate(&tab, &asks).await,
            }
        };
        let load = tokio::time::timeout(Duration::from_secs(10), load);
        let (loaded, ()) = tokio::join!(load, dies);
        loaded.expect("the load still waits after 10 s").unwrap();
        // The server answers for a worker that did not start.
        let title = context.tab_info(&tab).await.unwrap().title;
        assert!(["from the server", "here"].contains(&&*title), "{title}");
        context.close_tab(&site).await.unwrap();
        context.close_tab(&tab).await.unwrap();
    }
}

/// A tab is woken before each call, also the one that loads a page again.
#[tokio::test]
async fn a_frozen_tab_that_crashed_loads_a_page() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let visible = Arc::<AtomicUsize>::default();
    let port = serve_counting(visible.clone()).await;
    let url = format!("http://127.0.0.1:{port}/shown");
    let shown = async |times: usize| {
        let asked = async {
            while visible.load(Ordering::Relaxed) < times {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let asked = tokio::time::timeout(Duration::from_secs(5), asked).await;
        asked.expect("the page stays hidden");
    };
    for frozen_first in [false, true] {
        let before = visible.load(Ordering::Relaxed);
        let tab = context.open_tab(Some(&url)).await.unwrap();
        shown(before + 1).await;
        if frozen_first {
            let frozen = context.freeze_idle(Duration::ZERO).await.unwrap();
            assert_eq!(frozen, std::slice::from_ref(&tab));
        }
        kill_renderers(&chromium);
        crash_reported().await;
        let frozen = context.freeze_idle(Duration::ZERO).await.unwrap();
        assert!(frozen.is_empty(), "nothing of the page is left to freeze");
        past_the_crash(async || context.navigate(&tab, &url).await).await;
        // Without another call, which would show it too.
        shown(before + 2).await;
        context.close_tab(&tab).await.unwrap();
    }
}

/// #680: a person's navigation does not wait for the page, which must show
/// all the same.
#[tokio::test]
async fn a_persons_load_shows_the_page_after_a_frozen_one_crashed() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let visible = Arc::<AtomicUsize>::default();
    let port = serve_counting(visible.clone()).await;
    let url = |page: &str| format!("http://127.0.0.1:{port}/{page}");
    let shown = async |times: usize, input: &DriveInput| {
        let asked = async {
            while visible.load(Ordering::Relaxed) < times {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .unwrap_or_else(|_| panic!("the page stays hidden after {input:?}"));
    };
    for input in [
        DriveInput::Navigate(url("shown?typed")),
        DriveInput::Navigate(url("shown-loading")),
        DriveInput::Reload,
        DriveInput::Back,
        DriveInput::Forward,
    ] {
        // Each page's request is awaited: leaving the page would cancel it.
        let mut seen = visible.load(Ordering::Relaxed) + 1;
        let tab = context.open_tab(Some(&url("shown?first"))).await.unwrap();
        shown(seen, &input).await;
        context.navigate(&tab, &url("shown?second")).await.unwrap();
        seen += 1;
        shown(seen, &input).await;
        if input == DriveInput::Forward {
            context.back(&tab).await.unwrap();
            seen += 1;
            shown(seen, &input).await;
        }
        let frozen = context.freeze_idle(Duration::ZERO).await.unwrap();
        assert_eq!(frozen, std::slice::from_ref(&tab));
        kill_renderers(&chromium);
        let reported = async {
            while !context.crashed(&tab).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reported)
            .await
            .expect("no crash is reported");
        within_two_seconds(async { context.drive(&tab, &input).await.map(drop) })
            .await
            .unwrap();
        // Without another call, which would show it too.
        shown(seen + 1, &input).await;
        context.close_tab(&tab).await.unwrap();
    }
}

/// A tab shown again after a crash still freezes, also while its page is on
/// the way to another one.
#[tokio::test]
async fn a_tab_that_recovered_stays_hidden_once_it_freezes() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let visible = Arc::<AtomicUsize>::default();
    let port = serve_counting(visible.clone()).await;
    let url = format!("http://127.0.0.1:{port}/shown");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    context.freeze_idle(Duration::ZERO).await.unwrap();
    kill_renderers(&chromium);
    crash_reported().await;
    past_the_crash(async || context.navigate(&tab, &url).await).await;
    // Asked for before the tab freezes, and answered while it does: the
    // browser holds a page's freeze until the one it waits for is there.
    let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let next = format!("http://{}/next", held.local_addr().unwrap());
    let leave = format!("setTimeout(() => location = '{next}', 100); 1");
    let limit = Duration::from_secs(5);
    context.run_page_script(&tab, &leave, limit).await.unwrap();
    let asked = async {
        loop {
            let (mut stream, _) = held.accept().await.unwrap();
            let mut head = [0; 4096];
            let n = stream.read(&mut head).await.unwrap_or(0);
            if head[..n].starts_with(b"GET /next") {
                return stream;
            }
        }
    };
    let asked = tokio::time::timeout(Duration::from_secs(10), asked).await;
    let mut stream = asked.expect("the page does not leave");
    let seen = visible.load(Ordering::Relaxed);
    let body = format!(
        "<script>(document.onvisibilitychange = () => document.hidden ||
             fetch('http://127.0.0.1:{port}/visible', {{ mode: 'no-cors' }}))()</script>"
    );
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let answer = async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stream.write_all(reply.as_bytes()).await.unwrap();
    };
    let (frozen, ()) = tokio::join!(context.freeze_idle(Duration::ZERO), answer);
    assert_eq!(frozen.unwrap(), std::slice::from_ref(&tab));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while context.tab_info(&tab).await.unwrap().url != next {
        assert!(tokio::time::Instant::now() < deadline, "no other page");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(visible.load(Ordering::Relaxed), seen, "a frozen tab shows");
    context.wake(&tab).await.unwrap();
}

/// The page paints once: a screencast that misses that picture gets no other.
#[tokio::test]
async fn a_crashed_tab_is_recorded_and_watched_once_it_loads_again() {
    let chromium = launch().await;
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{}/", serve().await);
    let dir = tempfile::tempdir().unwrap();
    let crashed = async || -> TabId {
        let tab = context.open_tab(Some(&url)).await.unwrap();
        kill_renderers(&chromium);
        crash_reported().await;
        tab
    };
    for i in 0..10 {
        let tab = crashed().await;
        let out = dir.path().join(format!("{i}.webm"));
        context.record_start(&tab, &out).await.unwrap();
        past_the_crash(async || context.navigate(&tab, &url).await).await;
        // At once: the picture may still be on its way.
        let recording = context.record_stop(&tab).await.unwrap();
        assert!(recording.frames > 0);
        context.close_tab(&tab).await.unwrap();

        let tab = crashed().await;
        let mut frames = context.frames(&tab).await.unwrap();
        past_the_crash(async || context.navigate(&tab, &url).await).await;
        tokio::time::timeout(Duration::from_secs(2), frames.changed())
            .await
            .expect("no picture of the page")
            .unwrap();
        context.close_tab(&tab).await.unwrap();
    }
}
