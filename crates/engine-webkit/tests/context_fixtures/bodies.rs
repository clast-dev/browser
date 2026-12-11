use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_engine::{BodyContent, Context, Engine, EngineError, NetworkRequest, TabId};
use clast_browser_engine_webkit::{WebKitContext, WebKitEngine};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::fixture_url;

const PAGE: &str = r#"<!doctype html>
<title>Loading</title>
<link rel="stylesheet" href="/style.css" />
<script>window.inline = 'INLINE_SCRIPT';</script>
<script src="/app.js"></script>
<script src="/uncached.js"></script>
<script src="/silence.js"></script>
<script>
	(async () => {
		await (await fetch('/api')).text();
		await new Promise((done) => {
			const xhr = new XMLHttpRequest();
			xhr.open('GET', '/xhr');
			xhr.onloadend = done;
			xhr.send();
		});
		// A page can change its own DOM; WebKit's copy of the document stays.
		document.querySelectorAll('script').forEach((script) => script.remove());
		// The address changes without a new document.
		history.pushState(null, '', '/pushed?x=1');
		document.title = 'Loaded';
	})();
</script>"#;

const APP: &str = "window.app = () => 'EXTERNAL_SCRIPT_SOURCE';";
const UNCACHED: &str = "window.uncached = 'NO_STORE_SOURCE';";
/// Valid UTF-8 that is not text, like silent 16-bit PCM.
const SILENCE: &str = "\0\0\0\0\0\0\0\0";
const STYLE: &str = "p { color: red } /* STYLE_SOURCE */";

/// Serves the fixture, and keeps the path of every request it gets.
async fn serve() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                seen.lock().unwrap().push(path.clone());
                let (mime, cache, body) = match &*path {
                    "/silence.js" => ("text/javascript", "max-age=600", SILENCE),
                    "/" => ("text/html", "max-age=600", PAGE),
                    "/app.js" => ("text/javascript", "max-age=600", APP),
                    "/uncached.js" => ("text/javascript", "no-store", UNCACHED),
                    "/style.css" => ("text/css", "max-age=600", STYLE),
                    "/api" => (
                        "application/json",
                        "no-store",
                        "{\"fetched\":\"FETCH_BODY\"}",
                    ),
                    _ => ("application/json", "no-store", "{\"xhr\":\"XHR_BODY\"}"),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nCache-Control: {cache}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (base, asked)
}

async fn loaded(context: &WebKitContext, tab: &TabId) -> Vec<NetworkRequest> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let log = context.network(tab).await.unwrap();
        let settled = log
            .entries
            .iter()
            .all(|r| r.status.is_some() || r.failure.is_some());
        if settled && context.tab_info(tab).await.unwrap().title == "Loaded" {
            return log.entries;
        }
        assert!(Instant::now() < deadline, "not loaded: {:?}", log.entries);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn text(content: BodyContent) -> String {
    match content {
        BodyContent::Text(text) => text,
        BodyContent::Binary(bytes) => panic!("binary body: {} bytes", bytes.len()),
    }
}

/// Reads what WebKit keeps of a response without a request, a page-visible
/// hook or Web Inspector: the original document, and the scripts and style
/// sheets its archive holds. Fetch and XHR responses are not kept.
pub(super) async fn response_bodies_are_read_without_asking_again(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let (base, asked) = serve().await;
    let tab = context.open_tab(Some(&format!("{base}/"))).await.unwrap();
    let all = loaded(&context, &tab).await;
    let sent = asked.lock().unwrap().clone();
    let find = |path: &str, kind: &str| {
        all.iter()
            .find(|r| r.url == format!("{base}{path}") && r.resource_type == kind)
            .unwrap_or_else(|| panic!("{path} is not in {all:?}"))
            .id
            .clone()
    };

    let document = context
        .response_body(&tab, &find("/", "Document"), 1 << 20)
        .await
        .unwrap();
    assert_eq!(document.url, format!("{base}/"));
    // The page set its title and removed its scripts: WebKit's copy of the
    // response is what the server sent, not the DOM.
    assert_eq!(text(document.content), PAGE);
    for (path, kind, source) in [
        ("/app.js", "Script", APP),
        ("/uncached.js", "Script", UNCACHED),
        ("/style.css", "Stylesheet", STYLE),
    ] {
        let body = context
            .response_body(&tab, &find(path, kind), 1 << 20)
            .await
            .unwrap();
        assert!(!body.truncated, "{path}");
        assert_eq!(text(body.content), source, "{path}");
    }
    // Valid UTF-8 with control bytes is binary, not text for the service.
    let silence = context
        .response_body(&tab, &find("/silence.js", "Script"), 1 << 20)
        .await
        .unwrap();
    assert!(matches!(silence.content, BodyContent::Binary(ref b) if b == SILENCE.as_bytes()));
    let cut = context
        .response_body(&tab, &find("/app.js", "Script"), 8)
        .await
        .unwrap();
    assert!(cut.truncated);
    assert_eq!(text(cut.content), &APP[..8]);

    // WebKit keeps no fetch or XHR response, and a made-up id is unknown.
    for (path, kind) in [("/api", "Fetch"), ("/xhr", "XHR")] {
        let error = context
            .response_body(&tab, &find(path, kind), 10)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, EngineError::Engine(m) if m.contains("is not available")),
            "{path}: {error}"
        );
    }
    let error = context.response_body(&tab, "nope", 10).await.unwrap_err();
    assert!(matches!(error, EngineError::UnknownRequest(_)), "{error}");

    // Nothing above asked the server for anything.
    assert_eq!(*asked.lock().unwrap(), sent, "a body was requested again");

    // A script of a document that is gone is not another document's.
    let script = find("/app.js", "Script");
    context
        .navigate(&tab, &fixture_url("counter.html"))
        .await
        .unwrap();
    let error = context.response_body(&tab, &script, 10).await.unwrap_err();
    assert!(
        matches!(&error, EngineError::Engine(m) if m.contains("document that is gone")),
        "{error}"
    );
    println!("response_bodies_are_read_without_asking_again passed");
}
