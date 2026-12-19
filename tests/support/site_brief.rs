use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const COOKIE: &str = "fixture-shop-cookie";
pub const BEARER: &str = "fixture-shop-bearer";
pub const SECRET: &str = "workflow/secret word";
pub const FOREIGN: &str = "foreign-fixture-token";

pub struct Shop {
    address: SocketAddr,
    peer: SocketAddr,
    requests: Arc<AtomicUsize>,
}

impl Shop {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let partner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = partner.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        Self::listen(listener, peer, requests.clone());
        Self::listen(partner, address, requests.clone());
        Self {
            address,
            peer,
            requests,
        }
    }

    fn listen(listener: TcpListener, peer: SocketAddr, seen: Arc<AtomicUsize>) {
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or_default() == 0 {
                        return;
                    }
                    let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let mut size = 0;
                    loop {
                        line.clear();
                        if stream.read_line(&mut line).await.unwrap_or_default() == 0 {
                            return;
                        }
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            size = value.trim().parse::<usize>().unwrap();
                        }
                    }
                    let mut body = vec![0; size];
                    if stream.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let (status, kind, extra, content) = answer(&target, &body, peer);
                    if target != "/favicon.ico" {
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{content}",
                        content.len()
                    );
                    let _ = stream.get_mut().write_all(response.as_bytes()).await;
                });
            }
        });
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn peer_url(&self, path: &str) -> String {
        format!("http://{}{path}", self.peer)
    }

    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }
}

/// An independent script using the origin, endpoint and parameter names
/// learned from the browser's replies.
pub async fn search(origin: &str, path: &str, query: &str, limit: &str, sort: &str) -> Value {
    let authority = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(authority).await.unwrap();
    let request = format!(
        "GET {path}?{query}=lamp&{limit}=2&{sort}=price HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    serde_json::from_str(body).unwrap()
}

fn answer(
    target: &str,
    body: &[u8],
    peer: SocketAddr,
) -> (&'static str, &'static str, String, String) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let json = |body: Value| {
        (
            "200 OK",
            "application/json",
            "access-control-allow-origin: *\r\n".into(),
            body.to_string(),
        )
    };
    match path {
        "/" => (
            "200 OK",
            "text/html",
            format!("set-cookie: sid={COOKIE}; HttpOnly; Path=/\r\n"),
            include_str!("../../fixtures/site-brief-shop.html")
                .replace("__PEER__", &peer.to_string()),
        ),
        "/api/search" => {
            let field = |key| {
                query
                    .split('&')
                    .filter_map(|s| s.split_once('='))
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value)
            };
            let limit = field("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or_default();
            let products = [
                json!({"id": "7", "name": "Desk lamp", "price": 14.5}),
                json!({"id": "saffron-teapot", "name": "Floor lamp", "price": 32}),
            ];
            let q = field("q").unwrap_or_default();
            let mut filtered: Vec<_> = products
                .into_iter()
                .filter(|item| item["name"].as_str().unwrap().ends_with(q))
                .take(limit)
                .collect();
            if field("sort") == Some("price") {
                filtered.sort_by(|a, b| {
                    a["price"]
                        .as_f64()
                        .unwrap()
                        .total_cmp(&b["price"].as_f64().unwrap())
                });
            }
            json(json!({"items": filtered, "total": filtered.len(), "utf8": true}))
        }
        "/api/graphql" => {
            let sent: Value = serde_json::from_slice(body).unwrap();
            if sent["operationName"] == "Prices" {
                json(json!({"data": {"prices": [15, 32]}}))
            } else {
                json(json!({"data": {"stock": true}}))
            }
        }
        "/api/item/7/owners" => json(json!({"owners": {
            "reader@example.test": {"active": true},
            "buyer@example.test": {"active": false},
        }})),
        "/api/item/7/downloads" => json(json!({"count": 42})),
        "/api/external" => json(json!({"availability": true})),
        "/api/refresh" => json(json!({"refreshed": true})),
        "/redaction-fixture" => (
            "200 OK", "text/html", String::new(),
            r#"<input id="private-input" aria-label="Private input"><input id="password" type="password" aria-label="Password">"#.into(),
        ),
        "/redirect-to-shop" => (
            "302 Found", "text/plain", format!("location: http://{peer}/\r\n"), String::new(),
        ),
        "/framed" => (
            "200 OK", "text/html", String::new(),
            format!("<title>Framed</title><iframe src='http://{peer}/frame'></iframe><script>function own(){{return fetch('/api/ownhint')}}</script>"),
        ),
        "/frame" => (
            "200 OK", "text/html", String::new(),
            "<script>function other(){return fetch('/api/framehint')}</script>".into(),
        ),
        "/auth-then-shop" => (
            "200 OK", "text/html", String::new(),
            format!("<title>Auth fixture</title><script>fetch('/api/refresh',{{headers:{{authorization:'Bearer {FOREIGN}'}}}}).then(r=>r.text()).then(()=>{{location='http://{peer}/item/7/feed/{FOREIGN}'}})</script>"),
        ),
        "/fragment-callback" => (
            "200 OK", "text/html", String::new(),
            "<script>history.replaceState(null, '', location.pathname);fetch('/api/vquietcredential').then(r=>r.text()).then(()=>history.replaceState(null, '', '/fragment-ready'))</script>".into(),
        ),
        "/api/vquietcredential" => json(json!({"ready": true})),
        "/body-budget" => (
            "200 OK", "text/html", String::new(),
            // Says what went wrong in the title, which a timed out test prints.
            "<title>Body budget</title><script>(async()=>{\
             const open=new Set(),load=(id,init)=>{open.add(id);return fetch('/api/large?'+id,init).then(r=>r.text())\
             .then(()=>open.delete(id),e=>{document.title='Budget failed: '+id+' '+e;throw e})};\
             setTimeout(()=>{if(open.size&&document.title==='Body budget')document.title='Budget still open: '+[...open]},20000);\
             await Promise.all(Array.from({length:20},(_,i)=>load('id='+i)));\
             await load('latest=1',{method:'POST',body:JSON.stringify({note:'x'.repeat(70000)})});\
             document.title='Budget ready';})()</script>".into(),
        ),
        "/api/large" => json(json!({"payload": "x".repeat(250 << 10)})),
        "/api/foreigncanary" => json(json!({"foreigncanary": true})),
        "/assets/dot" => (
            "200 OK",
            "image/svg+xml",
            if query == "index=0" {
                "set-cookie: static-session=static-shop-cookie-canary; HttpOnly; Path=/assets\r\n"
                    .into()
            } else {
                String::new()
            },
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#.into(),
        ),
        "/elsewhere" => (
            "200 OK",
            "text/html",
            String::new(),
            format!(
                "<title>Another site</title><script>fetch('http://{peer}/api/foreigncanary')</script>"
            ),
        ),
        path if path.starts_with("/api/item/") => json(
            json!({"id": path.rsplit('/').next().unwrap(), "description": "Fixture item description", "available": true}),
        ),
        path if path.starts_with("/api/private/") => {
            let value: Value = serde_json::from_slice(body).unwrap();
            json(json!({"echo": value["fields"], "source": "value-canary"}))
        }
        path if path.starts_with("/item/") => (
            "200 OK",
            "text/html",
            String::new(),
            "<title>Hidden detail title</title>".into(),
        ),
        "/hostprivate" | "/otherprivate" => (
            "200 OK",
            "text/html",
            String::new(),
            "<title>Another caller's tab</title>".into(),
        ),
        "/workflow-departure" => (
            "200 OK", "text/html", String::new(),
            format!("<p id='departure'>Departure</p><a id='nextsite' href='http://{peer}/workflow-arrival'>Go</a>"),
        ),
        "/workflow-arrival" => (
            "200 OK", "text/html", String::new(),
            "<p id='arrival'>Arrival</p>".into(),
        ),
        _ => ("404 Not Found", "text/plain", String::new(), String::new()),
    }
}
