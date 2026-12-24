use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{Chord, Context, Engine, EngineError, PageScriptValue, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

async fn context() -> (Chromium, ChromiumContext) {
    let chrome = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let chromium = Chromium::launch(&chrome, &LaunchOptions::default())
        .await
        .unwrap();
    let context = chromium.create_context().await.unwrap();
    (chromium, context)
}

const TEST_LIMIT: Duration = Duration::from_secs(10);

async fn assert_number(context: &ChromiumContext, tab: &TabId, source: &str, expected: i32) {
    let (_, value) = context
        .run_page_script(tab, source, TEST_LIMIT)
        .await
        .unwrap();
    assert!(matches!(value, PageScriptValue::Returned(value) if value == expected));
}

/// #685: the reply has what the script itself threw or rejected, the console
/// what its code does later.
#[tokio::test]
async fn an_error_shows_in_the_reply_or_in_the_console_not_in_both() {
    let (_chromium, context) = context().await;
    let page = "data:text/html,<script>window.saved = new Error('replied')</script>";
    let tab = context.open_tab(Some(page)).await.unwrap();
    for source in [
        "setTimeout(() => { throw new Error('late') }, 100); 1",
        "Promise.reject(new Error('stray')); 1",
        "setTimeout(() => { throw 'plain' }, 1); 1",
        "setTimeout(() => { throw () => 'setTimeout' }, 1); 1",
    ] {
        assert_number(&context, &tab, source, 1).await;
    }
    for source in [
        "throw new Error('replied')",
        "Promise.reject(new Error('replied'))",
        "Promise.reject(saved)",
        "(async () => { throw new Error('replied') })()",
        "new Promise((_, no) => setTimeout(() => no(new Error('replied')), 150))",
    ] {
        let (_, value) = context
            .run_page_script(&tab, source, TEST_LIMIT)
            .await
            .unwrap();
        let (PageScriptValue::Threw(text) | PageScriptValue::Rejected(text)) = value else {
            panic!("{source} gave {value:?}");
        };
        assert_eq!(text, "Error: replied");
    }
    let listed = context.console(&tab).await.unwrap().entries;
    let mut first_lines: Vec<_> = listed
        .iter()
        .map(|m| m.text.lines().next().unwrap_or_default())
        .collect();
    first_lines.sort_unstable();
    let expected = [
        "Error: late",
        "Error: stray",
        "Uncaught function",
        "Uncaught plain",
    ];
    assert_eq!(first_lines, expected);
    assert!(
        listed.iter().all(|m| !m.text.contains("setTimeout")),
        "{listed:?}"
    );
}

#[tokio::test]
async fn page_script_respects_script_src_self() {
    strict_page("script-src 'self'").await;
}

#[tokio::test]
async fn page_script_respects_trusted_types() {
    strict_page("script-src 'self'; require-trusted-types-for 'script'").await;
}

#[tokio::test]
async fn page_script_bounds_exception_text_when_the_page_changes_string_helpers() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    assert_number(
        &context,
        &tab,
        "TextEncoder.prototype.encodeInto = () => ({read: 1 << 20}); 1",
        1,
    )
    .await;
    let (_, value) = context
        .run_page_script(&tab, "throw Error('例'.repeat(1 << 16))", TEST_LIMIT)
        .await
        .unwrap();
    let PageScriptValue::Threw(detail) = value else {
        panic!("expected an exception, got {value:?}");
    };
    assert!(detail.starts_with("Error: 例") && detail.len() <= 2048);
}

async fn strict_page(policy: &'static str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            let (mime, body) = if request.starts_with("GET /fixture.js ") {
                (
                    "text/javascript",
                    r#"
                    document.querySelector('#check').onclick = () => {
                        let blocked = [];
                        try { eval("0"); } catch { blocked.push("eval"); }
                        try { Function("return 0")(); } catch { blocked.push("Function"); }
                        document.title = blocked.join(" ");
                    };
                    document.title = 'ready';
                "#,
                )
            } else {
                (
                    "text/html",
                    r#"<button id="check">Check eval</button><script src="/fixture.js"></script>"#,
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Security-Policy: {policy}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.get_mut().write_all(response.as_bytes()).await;
        }
    });
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let waiting = async {
        while context.tab_info(&tab).await.unwrap().title != "ready" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap();
    for (source, expected) in [
        (
            "document.querySelector('#check').dataset.state = 'tested'; 1",
            "1",
        ),
        (
            "await Promise.resolve(document.querySelector('#check').dataset.state)",
            r#""tested""#,
        ),
        ("Promise.resolve({ok: true})", r#"{"ok":true}"#),
        ("null", "null"),
        (
            "document.querySelector('#check').click(); document.title",
            r#""eval Function""#,
        ),
        (
            "({toJSON() { document.querySelector('#check').click(); return document.title; }})",
            r#""eval Function""#,
        ),
        ("document.title = 'ran'", r#""ran""#),
    ] {
        let (_, value) = context
            .run_page_script(&tab, source, TEST_LIMIT)
            .await
            .unwrap();
        let expected = serde_json::from_str::<serde_json::Value>(expected).unwrap();
        assert!(
            matches!(&value, PageScriptValue::Returned(value) if *value == expected),
            "{policy}, {source}: {value:?}"
        );
    }
    for (source, expected) in [
        ("throw Error('fixture error')", "Error: fixture error"),
        (
            "await Promise.reject('fixture rejection')",
            "fixture rejection",
        ),
        (
            "await Promise.reject(Error('fixture error'))",
            "Error: fixture error",
        ),
        ("eval('0')", "EvalError:"),
        ("Function('return 0')()", "EvalError:"),
    ] {
        let (_, value) = context
            .run_page_script(&tab, source, TEST_LIMIT)
            .await
            .unwrap();
        assert!(
            matches!(&value, PageScriptValue::Threw(detail) if detail.starts_with(expected)),
            "{policy}, {source}: {value:?}"
        );
    }
    let (_, value) = context
        .run_page_script(&tab, "Promise.reject('fixture rejection')", TEST_LIMIT)
        .await
        .unwrap();
    assert!(matches!(value, PageScriptValue::Rejected(detail) if detail == "fixture rejection"));
    let (_, value) = context
        .run_page_script(&tab, "void 0", TEST_LIMIT)
        .await
        .unwrap();
    assert!(matches!(value, PageScriptValue::Undefined));
    let snap = context.snapshot(&tab).await.unwrap().text;
    let button = snap
        .lines()
        .find(|line| line.contains("Check eval"))
        .unwrap();
    let reference = button
        .split("[ref=")
        .nth(1)
        .unwrap()
        .split(']')
        .next()
        .unwrap();
    context.click(&tab, reference).await.unwrap();
    let waiting = async {
        loop {
            let title = context.tab_info(&tab).await.unwrap().title;
            if title != "ran" {
                return title;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let title = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap();
    assert_eq!(title, "eval Function", "{policy}");
    server.abort();
}

#[tokio::test]
async fn page_script_bindings_survive_calls_until_navigation() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    assert_number(&context, &tab, "const fixture = 4; fixture", 4).await;
    assert_number(&context, &tab, "fixture", 4).await;
    assert_number(&context, &tab, "const fixture = 7; fixture", 7).await;
    context.navigate(&tab, "about:blank").await.unwrap();
    let (_, value) = context
        .run_page_script(&tab, "typeof fixture", TEST_LIMIT)
        .await
        .unwrap();
    assert!(matches!(value, PageScriptValue::Returned(value) if value == "undefined"));
}

#[tokio::test]
async fn page_script_serializes_calls_in_the_same_tab() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    let first = context.run_page_script(
        &tab,
        "document.title = 'waiting'; await new Promise(resolve => document.onkeydown = resolve); document.title = 'done'",
        TEST_LIMIT,
    );
    let queued = async {
        while context.tab_info(&tab).await.unwrap().title != "waiting" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let next = context.run_page_script(&tab, "document.title", TEST_LIMIT);
        tokio::pin!(next);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next)
                .await
                .is_err()
        );
        context
            .press(&tab, None, &"Enter".parse::<Chord>().unwrap())
            .await
            .unwrap();
        let (_, value) = next.await.unwrap();
        assert!(matches!(value, PageScriptValue::Returned(value) if value == "done"));
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(first, queued)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[tokio::test]
async fn page_script_recovers_after_sync_async_and_idle_timeouts() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    let other = context.open_tab(None).await.unwrap();
    for source in [
        "for (;;) {}",
        "await new Promise(resolve => setTimeout(resolve, 10)); document.title = 'resumed'; for (;;) {}",
        "await new Promise(() => {})",
        "new Promise(() => {})",
        "({toJSON() { for (;;) {} }})",
    ] {
        let run = context.run_page_script(&tab, source, Duration::from_secs(1));
        let error = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(error, EngineError::Timeout(_)),
            "{source}: {error}"
        );
        assert_number(&context, &tab, "1", 1).await;
        if source.contains("document.title") {
            assert_eq!(context.tab_info(&tab).await.unwrap().title, "resumed");
        }
        context.navigate(&tab, "about:blank").await.unwrap();
        assert_number(&context, &tab, "2", 2).await;
        assert_number(&context, &other, "3", 3).await;
    }
}

#[tokio::test]
async fn page_script_bounds_replies_and_interrupts_on_navigation() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    for source in [
        "'a'.repeat(1 << 20)",
        "'\\n'.repeat(8192)",
        "Promise.resolve({deep: ['a'.repeat(1 << 20)]})",
    ] {
        let error = context
            .run_page_script(&tab, source, TEST_LIMIT)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("too large"), "{error}");
    }
    context
        .run_page_script(
            &tab,
            "JSON.stringify = () => 'a'.repeat(1 << 20); void 0",
            TEST_LIMIT,
        )
        .await
        .unwrap();
    let error = context
        .run_page_script(&tab, "({answer: 42})", TEST_LIMIT)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("too large"), "{error}");
    let run = context.run_page_script(
        &tab,
        "document.title = 'running'; new Promise(() => {})",
        TEST_LIMIT,
    );
    let navigate = async {
        while context.tab_info(&tab).await.unwrap().title != "running" {
            tokio::task::yield_now().await;
        }
        context.navigate(&tab, "about:blank").await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run, navigate)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert!(matches!(error, EngineError::Interrupted(_)), "{error}");
    assert_number(&context, &tab, "4", 4).await;
}

/// Serves `/` at once, and other paths once `answer` is notified: `/slow` as a
/// page, `/empty` as a 204 and `/hold`. `asked` counts the requests for the
/// first two, and `busy` the ones for `/busy`.
struct SlowPages {
    base: String,
    asked: Arc<tokio::sync::Semaphore>,
    busy: Arc<tokio::sync::Semaphore>,
    answer: Arc<tokio::sync::Semaphore>,
}

async fn slow_pages() -> SlowPages {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pages = SlowPages {
        base: format!("http://{}/", listener.local_addr().unwrap()),
        asked: Arc::new(tokio::sync::Semaphore::new(0)),
        busy: Arc::new(tokio::sync::Semaphore::new(0)),
        answer: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (asked, busy, answer) = (
        pages.asked.clone(),
        pages.busy.clone(),
        pages.answer.clone(),
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (asked, busy, answer) = (asked.clone(), busy.clone(), answer.clone());
            tokio::spawn(async move {
                let mut request = [0; 2048];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let page = |title: &str| {
                    let body = format!("<title>{title}</title>");
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close";
                    format!("{head}\r\ncontent-length: {}\r\n\r\n{body}", body.len())
                };
                let reply =
                    if request.starts_with("GET /slow ") || request.starts_with("GET /empty ") {
                        asked.add_permits(1);
                        answer.acquire().await.unwrap().forget();
                        if request.starts_with("GET /slow ") {
                            page("slow")
                        } else {
                            "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".into()
                        }
                    } else {
                        if request.starts_with("GET /busy ") {
                            busy.add_permits(1);
                        } else if request.starts_with("GET /hold ") {
                            answer.acquire().await.unwrap().forget();
                        }
                        page("first")
                    };
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    pages
}

/// Runs `source` on the tab once no other document loads.
async fn run_when_shown(context: &ChromiumContext, tab: &TabId, source: &str) -> PageScriptValue {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        match context
            .run_page_script(tab, source, Duration::from_secs(5))
            .await
        {
            Ok((_, value)) => return value,
            Err(EngineError::Busy(_) | EngineError::Interrupted(_))
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("{source}: {error}"),
        }
    }
}

#[tokio::test]
async fn page_script_is_refused_while_another_document_loads() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    let url = format!("{}slow", pages.base);
    let load = context.navigate(&tab, &url);
    let script = async {
        pages.asked.acquire().await.unwrap().forget();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !context.opening(&tab).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the load is reported");
        let refused = context
            .run_page_script(&tab, "document.title", TEST_LIMIT)
            .await;
        pages.answer.add_permits(1);
        refused
    };
    let (loaded, refused) = tokio::join!(load, script);
    loaded.unwrap();
    assert!(matches!(refused, Err(EngineError::Busy(_))), "{refused:?}");
    let title = run_when_shown(&context, &tab, "document.title").await;
    assert!(matches!(title, PageScriptValue::Returned(title) if title == "slow"));
}

/// Defines `signal()`, which returns once the server has seen `/busy`.
const SIGNAL: &str = "const signal = (path = '/busy') => { \
                      const request = new XMLHttpRequest(); \
                      request.open('GET', path, false); request.send(); };";

/// Runs `script`, whose `signal()` blocks the page until the server has seen
/// it. The tab then navigates to `path`, which answers once the script ended.
async fn navigate_during(
    context: &ChromiumContext,
    tab: &TabId,
    pages: &SlowPages,
    path: &str,
    script: &str,
) -> EngineError {
    let source = format!("globalThis.kept = 6; {SIGNAL} {script}");
    let script = async {
        let limit = Duration::from_secs(20);
        let ended = context.run_page_script(tab, &source, limit).await;
        pages.answer.add_permits(1);
        ended.unwrap_err()
    };
    let load = async {
        tokio::time::timeout(Duration::from_secs(15), pages.busy.acquire())
            .await
            .expect("the script signals")
            .unwrap()
            .forget();
        let url = format!("{}{path}", pages.base);
        // A 204 answer ends no load.
        let _ = tokio::time::timeout(Duration::from_secs(5), context.navigate(tab, &url)).await;
    };
    tokio::join!(script, load).0
}

#[tokio::test]
async fn page_script_ended_by_a_slow_navigation_leaves_a_usable_tab() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    // An empty answer keeps the document that ran the script.
    for (path, busy, kept) in [
        ("empty", "signal(); await new Promise(() => {})", 6),
        ("empty", "signal(); for (;;) {}", 6),
        ("slow", "signal(); for (;;) {}", 0),
    ] {
        let error = navigate_during(&context, &tab, &pages, path, busy).await;
        assert!(
            matches!(error, EngineError::Interrupted(_)),
            "{path}, {busy}: {error}"
        );
        let value = run_when_shown(&context, &tab, "globalThis.kept ?? 0").await;
        assert!(
            matches!(&value, PageScriptValue::Returned(value) if *value == kept),
            "{path}, {busy}: {value:?}"
        );
    }
}

const STUCK: &str = "throw Object.defineProperty(new Error(), 'name', \
                     {get() { signal(); for (;;) {} }})";

#[tokio::test]
async fn a_page_that_cannot_be_stopped_during_a_load_loads_again() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    let error = navigate_during(&context, &tab, &pages, "empty", STUCK).await;
    assert!(error.to_string().contains("loads it again"), "{error}");
    // The next command loads the page of the tab, without a navigation.
    let title = run_when_shown(&context, &tab, "document.title").await;
    assert!(matches!(title, PageScriptValue::Returned(title) if title == "first"));
}

#[tokio::test]
async fn a_script_that_loops_as_another_document_shows_leaves_a_usable_tab() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    let limit = Duration::from_secs(5);
    let getter = "throw Object.defineProperty(new Error(), 'name', {get() { for (;;) {} }})";
    for busy in ["for (;;) {}", getter, "for (;;) {}", getter] {
        // `/next` answers at once, so the loop races its commit.
        let source =
            format!("await new Promise((r) => setTimeout(r, 10)); location.href = '/next'; {busy}");
        let _ = context.run_page_script(&tab, &source, limit).await;
        let value =
            tokio::time::timeout(Duration::from_secs(20), run_when_shown(&context, &tab, "7"))
                .await
                .unwrap_or_else(|_| panic!("the tab stays stuck after {busy}"));
        assert!(matches!(value, PageScriptValue::Returned(value) if value == 7));
    }
}

/// Runs `work` in the page's own task, and returns once that keeps the page
/// busy. The delay lets this script answer first. The page asks the server:
/// on Windows a busy page's title can reach the browser only once it is free.
async fn keep_busy(context: &ChromiumContext, tab: &TabId, pages: &SlowPages, work: &str) {
    let source = format!("setTimeout(() => {{ {SIGNAL} signal(); {work} }}, 500); 7");
    assert_number(context, tab, &source, 7).await;
    tokio::time::timeout(Duration::from_secs(20), pages.busy.acquire())
        .await
        .expect("the page gets busy")
        .unwrap()
        .forget();
}

/// Keeps the page busy until `answer` is notified. It waits for the server: a
/// loop until some time can end before a slow machine runs the test on.
const HOLD: &str = "signal('/hold'); document.title = 'page done'";

/// The page's title once the page can answer.
async fn assert_title(context: &ChromiumContext, tab: &TabId, expected: &str) {
    let title = context
        .run_page_script(tab, "document.title", Duration::from_secs(20))
        .await
        .unwrap()
        .1;
    assert!(
        matches!(&title, PageScriptValue::Returned(title) if title == expected),
        "{title:?}"
    );
}

#[tokio::test]
async fn an_ended_call_leaves_no_script_queued_behind_a_busy_page() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    keep_busy(&context, &tab, &pages, HOLD).await;
    let late = "const end = Date.now() + 300; while (Date.now() < end); document.title = 'late'";
    let error = context
        .run_page_script(&tab, late, Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::Timeout(_)), "{error}");
    context.wait_page_script_idle(&tab).await.unwrap();
    pages.answer.add_permits(1);
    assert_title(&context, &tab, "page done").await;
}

#[tokio::test]
async fn a_busy_page_keeps_its_own_work_when_a_script_cannot_start() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    keep_busy(&context, &tab, &pages, HOLD).await;
    let error = context
        .run_page_script(&tab, "document.title = 'late'", Duration::from_millis(120))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("the script did not run"), "{error}");
    pages.answer.add_permits(1);
    assert_title(&context, &tab, "page done").await;
}

#[tokio::test]
async fn a_stuck_page_that_a_stream_holds_is_unloaded_once_the_stream_ends() {
    let (_chromium, context) = context().await;
    let tab = context
        .open_tab(Some("data:text/html,<title>first</title>"))
        .await
        .unwrap();
    let stream = context.frames(&tab).await.unwrap();
    let getter = "throw Object.defineProperty(new Error(), 'name', {get() { for (;;) {} }})";
    let held = context
        .run_page_script(&tab, getter, Duration::from_secs(1))
        .await
        .unwrap_err()
        .to_string();
    assert!(held.contains("end that and run a script again"), "{held}");
    drop(stream);
    let unloaded = context
        .run_page_script(&tab, "7", TEST_LIMIT)
        .await
        .unwrap_err()
        .to_string();
    assert!(unloaded.contains("loads it again"), "{unloaded}");
    assert_number(&context, &tab, "7", 7).await;
}

#[tokio::test]
async fn closing_the_tab_ends_leftover_code_that_never_ends() {
    let pages = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    keep_busy(&context, &tab, &pages, "for (;;) {}").await;
    let error = context
        .run_page_script(&tab, "7", Duration::from_millis(200))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("close the tab if it stays busy"), "{error}");
    tokio::time::timeout(Duration::from_secs(10), context.close_tab(&tab))
        .await
        .expect("the tab closes")
        .unwrap();
    let tab = context.open_tab(Some(&pages.base)).await.unwrap();
    assert_number(&context, &tab, "7", 7).await;
}
