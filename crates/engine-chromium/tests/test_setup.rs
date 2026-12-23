//! #618: what a tab of a test workspace starts with is there before the
//! page's first script, and a cookie before its first request.

use std::sync::{Arc, Mutex};

use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{Context, Engine, SetupItem, TabId, TestSetup};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The `cookie` header of each request, with its path.
type Cookies = Arc<Mutex<Vec<(String, String)>>>;

/// The page's first script puts what it finds into the title.
const REPORT: &str = "<!doctype html><script>
    document.title = JSON.stringify({
        cookie: document.cookie,
        local: localStorage.getItem('k'), session: sessionStorage.getItem('k'),
        marker: window.marker ?? null,
    });
</script>";

/// `localhost` and `127.0.0.1` are different sites.
async fn serve() -> (u16, Cookies) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cookies = Cookies::default();
    let log = cookies.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let cookie = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(": ")?;
                    name.eq_ignore_ascii_case("cookie")
                        .then(|| value.to_owned())
                });
                let seen = (path.to_owned(), cookie.unwrap_or_default());
                log.lock().unwrap().push(seen);
                let more = match path {
                    "/change" => {
                        "<script>localStorage.setItem('k', 'page');\
                         sessionStorage.setItem('k', 'page')</script>"
                    }
                    // Changes the item and leaves for the same page at once.
                    "/bounce" => {
                        "<script>if (sessionStorage.getItem('k') === 'seed') {\
                         sessionStorage.setItem('k', 'page'); location.reload(); }</script>"
                    }
                    "/frames" => &format!(
                        "<iframe src='http://127.0.0.1:{port}/framed'></iframe>\
                             <iframe src='http://localhost:{port}/framed'></iframe>\
                             <script>const said = []; onmessage = (e) => {{ said.push(e.data);\
                             if (said.length === 2) document.title = said.join() }}</script>"
                    ),
                    // Never finishes loading once something is stored.
                    "/hang" => {
                        "<script>if (localStorage.getItem('k')) {\
                         localStorage.setItem('k', 'page');\
                         document.write('<img src=/never>'); }</script>"
                    }
                    "/never" => std::future::pending().await,
                    // Throws in the name of the setup script whose URL it learned.
                    "/forge" => {
                        "<script>localStorage.setItem('fine', '1');\
                         const at = where().match(/clast-setup:s1:[0-9a-f]+/)[0];\
                         document.title = at; const s = document.createElement('script');\
                         s.textContent = 'null.x;\\n//# sourceURL=' + at;\
                         document.head.append(s);\
                         dispatchEvent(new CustomEvent(at,\
                         { detail: '{\"error\":\"TypeError\",\"line\":1}' }))</script>"
                    }
                    "/framed" => "<script>parent.postMessage(String(window.marker), '*')</script>",
                    _ => "",
                };
                let body = REPORT.to_owned() + more;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                     cache-control: no-store\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (port, cookies)
}

/// Waits until the server was asked for `path`.
async fn asked(requests: &Cookies, path: &str) {
    while !requests.lock().unwrap().iter().any(|(p, _)| p == path) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn launch() -> (Chromium, ChromiumContext) {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    (chromium, context)
}

async fn add(context: &ChromiumContext, tab: &TabId, item: Value) -> Result<TestSetup, String> {
    let item = serde_json::from_value::<SetupItem>(item).unwrap();
    let change = SetupChange::Add(item);
    context.change_setup(tab, change).await.unwrap()
}

async fn change(context: &ChromiumContext, tab: &TabId, change: SetupChange) -> TestSetup {
    context.change_setup(tab, change).await.unwrap().unwrap()
}

/// What the page's first script found.
async fn found(context: &ChromiumContext, tab: &TabId) -> Value {
    let title = context.tab_info(tab).await.unwrap().title;
    serde_json::from_str(&title).unwrap_or_else(|_| panic!("no report: {title}"))
}

fn storage(kind: &str, origin: &str, value: &str) -> Value {
    json!({ kind: { "origin": origin, "items": { "k": value } } })
}

fn script(source: &str) -> Value {
    json!({ "script": { "source": source } })
}

#[tokio::test]
async fn setup_is_there_before_the_pages_first_script_and_nowhere_else() {
    let (port, cookies) = serve().await;
    let (chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    let tab = context.open_tab(None).await.unwrap();
    let cookie = json!({ "cookie": { "origin": here, "name": "sid", "value": "c1" } });
    let set = add(&context, &tab, cookie).await.unwrap();
    assert_eq!(set, TestSetup::default(), "a cookie does not wait");
    add(&context, &tab, storage("local_storage", &here, "seed"))
        .await
        .unwrap();
    add(&context, &tab, storage("session_storage", &here, "seed"))
        .await
        .unwrap();
    // Both run, in this order, after the storage is written.
    add(
        &context,
        &tab,
        script("window.marker = localStorage.getItem('k')"),
    )
    .await
    .unwrap();
    let only = json!({ "script": { "source": "window.marker += '!'", "origin": here } });
    let listed = add(&context, &tab, only).await.unwrap();
    assert_eq!(listed.added.as_deref(), Some("s4"));

    context
        .navigate(&tab, &format!("{here}/change"))
        .await
        .unwrap();
    let first = cookies.lock().unwrap()[0].clone();
    assert_eq!(first, ("/change".to_owned(), "sid=c1".to_owned()));
    let all = json!({ "cookie": "sid=c1", "local": "seed", "session": "seed", "marker": "seed!" });
    assert_eq!(found(&context, &tab).await, all);

    // Storage was written once: the page's own values stay. Scripts run again.
    let kept = json!({ "cookie": "sid=c1", "local": "page", "session": "page", "marker": "page!" });
    context.reload(&tab).await.unwrap();
    assert_eq!(found(&context, &tab).await, kept);
    context
        .navigate(&tab, &format!("{here}/second"))
        .await
        .unwrap();
    assert_eq!(found(&context, &tab).await, kept);
    let left = change(&context, &tab, SetupChange::List).await;
    let ids: Vec<_> = left.items.iter().map(|i| &*i.id).collect();
    assert_eq!(ids, ["s3", "s4"], "written items wait no more");

    // Another tab shares what a site shares, nothing of the tab.
    let sibling = context.open_tab(Some(&here)).await.unwrap();
    let shared = json!({ "cookie": "sid=c1", "local": "page", "session": null, "marker": null });
    assert_eq!(found(&context, &sibling).await, shared);
    // Another origin gets only what names no origin.
    let there = format!("http://localhost:{port}");
    context.navigate(&tab, &there).await.unwrap();
    let other = json!({ "cookie": "", "local": null, "session": null, "marker": null });
    assert_eq!(found(&context, &tab).await, other);
    // Another workspace gets nothing.
    let apart = chromium.create_context().await.unwrap();
    let stranger = apart.open_tab(Some(&here)).await.unwrap();
    assert_eq!(found(&apart, &stranger).await, other);

    // Removed, a script stops with the next document.
    let left = change(&context, &tab, SetupChange::Remove(Some("s4".into()))).await;
    assert_eq!(left.items.len(), 1);
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(found(&context, &tab).await["marker"], "page");
    let left = change(&context, &tab, SetupChange::Remove(None)).await;
    assert!(left.items.is_empty());
    context.reload(&tab).await.unwrap();
    assert_eq!(found(&context, &tab).await["marker"], Value::Null);
}

#[tokio::test]
async fn cookies_keep_their_restrictions() {
    let (port, cookies) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://a.localhost:{port}");
    let tab = context.open_tab(None).await.unwrap();
    let cookie = |name: &str, more: Value| {
        let mut cookie = json!({ "origin": here, "name": name, "value": "1" });
        for (key, value) in more.as_object().unwrap() {
            cookie[key] = value.clone();
        }
        json!({ "cookie": cookie })
    };
    for good in [
        cookie("plain", json!({})),
        cookie(
            "hidden",
            json!({ "http_only": true, "same_site": "strict" }),
        ),
        cookie("deep", json!({ "path": "/deep" })),
        cookie("__Host-kept", json!({ "secure": true, "http_only": true })),
        cookie(
            "far",
            json!({ "origin": "https://secure.test", "secure": true }),
        ),
    ] {
        add(&context, &tab, good).await.unwrap();
    }
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(found(&context, &tab).await["cookie"], "plain=1");
    context
        .navigate(&tab, &format!("{here}/deep"))
        .await
        .unwrap();
    // Host-only: neither the parent nor a sibling host gets one.
    for host in ["localhost", "b.localhost"] {
        let url = format!("http://{host}:{port}/{host}");
        context.navigate(&tab, &url).await.unwrap();
    }
    let sent = std::mem::take(&mut *cookies.lock().unwrap());
    let sent: Vec<_> = sent
        .iter()
        .map(|(path, cookies)| {
            let mut names: Vec<_> = cookies.split("; ").collect();
            names.sort();
            (path.as_str(), names.join(" "))
        })
        .collect();
    // Browsers send secure cookies to loopback hosts without https too.
    let secure = "__Host-kept=1";
    let want = [
        ("/", format!("{secure} hidden=1 plain=1")),
        ("/deep", "__Host-kept=1 deep=1 hidden=1 plain=1".to_owned()),
        ("/localhost", String::new()),
        ("/b.localhost", String::new()),
    ];
    assert_eq!(sent, want);

    // What the browser would refuse a server it refuses here too.
    for bad in [
        cookie("__Host-x", json!({})),
        cookie("bad;name", json!({})),
        cookie(
            "public",
            json!({ "origin": "https://a.co.uk", "domain": "co.uk" }),
        ),
        // Not deleted by one that breaks the prefix's rules.
        cookie("__Host-kept", json!({ "expires": 1 })),
    ] {
        let refused = add(&context, &tab, bad.clone()).await;
        let refused = refused.expect_err(&bad.to_string());
        assert!(refused.contains("refused the cookie"), "{refused}");
    }
    // A time in the past deletes the cookie under the same key.
    let gone = cookie("plain", json!({ "expires": 1 }));
    add(&context, &tab, gone).await.unwrap();
    context.navigate(&tab, &here).await.unwrap();
    let sent = cookies.lock().unwrap()[0].1.clone();
    let mut left: Vec<_> = sent.split("; ").collect();
    left.sort();
    assert_eq!(left, ["__Host-kept=1", "hidden=1"]);
    // With a domain, the hosts under it get the cookie too.
    let wide = json!({ "origin": format!("http://b.localhost:{port}"), "domain": "b.localhost" });
    add(&context, &tab, cookie("wide", wide)).await.unwrap();
    for (host, sent) in [
        ("b.localhost", "wide=1"),
        ("x.b.localhost", "wide=1"),
        ("c.localhost", ""),
    ] {
        let url = format!("http://{host}:{port}/");
        context.navigate(&tab, &url).await.unwrap();
        assert_eq!(found(&context, &tab).await["cookie"], sent, "{host}");
    }
}

#[tokio::test]
async fn a_failed_item_says_so_and_changes_nothing_else() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    let tab = context.open_tab(None).await.unwrap();
    let why = add(&context, &tab, script("let a = 1;\nlet hunter2 hunter3")).await;
    let why = why.unwrap_err();
    assert_eq!(why, "source does not parse: SyntaxError at line 2");
    let listed = change(&context, &tab, SetupChange::List).await;
    assert!(listed.items.is_empty());

    let throws = "\nthrow new TypeError('hunter2')";
    add(&context, &tab, script(throws)).await.unwrap();
    // More than Chromium gives an origin, in this order: it stays unwritten.
    let large = "x".repeat(6 << 20);
    add(&context, &tab, storage("local_storage", &here, &large))
        .await
        .unwrap();
    add(&context, &tab, script("window.marker = 'ran'"))
        .await
        .unwrap();
    context.navigate(&tab, &here).await.unwrap();
    let report = found(&context, &tab).await;
    assert_eq!(
        (&report["marker"], &report["local"]),
        (&json!("ran"), &Value::Null)
    );
    let listed = change(&context, &tab, SetupChange::List).await;
    let errors: Vec<_> = listed.items.iter().map(|i| i.error.as_deref()).collect();
    assert_eq!(
        errors,
        [
            Some("TypeError at line 2"),
            Some("QuotaExceededError"),
            None
        ]
    );
    let console = context.console(&tab).await.unwrap();
    assert!(console.entries.iter().any(|m| m.text.contains("hunter2")));
}

#[tokio::test]
async fn storage_is_written_once_even_for_a_page_that_leaves_at_once() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    for _ in 0..20 {
        let tab = context.open_tab(None).await.unwrap();
        add(&context, &tab, storage("session_storage", &here, "seed"))
            .await
            .unwrap();
        context
            .navigate(&tab, &format!("{here}/bounce"))
            .await
            .unwrap();
        let mut last = Value::Null;
        for _ in 0..200 {
            let title = context.tab_info(&tab).await.unwrap().title;
            last = serde_json::from_str(&title).unwrap_or_default();
            if last["session"] == "page" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(last["session"], "page", "written again");
        context.close_tab(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn setup_outlives_an_unloaded_page_and_a_browser_sleep() {
    let (port, _) = serve().await;
    let (chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    let there = format!("http://localhost:{port}");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(None).await.unwrap();
    add(&context, &tab, storage("session_storage", &here, "seed"))
        .await
        .unwrap();
    context
        .navigate(&tab, &format!("{here}/change"))
        .await
        .unwrap();
    add(&context, &tab, script("window.marker = 1"))
        .await
        .unwrap();
    add(&context, &tab, storage("session_storage", &there, "later"))
        .await
        .unwrap();
    let other = context.open_tab(None).await.unwrap();
    let listed = change(&context, &tab, SetupChange::List).await;
    assert_eq!(listed.items.len(), 2, "listed without loading the tab");
    context.close_tab(&other).await.unwrap();
    context.reload(&tab).await.unwrap();
    let report = found(&context, &tab).await;
    assert_eq!(
        (&report["session"], &report["marker"]),
        (&json!("page"), &json!(1))
    );

    let carried = context.carry().await.unwrap();
    let woken = chromium.create_context().await.unwrap();
    woken.adopt_unloaded(carried).await.unwrap();
    woken.navigate(&tab, &there).await.unwrap();
    let report = found(&woken, &tab).await;
    assert_eq!(
        (&report["session"], &report["marker"]),
        (&json!("later"), &json!(1))
    );
    let added = add(&woken, &tab, script("window.marker = 2"))
        .await
        .unwrap();
    assert_eq!(added.added.as_deref(), Some("s4"), "ids count on");
}

#[tokio::test]
async fn scripts_run_in_order_in_the_page_and_not_in_its_frames() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch().await;
    let tab = context.open_tab(None).await.unwrap();
    let mut wanted = String::new();
    for n in 0..12 {
        let source = format!("window.marker = (window.marker ?? '') + '{n},' // end");
        add(&context, &tab, script(&source)).await.unwrap();
        wanted.push_str(&format!("{n},"));
    }
    let page = format!("http://127.0.0.1:{port}/");
    context.navigate(&tab, &page).await.unwrap();
    assert_eq!(found(&context, &tab).await["marker"], wanted);
    context
        .navigate(&tab, &format!("{page}frames"))
        .await
        .unwrap();
    let mut title = String::new();
    for _ in 0..200 {
        title = context.tab_info(&tab).await.unwrap().title;
        if title == "undefined,undefined" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(title, "undefined,undefined");
}

#[tokio::test]
async fn clearing_an_unloaded_tab_loads_nothing() {
    let (port, requests) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(Some(&here)).await.unwrap();
    add(&context, &tab, storage("local_storage", &here, "seed"))
        .await
        .unwrap();
    add(&context, &tab, script("window.marker = 1"))
        .await
        .unwrap();
    let other = context.open_tab(None).await.unwrap();
    let before = requests.lock().unwrap().len();
    let unknown = SetupChange::Remove(Some("s9".into()));
    assert!(context.change_setup(&tab, unknown).await.unwrap().is_err());
    let left = change(&context, &tab, SetupChange::Remove(None)).await;
    assert!(left.items.is_empty());
    // Nor does a cookie need the page.
    let cookie = json!({ "cookie": { "origin": here, "name": "n", "value": "1" } });
    add(&context, &tab, cookie).await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), before);
    context.close_tab(&other).await.unwrap();
    context.reload(&tab).await.unwrap();
    let report = json!({ "cookie": "n=1", "local": null, "session": null, "marker": null });
    assert_eq!(found(&context, &tab).await, report);
}

#[tokio::test]
async fn a_restore_given_up_does_not_repeat_what_its_page_took() {
    let (port, requests) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context
        .open_tab(Some(&format!("{here}/hang")))
        .await
        .unwrap();
    add(&context, &tab, storage("local_storage", &here, "seed"))
        .await
        .unwrap();
    add(&context, &tab, storage("session_storage", &here, "seed"))
        .await
        .unwrap();
    let other = context.open_tab(None).await.unwrap();
    context.close_tab(&other).await.unwrap();
    // The page takes both items, changes one and never finishes loading.
    tokio::select! {
        _ = context.snapshot(&tab) => panic!("the page still loads"),
        () = asked(&requests, "/never") => {}
    }
    // The request can be here before the page's report. A list answers at
    // once; a change waits until that page is gone.
    let unknown = SetupChange::Remove(Some("s9".into()));
    assert!(context.change_setup(&tab, unknown).await.unwrap().is_err());
    let left = change(&context, &tab, SetupChange::List).await;
    let ids: Vec<_> = left.items.iter().map(|i| &*i.id).collect();
    assert_eq!(ids, ["s2"], "sessionStorage went with that page");
    context.navigate(&tab, &here).await.unwrap();
    let report = found(&context, &tab).await;
    assert_eq!(
        (&report["local"], &report["session"]),
        (&json!("page"), &json!("seed"))
    );
    let left = change(&context, &tab, SetupChange::List).await;
    assert!(left.items.is_empty());
}

#[tokio::test]
async fn setup_is_not_among_the_pages_scripts() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(None).await.unwrap();
    // A function that stays keeps its script in V8.
    let source = "window.keep = () => 'fixture-key-4711'";
    let only = json!({ "script": { "source": source, "origin": "http://a.test" } });
    add(&context, &tab, only).await.unwrap();
    add(&context, &tab, script(source)).await.unwrap();
    let key = storage("session_storage", &here, "fixture-key-4711");
    add(&context, &tab, key).await.unwrap();
    context.navigate(&tab, &here).await.unwrap();
    // The same once the tab's sessionStorage was written back.
    for _ in 0..2 {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut query = clast_browser_engine::ScriptQuery {
            id: None,
            contains: None,
        };
        let all = context.scripts(&tab, &query, until).await.unwrap();
        assert!(!all.scripts.is_empty(), "the page's own is listed");
        assert!(all.scripts.iter().all(|s| !s.url.contains("clast-setup")));
        query.contains = Some("fixture-key-4711".into());
        let found = context.scripts(&tab, &query, until).await.unwrap();
        assert_eq!((found.scripts.len(), found.unread), (0, 0));
        let other = context.open_tab(None).await.unwrap();
        context.close_tab(&other).await.unwrap();
        context.reload(&tab).await.unwrap();
    }
    assert_eq!(found(&context, &tab).await["session"], "fixture-key-4711");
}

/// A source that ends its function early would run on every origin.
#[tokio::test]
async fn a_source_that_leaves_its_function_is_refused() {
    let (_chromium, context) = launch().await;
    let tab = context.open_tab(None).await.unwrap();
    for source in [
        "}); window.marker = 'outside'; (function () {",
        "}]; window.marker = 'outside'; [function () {",
        "}\nwindow.marker = 'outside'\nfunction f() {",
        "}); /*",
        "`",
    ] {
        let refused = add(&context, &tab, script(source)).await;
        let why = refused.expect_err(source);
        assert!(why.starts_with("source does not parse"), "{why}");
    }
    // One that stays inside keeps to its origin, whatever it closes.
    let odd = "}, window.marker = 'outside', function () {";
    let item = json!({ "script": { "source": odd, "origin": "https://a.test" } });
    let _ = add(&context, &tab, item).await;
    let page = "data:text/html,<script>document.title = String(window.marker)</script>";
    context.navigate(&tab, page).await.unwrap();
    assert_eq!(context.tab_info(&tab).await.unwrap().title, "undefined");
    for good in [
        "return 1 // }",
        "if (1) { return } else { }",
        "'use strict'; let a = () => {}",
    ] {
        add(&context, &tab, script(good)).await.expect(good);
    }
}

#[tokio::test]
async fn only_a_script_itself_says_how_it_ended() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    let tab = context.open_tab(None).await.unwrap();
    // Hides errors from the page, and gives it a way to learn a script's URL.
    let hides = "window.onerror = () => true; window.where = () => new Error().stack";
    add(&context, &tab, script(hides)).await.unwrap();
    let throws = "if (!localStorage.getItem('fine')) {\n  throw new RangeError('x');\n}";
    add(&context, &tab, script(throws)).await.unwrap();
    context
        .navigate(&tab, &format!("{here}/forge"))
        .await
        .unwrap();
    let title = context.tab_info(&tab).await.unwrap().title;
    assert!(
        title.contains("clast-setup:s1:"),
        "the page knows it: {title}"
    );
    let errors = async || {
        let listed = change(&context, &tab, SetupChange::List).await;
        let errors: Vec<_> = listed.items.into_iter().map(|i| i.error).collect();
        errors
    };
    assert_eq!(
        errors().await,
        [None, Some("RangeError at line 2".to_owned())]
    );
    // The page stored what the script asks for: it runs well now.
    context.reload(&tab).await.unwrap();
    assert_eq!(errors().await, [None, None]);
    // A mock of the window's own events does not hide a failure, and one of
    // all events is told.
    change(&context, &tab, SetupChange::Remove(None)).await;
    for (mock, said) in [
        ("window.dispatchEvent = () => true", "TypeError at line 1"),
        (
            "EventTarget.prototype.dispatchEvent = () => true",
            "unknown, an earlier script replaced window events",
        ),
        (
            "window.CustomEvent = class extends Event {}",
            "unknown, an earlier script replaced window events",
        ),
    ] {
        add(&context, &tab, script(mock)).await.unwrap();
        add(&context, &tab, script("null.x")).await.unwrap();
        context.reload(&tab).await.unwrap();
        assert_eq!(
            errors().await.pop().unwrap().as_deref(),
            Some(said),
            "{mock}"
        );
        change(&context, &tab, SetupChange::Remove(None)).await;
    }
}

#[tokio::test]
async fn adding_to_an_unloaded_tab_loads_nothing() {
    let (port, requests) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(Some(&here)).await.unwrap();
    add(&context, &tab, storage("local_storage", &here, "seed"))
        .await
        .unwrap();
    let other = context.open_tab(None).await.unwrap();
    let before = requests.lock().unwrap().len();
    add(&context, &tab, script("const x = ;"))
        .await
        .unwrap_err();
    let listed = add(&context, &tab, script("window.marker = 1"))
        .await
        .unwrap();
    assert_eq!(
        (listed.added.as_deref(), listed.items.len()),
        (Some("s2"), 2)
    );
    assert_eq!(requests.lock().unwrap().len(), before);
    context.close_tab(&other).await.unwrap();
    context.reload(&tab).await.unwrap();
    let report = json!({ "cookie": "", "local": "seed", "session": null, "marker": 1 });
    assert_eq!(found(&context, &tab).await, report);
}

/// The caller leaves while an earlier script still runs: what comes after it
/// happens in a page nobody waits for, and counts all the same.
#[tokio::test]
async fn a_restore_given_up_in_its_first_script_is_followed_to_its_end() {
    let (port, requests) = serve().await;
    let (chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(Some(&here)).await.unwrap();
    let one_tab = chromium.page_count().await.unwrap();
    let slow = "const x = new XMLHttpRequest(); x.open('GET', '/started', false); x.send();\
        const end = Date.now() + 1000; while (Date.now() < end) {}";
    add(&context, &tab, script(slow)).await.unwrap();
    let slow = change(&context, &tab, SetupChange::List).await.items[0]
        .id
        .clone();
    add(&context, &tab, storage("local_storage", &here, "seed"))
        .await
        .unwrap();
    let count = "const n = Number(localStorage.getItem('n')) + 1;\
        if (localStorage.getItem('k') === 'seed') {\
            localStorage.setItem('n', n); localStorage.setItem('k', 'page' + n); }";
    add(&context, &tab, script(count)).await.unwrap();
    let other = context.open_tab(None).await.unwrap();
    context.close_tab(&other).await.unwrap();
    tokio::select! {
        _ = context.snapshot(&tab) => panic!("the script still runs"),
        () = asked(&requests, "/started") => {}
    }
    // Under the cap of one, another tab waits for that page too.
    let next = context.open_tab(None).await.unwrap();
    assert_eq!(chromium.page_count().await.unwrap(), one_tab);
    context.close_tab(&next).await.unwrap();
    let left = change(&context, &tab, SetupChange::Remove(Some(slow))).await;
    let ids: Vec<_> = left.items.iter().map(|i| &*i.id).collect();
    assert_eq!(ids, ["s3"], "written, though nobody waited");
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(found(&context, &tab).await["local"], "page1");
}
