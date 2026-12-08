use std::time::{Duration, Instant};

use clast_browser_engine::{Context, Engine, EngineError, Level, TabId};
use clast_browser_engine_webkit::{WebKitContext, WebKitEngine};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{fixture_url, ref_of};

/// The tab's console once `last` is its newest message: the level, the text
/// without an error's stack, and the script.
async fn console_until(
    context: &WebKitContext,
    tab: &TabId,
    last: &str,
) -> Vec<(Level, String, Option<String>)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = context.console(tab).await.unwrap();
        assert!(!log.missed_events);
        if log.entries.last().is_some_and(|m| m.text == last) {
            let first_line = |text: &str| text.lines().next().unwrap_or_default().to_owned();
            let entries = log.entries.into_iter();
            return entries
                .map(|m| (m.level, first_line(&m.text), m.url))
                .collect();
        }
        assert!(Instant::now() < deadline, "no {last:?}: {:?}", log.entries);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Serves the fixture over HTTP: WebKit hides what a script on a `file:` page
/// threw, as it does for a script from another origin.
async fn serve_fixture() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/console.html", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let page = include_str!("../../../../fixtures/console.html");
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
        let response = format!("{head}\r\nContent-Length: {}\r\n\r\n{page}", page.len());
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0; 4096]).await;
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    url
}

pub(super) async fn the_console_is_recorded_as_on_chromium(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let url = serve_fixture().await;
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let recorded = console_until(&context, &tab, "done").await;
    let (framed, page): (Vec<_>, Vec<_>) = recorded
        .iter()
        .cloned()
        .partition(|(_, text, _)| text == "in a frame");
    assert_eq!(framed.len(), 1, "{recorded:?}");
    let expected = [
        (Level::Debug, "debug 1 true null undefined 12n"),
        (Level::Info, "log Object Array(2) Map"),
        (Level::Warning, "warn"),
        (Level::Error, "fails 2"),
        (Level::Error, "console.assert"),
        (Level::Error, "TypeError: logged"),
        (Level::Error, "AbortError: gone"),
        (Level::Info, &*format!("{} …", "x".repeat(8192))),
        (Level::Info, "Object"),
        (Level::Info, "0 false log true"),
        (Level::Info, "after tampering Object"),
        (Level::Info, "getters 0"),
        (Level::Error, "Error: thrown"),
        (Level::Error, "Uncaught (in promise) Error: rejected"),
        (Level::Info, "done"),
    ]
    .map(|(level, text)| {
        // Logged with stacks turned off, so its script is unknown.
        let script = (!text.starts_with("after tampering")).then(|| url.clone());
        (level, text.to_owned(), script)
    });
    assert_eq!(page, expected);

    let snapshot = context.snapshot(&tab).await.unwrap().text;
    let button = |name: &str| {
        let line = snapshot.lines().find(|l| l.contains(name)).unwrap();
        ref_of(line).to_owned()
    };
    // What a password field held is hidden, should the page log it.
    let field = button("textbox \"Password\"");
    context.fill(&tab, &field, "hunter 2&2").await.unwrap();
    context.click(&tab, &button("\"Say\"")).await.unwrap();
    console_until(&context, &tab, "typed [secret]").await;

    // A dialog blocks the page, not its console.
    let opened = context.click(&tab, &button("\"Alert\"")).await;
    assert!(matches!(opened, Err(EngineError::DialogOpened(_))));
    console_until(&context, &tab, "before the alert").await;
    context.answer_dialog(&tab, true, None).await.unwrap();

    // A new document adds to what the tab logged before.
    context
        .navigate(&tab, &fixture_url("counter.html"))
        .await
        .unwrap();
    assert_eq!(
        console_until(&context, &tab, "leaving").await[..recorded.len()],
        recorded
    );

    // A flood leaves the newest messages, in order.
    let tab = context.open_tab(Some(&url)).await.unwrap();
    console_until(&context, &tab, "done").await;
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    let line = snapshot.lines().find(|l| l.contains("\"Flood\"")).unwrap();
    context.click(&tab, ref_of(line)).await.unwrap();
    let flood = console_until(&context, &tab, "flood 4999").await;
    let texts: Vec<_> = flood.into_iter().map(|(_, text, _)| text).collect();
    let newest: Vec<_> = (4000..5000).map(|i| format!("flood {i}")).collect();
    assert_eq!(texts, newest);
    println!("the_console_is_recorded_as_on_chromium passed");
}
