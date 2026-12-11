use std::time::{Duration, Instant};

use clast_browser_engine::{Context, Engine, NetworkRequest, TabId};
use clast_browser_engine_webkit::{WebKitContext, WebKitEngine};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{fixture_url, ref_of};

pub(super) async fn an_unparented_view_caps_large_outgoing_request_bodies(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let url = crate::request_fixture::api().await;
    tokio::time::timeout(Duration::from_secs(20), async {
        let tab = context.open_tab(Some(&url)).await.unwrap();
        while context.tab_info(&tab).await.unwrap().title != "Sent" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let log = context.network(&tab).await.unwrap();
        let long = log
            .entries
            .iter()
            .find(|row| row.url.ends_with("/api/long"))
            .unwrap();
        let details = context.request_details(&tab, &long.id).await.unwrap();
        let body = details.steps[0].body.as_ref().unwrap();
        assert_eq!(body.size, Some(70_000));
        assert!(body.truncated);
        assert_eq!(body.bytes.as_deref().map(<[u8]>::len), Some(64 << 10));
    })
    .await
    .expect("unparented WebKit recorded the request");
    println!("an_unparented_view_caps_large_outgoing_request_bodies passed");
}

/// Serves the fixture at `/`, and what it asks for.
async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                if path == "/dropped" {
                    return;
                }
                let (status, mime, body) = match path {
                    "/" => {
                        let page = include_str!("../../../../fixtures/network.html");
                        ("200 OK", "text/html", page)
                    }
                    "/style.css" => ("200 OK", "text/css", "p { color: red }"),
                    "/frame" => ("200 OK", "text/html", "<p>frame</p>"),
                    "/moved" => ("302 Found\r\nLocation: /api", "text/plain", ""),
                    "/missing" => ("404 Not Found", "text/plain", "gone"),
                    _ => ("200 OK", "application/json", "{}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

async fn loaded(context: &WebKitContext, tab: &TabId) -> Vec<NetworkRequest> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let log = context.network(tab).await.unwrap();
        assert!(!log.missed_events);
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

pub(super) async fn requests_are_recorded_as_on_chromium(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let base = serve().await;
    let tab = context.open_tab(Some(&format!("{base}/"))).await.unwrap();
    let all = loaded(&context, &tab).await;
    let mut seen: Vec<_> = all
        .iter()
        .map(|r| {
            let url = r.url.strip_prefix(&base).unwrap_or(&r.url);
            (&*r.method, url, &*r.resource_type, r.status)
        })
        .collect();
    let refused = format!("{}/no-cors", base.replace("127.0.0.1", "localhost"));
    // The parser's requests and the script's run side by side.
    let parsed = |url: &str| ["/style.css", "/frame"].contains(&url);
    let mut subresources: Vec<_> = seen.extract_if(.., |r| parsed(r.1)).collect();
    subresources.sort();
    assert_eq!(
        subresources,
        [
            ("GET", "/frame", "Document", Some(200)),
            ("GET", "/style.css", "Stylesheet", Some(200)),
        ]
    );
    assert_eq!(
        seen,
        [
            ("GET", "/", "Document", Some(200)),
            ("POST", "/api", "Fetch", Some(200)),
            ("PUT", "/xhr", "XHR", Some(200)),
            ("GET", "/moved", "Fetch", Some(302)),
            ("GET", "/api", "Fetch", Some(200)),
            ("GET", "/missing", "Fetch", Some(404)),
            ("GET", &*refused, "Fetch", None),
            ("POST", "/dropped", "Fetch", None),
            ("GET", "/missing", "XHR", Some(404)),
        ]
    );
    let failed: Vec<_> = all.iter().filter(|r| r.failure.is_some()).collect();
    assert_eq!(failed.len(), 2, "{failed:?}");
    let reason = failed[0].failure.as_deref().unwrap();
    assert!(reason.contains("Access-Control-Allow-Origin"), "{reason}");
    assert_eq!(all[0].mime_type.as_deref(), Some("text/html"));

    // A password in a URL is hidden, whatever its parameter is called.
    let snapshot = context.snapshot(&tab).await.unwrap().text;
    let line = |name: &str| snapshot.lines().find(|l| l.contains(name)).unwrap();
    let field = ref_of(line("textbox \"Password\""));
    context.fill(&tab, field, "hunter 2&2").await.unwrap();
    let button = ref_of(line("button \"Sign in\""));
    context.click(&tab, button).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let signed_in = loop {
        let log = context.network(&tab).await.unwrap().entries;
        if let Some(request) = log.into_iter().find(|r| r.url.contains("/sign-in")) {
            break request.url;
        }
        assert!(Instant::now() < deadline, "the form was not sent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(signed_in, format!("{base}/sign-in?field7=[secret]"));

    // A new document adds to what the tab requested before.
    context
        .navigate(&tab, &fixture_url("counter.html"))
        .await
        .unwrap();
    let later = context.network(&tab).await.unwrap().entries;
    let ids = |list: &[NetworkRequest]| list.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&later[..all.len()]), ids(&all));
    println!("requests_are_recorded_as_on_chromium passed");
}
