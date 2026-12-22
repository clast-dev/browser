//! #202: a tab's requests since an action or a cursor, and the messages of
//! its WebSockets and event streams, read by the public SDK from real
//! Chromium.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, ErrorCode, MessageFilter, NetworkFilter, NetworkLog, NetworkMessages, NetworkRequest,
    Step, Tab, Target, Text, WorkspaceEngine, WorkspaceOptions, describe_messages,
    describe_network, new_action_id,
};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const PASSWORD: &str = "plain-code-word";

struct Service {
    child: Child,
    _state: tempfile::TempDir,
    client: Client,
}

impl Service {
    async fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let dir = state.path().join("state");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(&dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // The first run downloads the pinned Chromium.
        let deadline = Instant::now() + Duration::from_secs(600);
        while clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
        {
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let owner = std::fs::read_to_string(dir.join("owner-token")).unwrap();
        let mut owner = Client::connect(&socket, &owner).await.unwrap();
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        let client = Client::connect(&socket, &grant.token).await.unwrap();
        Self {
            child,
            _state: state,
            client,
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        crate::processes::stop(&mut self.child);
    }
}

/// Serves the fixture page, an event stream that stays open, and a
/// WebSocket that greets and then echoes; returns the page's URL.
async fn site() -> String {
    let sockets = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws = sockets.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = sockets.accept().await {
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let hello = r#"{"hi":"there","refresh_token":"fixture-got-token"}"#;
                let _ = socket.send(Message::text(hello)).await;
                while let Some(Ok(message)) = socket.next().await {
                    if message.is_text() {
                        let _ = socket.send(message).await;
                    }
                }
            });
        }
    });
    let pages = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", pages.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = pages.accept().await {
            tokio::spawn(async move {
                let mut head = vec![0; 1 << 16];
                let n = stream.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]).into_owned();
                let target = head.split_whitespace().nth(1).unwrap_or("/");
                let page = include_str!("../../../../fixtures/network-since.html");
                let (kind, body) = match target.split('?').next().unwrap() {
                    "/" => ("text/html", page),
                    "/events" => {
                        let events = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                            event: price\ndata: {\"eur\":7,\"api_key\":\"fixture-event-key\"}\n\n";
                        let _ = stream.write_all(events.as_bytes()).await;
                        // Open until the page goes.
                        let _ = stream.read(&mut [0; 1]).await;
                        return;
                    }
                    _ => ("application/json", "{}"),
                };
                let length = body.len();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("{base}/?ws={ws}")
}

fn click(selector: &str) -> Step {
    Step::Click {
        target: Target::Selector(selector.into()),
    }
}

async fn until_title(c: &mut Client, tab: &Tab, title: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while c.tab_info(tab).await.unwrap().title.text != title {
        assert!(Instant::now() < deadline, "the title never was {title:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The list with `filter` once it has a request for each of `urls`.
async fn until(c: &mut Client, tab: &Tab, filter: NetworkFilter<'_>, urls: &[&str]) -> NetworkLog {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let log = c.inspect().network(tab, filter).await.unwrap();
        if urls.iter().all(|url| find(&log, url).is_some()) {
            return log;
        }
        assert!(Instant::now() < deadline, "not all of {urls:?}: {log:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn find<'a>(log: &'a NetworkLog, url: &str) -> Option<&'a NetworkRequest> {
    log.requests.iter().find(|r| r.url.contains(url))
}

fn since(point: &str) -> NetworkFilter<'_> {
    NetworkFilter {
        since: Some(point),
        ..Default::default()
    }
}

#[tokio::test]
async fn requests_since_a_click_leave_out_what_came_before() {
    let (mut service, url) = (Service::start().await, site().await);
    let c = &mut service.client;
    let opened = new_action_id();
    c.set_action(&opened);
    let tab = c.open_tab(Some(&url)).await.unwrap();
    until_title(c, &tab, "Heard 2").await;
    let all = until(c, &tab, since(&opened), &["/?ws=", "/events", "/poll"]).await;
    let cursor = all.cursor.clone().unwrap();

    let saved = new_action_id();
    c.set_action(&saved);
    c.automation()
        .workflow(&tab, [click("#save")])
        .await
        .unwrap();
    for point in [&saved, &cursor] {
        let log = until(c, &tab, since(point), &["/api/save", "/poll"]).await;
        assert!(find(&log, "/?ws=").is_none(), "{log:?}");
        assert!(find(&log, "/chat").is_none(), "no message came: {log:?}");
        assert!(!log.navigated && log.dropped == 0, "{log:?}");
        // Both came after the click; their scripts tell them apart.
        let script = |url| find(&log, url).unwrap().script.clone().unwrap();
        let (save, poll) = (script("/api/save"), script("/poll"));
        assert_eq!((&*save.function, &*poll.function), ("save", "poll"));
        assert_ne!(save.line, poll.line);
        let by = format!("/api/save by {}:{}:", save.url, save.line);
        assert!(describe_network(&log).contains(&by), "{log:?}");
    }
    let only = |resource_type, method| NetworkFilter {
        resource_type,
        method,
        ..since(&saved)
    };
    let posts = c
        .inspect()
        .network(&tab, only(Some("fetch"), Some("post")))
        .await;
    let posts = posts.unwrap().requests;
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].url.ends_with("/api/save"));
    let none = c
        .inspect()
        .network(&tab, only(Some("document"), None))
        .await;
    assert_eq!(none.unwrap().requests, []);

    // A cursor from a document that is gone says so, and misses nothing.
    c.navigate(&tab, &url).await.unwrap();
    let log = until(c, &tab, since(&saved), &["/api/save", "/?ws="]).await;
    assert!(log.navigated, "{log:?}");
    let text = describe_network(&log);
    assert!(text.contains("went to another document"), "{text}");

    // One of another tab, or of no tab, is refused.
    let other = c.open_tab(None).await.unwrap();
    for (tab, point) in [
        (&other, &*cursor),
        (&other, &*saved),
        (&tab, "never-sent"),
        (&tab, "0.0.0.0"),
    ] {
        let refused = c.inspect().network(tab, since(point)).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::UnknownCursor), "{point}");
    }
    // The cursor is checked before the connection, which can be gone too.
    let stale = MessageFilter {
        since: Some(&cursor),
        ..Default::default()
    };
    let refused = c
        .inspect()
        .network_messages(&other, "gone", stale)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnknownCursor), "{refused}");
}

async fn messages(c: &mut Client, tab: &Tab, id: &str, f: MessageFilter<'_>) -> NetworkMessages {
    c.inspect().network_messages(tab, id, f).await.unwrap()
}

/// The messages once there are `count`. The page can act on a message
/// before the service has recorded it.
async fn until_messages(
    c: &mut Client,
    tab: &Tab,
    id: &str,
    filter: MessageFilter<'_>,
    count: usize,
) -> NetworkMessages {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let stream = messages(c, tab, id, filter).await;
        if stream.messages.len() >= count {
            return stream;
        }
        assert!(
            Instant::now() < deadline,
            "not {count} messages: {stream:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn messages_are_readable_both_ways_without_credentials() {
    let (mut service, url) = (Service::start().await, site().await);
    let c = &mut service.client;
    let tab = c.open_tab(Some(&url)).await.unwrap();
    until_title(c, &tab, "Heard 2").await;
    let all = MessageFilter::default();
    let log = until(c, &tab, NetworkFilter::default(), &["/chat", "/events"]).await;
    for url in ["/chat", "/events"] {
        until_messages(c, &tab, &find(&log, url).unwrap().id, all, 1).await;
    }
    let log = c
        .inspect()
        .network(&tab, NetworkFilter::default())
        .await
        .unwrap();
    let chat = find(&log, "/chat").unwrap();
    assert_eq!(
        (&*chat.resource_type, chat.status, chat.messages),
        ("WebSocket", Some(101), Some(1))
    );
    let events = find(&log, "/events").unwrap();
    assert_eq!(events.messages, Some(1), "{events:?}");

    let stream = messages(c, &tab, &events.id, all).await;
    let event = &stream.messages[0];
    assert!(stream.open && !event.sent);
    assert_eq!(event.event.as_deref(), Some("price"));
    let data = r#"{"eur":7,"api_key":"[redacted]"}"#;
    assert_eq!(event.text.as_deref(), Some(data));

    let said = new_action_id();
    let fill = Step::Fill {
        target: Target::Selector("[type=password]".into()),
        text: Text::Plain(PASSWORD.into()),
    };
    c.set_action(&said);
    c.automation()
        .workflow(&tab, [fill, click("#say")])
        .await
        .unwrap();
    until_title(c, &tab, "Heard 3").await;
    // The connection is older than the action, its messages are not.
    let log = until(c, &tab, since(&said), &["/chat"]).await;
    assert!(find(&log, "/events").is_none(), "{log:?}");
    let after = MessageFilter {
        since: Some(&said),
        ..all
    };
    let talk = until_messages(c, &tab, &chat.id, after, 3).await;
    let sent = r#"{"say":"hello","access_token":"[redacted]","word":"[secret]"}"#;
    let shown: Vec<_> = talk
        .messages
        .iter()
        .map(|m| (m.sent, m.text.as_deref(), m.size))
        .collect();
    let size = shown[0].2;
    assert_eq!(
        shown,
        [
            (true, Some(sent), size),
            (true, None, 3),
            (false, Some(sent), size)
        ]
    );
    assert!(talk.origin.starts_with("ws://127.0.0.1:"), "{talk:?}");

    let limit = MessageFilter {
        limit: Some(1),
        max_bytes: Some(5),
        ..all
    };
    let newest = messages(c, &tab, &chat.id, limit).await;
    assert_eq!((newest.messages.len(), newest.left_out), (1, 3));
    let newest = &newest.messages[0];
    assert_eq!(
        (newest.text.as_deref(), newest.truncated),
        (Some(r#"{"say"#), true)
    );

    let whole = messages(c, &tab, &chat.id, all).await;
    let handshake = c
        .inspect()
        .request_details(&tab, &chat.id, None)
        .await
        .unwrap();
    assert_eq!(handshake.steps[0].status, Some(101));
    let everything = format!("{log:?}{whole:?}{stream:?}{handshake:?}");
    let everything = everything + &describe_messages(&whole) + &describe_network(&log);
    for hidden in ["fixture-", PASSWORD] {
        assert!(!everything.contains(hidden), "{hidden}: {everything}");
    }
    assert!(everything.contains(r#"{"hi":"there","refresh_token":"[redacted]"}"#));

    let page = until(c, &tab, NetworkFilter::default(), &["/?ws="]).await;
    let page = &find(&page, "/?ws=").unwrap().id;
    let none = c
        .inspect()
        .network_messages(&tab, page, all)
        .await
        .unwrap_err();
    assert!(none.to_string().contains("neither a WebSocket"), "{none}");
    let unknown = c
        .inspect()
        .network_messages(&tab, "none", all)
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), Some(ErrorCode::UnknownRequest));
}
