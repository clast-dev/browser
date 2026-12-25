//! #734: what a call that is still running answers when a client closes its
//! tab: its result, or `tab_closed` with the reason.

use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, CloseReason, Error, ErrorCode, RequestRule, Tab, WorkspaceEngine, WorkspaceOptions,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::Service;

/// Serves a page with a button at `/`, and names each request for `/slow`,
/// which it never answers.
async fn serve() -> (String, tokio::sync::mpsc::UnboundedReceiver<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (asked, slow) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let asked = asked.clone();
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                if request[..read].starts_with(b"GET /slow") {
                    let _ = asked.send(());
                    std::future::pending::<()>().await;
                }
                let body = "<title>-</title><button>Go</button>";
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (base, slow)
}

/// Asserts that `answer`, `client`'s last, is a result or says that a client
/// closed the tab. Whether it is the second.
fn cut_short<T>(client: &Client, answer: Result<T, Error>, call: &str) -> bool {
    let Err(e) = answer else {
        return false;
    };
    assert_eq!(e.code(), Some(ErrorCode::TabClosed), "{call}: {e}");
    assert_eq!(client.last_close_reason(), Some(CloseReason::Client));
    true
}

#[tokio::test]
async fn a_call_running_while_its_tab_closes_says_so() {
    let (service, (base, _slow)) = (Service::start().await, serve().await);
    let owner = service.owner_token();
    let mut owner = Client::connect(&service.socket, &owner).await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let token = owner.create_workspace_on(options).await.unwrap().token;
    let connect = async || Client::connect(&service.socket, &token).await.unwrap();
    let (mut closer, mut reader) = (connect().await, connect().await);
    let (mut shooter, mut clicker) = (connect().await, connect().await);

    let mut cut = 0;
    for round in 0..12 {
        let tab = closer.open_tab(Some(&base)).await.unwrap();
        let text = closer.snapshot(&tab).await.unwrap().content.text;
        let button = super::ref_of(&text, r#"button "Go""#);
        let close = async {
            // Each round closes at another point of the calls.
            tokio::time::sleep(Duration::from_millis(2 + round * 2)).await;
            closer.close_tab(&tab).await.unwrap();
        };
        let (snapshot, shot, click, ()) = tokio::join!(
            reader.snapshot(&tab),
            shooter.screenshot(&tab),
            clicker.click(&tab, &button),
            close
        );
        cut += usize::from(cut_short(&reader, snapshot, "snapshot"));
        cut += usize::from(cut_short(&shooter, shot, "screenshot"));
        cut += usize::from(cut_short(&clicker, click, "click"));
    }
    assert!(cut > 0, "no call was still running at any close");
}

/// #862: as in Firefox (`an_open_cut_off_by_its_client_leaves_no_firefox_tab`).
#[tokio::test]
async fn an_open_cut_off_by_its_client_leaves_no_tab() {
    let (service, (base, mut slow)) = (Service::start().await, serve().await);
    let owner = service.owner_token();
    let mut owner = Client::connect(&service.socket, &owner).await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let token = owner.create_workspace_on(options).await.unwrap().token;
    let mut watcher = Client::connect(&service.socket, &token).await.unwrap();
    for cancels in [true, false] {
        // Only protocol 4 can cancel a call. Protocol 3 hangs up.
        let agent = match cancels {
            true => Client::connect_negotiated(&service.socket, &token).await,
            false => Client::connect(&service.socket, &token).await,
        };
        let mut agent = agent.unwrap();
        let url = format!("{base}/slow");
        tokio::select! {
            _ = slow.recv() => {}
            opened = agent.open_tab(Some(&url)) => panic!("loaded: {opened:?}"),
        }
        let _agent = cancels.then_some(agent);
        let gone = async {
            while !watcher.list_tabs().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let gone = tokio::time::timeout(Duration::from_secs(10), gone).await;
        assert!(gone.is_ok(), "the tab stays (cancels: {cancels})");
    }
}

#[tokio::test]
async fn a_load_under_way_ends_with_its_tab() {
    let (service, (base, mut slow)) = (Service::start().await, serve().await);
    let owner = service.owner_token();
    let mut owner = Client::connect(&service.socket, &owner).await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let token = owner.create_workspace_on(options).await.unwrap().token;
    let connect = async || Client::connect(&service.socket, &token).await.unwrap();
    let (mut closer, mut loader, mut reader) = (connect().await, connect().await, connect().await);

    for ruled in [false, true] {
        let tab: Tab = closer.open_tab(Some(&base)).await.unwrap();
        if ruled {
            let rule = json!({ "url": "http://nowhere.test/*", "action": "block" });
            let rule: RequestRule = serde_json::from_value(rule).unwrap();
            let added = closer.automation().add_request_rule(&tab, rule).await;
            added.unwrap();
        }
        let url = format!("{base}/slow");
        let load = async {
            let answer = loader.navigate(&tab, &url).await;
            (answer, Instant::now())
        };
        let (started, waits) = tokio::sync::oneshot::channel();
        let queued = async {
            waits.await.unwrap();
            let answer = reader.snapshot(&tab).await;
            (answer, Instant::now())
        };
        let close = async {
            slow.recv().await.unwrap();
            started.send(()).unwrap();
            // The snapshot gets to wait for the load.
            tokio::time::sleep(Duration::from_millis(300)).await;
            closer.close_tab(&tab).await.unwrap();
            Instant::now()
        };
        let ((load, loaded), (queued, answered), closed) = tokio::join!(load, queued, close);
        assert!(cut_short(&loader, load, "navigate"), "it loaded");
        assert!(cut_short(&reader, queued, "snapshot"), "it got its turn");
        // Far from the 30 s of a load that nobody ends.
        let within = Duration::from_secs(5);
        assert!(
            loaded - closed < within,
            "ruled {ruled}: {:?}",
            loaded - closed
        );
        assert!(
            answered - closed < within,
            "ruled {ruled}: {:?}",
            answered - closed
        );
    }
}
