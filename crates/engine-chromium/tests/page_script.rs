use std::time::Duration;

use clast_browser_engine::{Context, Engine, EngineError, PageScriptValue, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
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
        .run_page_script(&tab, "throw Error('例'.repeat(1 << 20))", TEST_LIMIT)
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
                        try { eval("document.title = 'allowed'"); }
                        catch { document.title = 'blocked'; }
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
    let error = context
        .run_page_script(&tab, "document.title = 'ran'", TEST_LIMIT)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("blocked by the page's script policy"),
        "{error}"
    );
    assert_eq!(context.tab_info(&tab).await.unwrap().title, "ready");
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
            if title != "ready" {
                return title;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let title = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap();
    assert_eq!(title, "blocked", "{policy}");
    server.abort();
}

#[tokio::test]
async fn page_script_recovers_after_sync_async_and_idle_timeouts() {
    let (_chromium, context) = context().await;
    let tab = context.open_tab(None).await.unwrap();
    let other = context.open_tab(None).await.unwrap();
    for source in [
        "for (;;) {}",
        "(async () => { await new Promise(resolve => setTimeout(resolve, 10)); for (;;) {} })()",
        "new Promise(() => {})",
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
            "JSON.stringify = () => 'a'.repeat(1 << 20); 1",
            TEST_LIMIT,
        )
        .await
        .unwrap();
    let error = context
        .run_page_script(&tab, "42", TEST_LIMIT)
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
