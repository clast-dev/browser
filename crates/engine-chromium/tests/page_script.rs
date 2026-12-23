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

const TEST_LIMIT: Duration = Duration::from_secs(2);

async fn assert_number(context: &ChromiumContext, tab: &TabId, source: &str, expected: i32) {
    let (_, value) = context
        .run_page_script(tab, source, TEST_LIMIT)
        .await
        .unwrap();
    assert!(matches!(value, PageScriptValue::Returned(value) if value == expected));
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
        let run = context.run_page_script(&tab, source, Duration::from_millis(150));
        let error = tokio::time::timeout(Duration::from_secs(3), run)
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

/// Serves `/` at once, `/slow` as a page after a second and any other path as
/// an empty 204 answer after a second.
async fn slow_pages() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 2048];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let answer = if request.starts_with("GET / ") {
                    "200 OK\r\ncontent-type: text/html\r\ncontent-length: 20\r\n\r\n<title>first</title>"
                } else {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if request.starts_with("GET /slow ") {
                        "200 OK\r\ncontent-type: text/html\r\ncontent-length: 19\r\n\r\n<title>slow</title>"
                    } else {
                        "204 No Content\r\n\r\n"
                    }
                };
                let answer = answer.replacen("\r\n", "\r\nconnection: close\r\n", 1);
                let _ = stream
                    .write_all(format!("HTTP/1.1 {answer}").as_bytes())
                    .await;
            });
        }
    });
    base
}

#[tokio::test]
async fn page_script_waits_for_a_document_that_is_loading() {
    let base = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&base)).await.unwrap();
    assert_number(&context, &tab, "location.href = '/slow'; 1", 1).await;
    while !context.opening(&tab).await.unwrap() {
        tokio::task::yield_now().await;
    }
    let short = context
        .run_page_script(&tab, "document.title", Duration::from_millis(200))
        .await
        .unwrap_err()
        .to_string();
    assert!(short.contains("still loading another document"), "{short}");
    let limit = Duration::from_secs(5);
    let (_, title) = context
        .run_page_script(&tab, "document.title", limit)
        .await
        .unwrap();
    assert!(matches!(title, PageScriptValue::Returned(title) if title == "slow"));
}

#[tokio::test]
async fn page_script_ended_by_a_slow_navigation_leaves_the_page_alone() {
    let base = slow_pages().await;
    let (_chromium, context) = context().await;
    let tab = context.open_tab(Some(&base)).await.unwrap();
    let limit = Duration::from_secs(5);
    // The answer is empty, so the document that ran the script stays.
    let source = "globalThis.kept = 6; location.href = '/empty'; new Promise(() => {})";
    let error = context
        .run_page_script(&tab, source, limit)
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::Interrupted(_)), "{error}");
    let (_, kept) = context.run_page_script(&tab, "kept", limit).await.unwrap();
    assert!(matches!(kept, PageScriptValue::Returned(kept) if kept == 6));
    // A loop that also navigates ends with the document it runs in.
    let source = "location.href = '/slow'; for (;;) {}";
    let _ = context
        .run_page_script(&tab, source, Duration::from_millis(300))
        .await
        .unwrap_err();
    let (_, value) = context.run_page_script(&tab, "7", limit).await.unwrap();
    assert!(matches!(value, PageScriptValue::Returned(value) if value == 7));
}
