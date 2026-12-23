//! #618: what a tab of a test workspace starts with is there before the
//! page's first script, and a cookie before its first request.

use std::sync::{Arc, Mutex};

use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{Context, Engine, TabId, TestSetup};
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
    let item = serde_json::from_value(item).unwrap();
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
    let want = [
        ("/", "hidden=1 plain=1".to_owned()),
        ("/deep", "deep=1 hidden=1 plain=1".to_owned()),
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
    ] {
        let refused = add(&context, &tab, bad).await.unwrap_err();
        assert!(refused.contains("refused the cookie"), "{refused}");
    }
    // A time in the past deletes the cookie under the same key.
    let gone = cookie("plain", json!({ "expires": 1 }));
    add(&context, &tab, gone).await.unwrap();
    context.navigate(&tab, &here).await.unwrap();
    assert_eq!(cookies.lock().unwrap()[0].1, "hidden=1");
}

#[tokio::test]
async fn a_failed_item_says_so_and_changes_nothing_else() {
    let (port, _) = serve().await;
    let (_chromium, context) = launch().await;
    let here = format!("http://127.0.0.1:{port}");
    let tab = context.open_tab(None).await.unwrap();
    let why = add(&context, &tab, script("let a = 1;\nlet hunter2 hunter3")).await;
    let why = why.unwrap_err();
    assert_eq!(
        why,
        "SyntaxError: Unexpected identifier at line 2 of source"
    );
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
