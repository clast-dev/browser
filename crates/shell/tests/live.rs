//! The shell's actions and events against a real clast-browserd and Chromium.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, ErrorCode, Event, Tab};
use clast_browser_shell::{Action, ActionError, Frame, Session, SessionEvent};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

struct Daemon(Child, tempfile::TempDir);

impl Drop for Daemon {
    fn drop(&mut self) {
        // Let the daemon shut down Chromium and remove its temporary profile.
        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        for _ in 0..100 {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn build_daemon() -> PathBuf {
    // Cargo does not expose CARGO_BIN_EXE for a sibling package. Build the
    // real binary from this checkout, even for `cargo test -p clast-browser-shell`.
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "-p",
            "clast-browser-service",
            "--bin",
            "clast-browserd",
            "--message-format=json-render-diagnostics",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon build failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|message| {
            (message["target"]["name"] == "clast-browserd")
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .expect("Cargo reports the daemon executable")
}

#[derive(Default)]
struct SlowPage {
    requested: Notify,
    disconnected: Notify,
}

async fn fixtures(slow: Arc<SlowPage>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let slow = slow.clone();
            tokio::spawn(async move {
                let mut request = String::new();
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut request).await.unwrap();
                let title = if request.starts_with("GET /one ") {
                    "One"
                } else if request.starts_with("GET /%E6%97%A5%E6%9C%AC ") {
                    "日本"
                } else {
                    "Missing"
                };
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if request.starts_with("GET /slow ") {
                    slow.requested.notify_one();
                    if reader.fill_buf().await.is_ok_and(<[u8]>::is_empty) {
                        slow.disconnected.notify_one();
                    }
                    return;
                }
                let body = format!("<!doctype html><title>{title}</title>");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

async fn until(session: &mut Session, mut ready: impl FnMut(&Frame, &SessionEvent) -> bool) {
    timeout(Duration::from_secs(10), async {
        loop {
            let event = session.recv().await.unwrap();
            if let SessionEvent::Browser(event) = &event {
                session.apply_event(event).await.unwrap();
            }
            if ready(session.frame(), &event) {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for shell state: {:?}", session.frame()));
}

async fn start_daemon() -> (Daemon, Endpoint) {
    let daemon = build_daemon();
    let state = tempfile::tempdir().unwrap();
    let socket = state.path().join("browser.sock");
    let mut daemon = Daemon(
        Command::new(daemon)
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .spawn()
            .unwrap(),
        state,
    );
    timeout(Duration::from_secs(120), async {
        while !socket.exists() {
            assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let mut endpoint = Endpoint {
        socket,
        state_dir: Some(daemon.1.path().into()),
        token: None,
    };
    endpoint.token = Some(endpoint.workspace_token().await.unwrap());
    (daemon, endpoint)
}

#[tokio::test]
async fn shell_keeps_other_tabs_responsive_during_slow_navigation() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    session.act(Action::Open).await.unwrap();
    let first = session.frame().active().unwrap().tab.clone();
    let slow = Arc::new(SlowPage::default());
    let base = fixtures(slow.clone()).await;
    let one = format!("{base}/one");
    let slow_url = format!("{base}/slow");

    timeout(Duration::from_secs(10), async {
        session
            .act(Action::Submit(first.clone(), slow_url.clone()))
            .await
            .unwrap();
        slow.requested.notified().await;
        assert!(session.frame().active().unwrap().loading);
        session.act(Action::Open).await.unwrap();
        let second = session.frame().active().unwrap().tab.clone();
        assert_ne!(first, second);
        session
            .act(Action::Submit(second.clone(), one.clone()))
            .await
            .unwrap();
        page(&mut session, &second, &one, "One", true, false).await;
        session.act(Action::Select(first.clone())).await.unwrap();
        assert_eq!(session.frame().active().unwrap().tab, first);
        assert!(session.frame().active().unwrap().loading);
        session.act(Action::Select(second.clone())).await.unwrap();
        assert_eq!(session.frame().active().unwrap().tab, second);
        session.act(Action::Close(second)).await.unwrap();
        until(&mut session, |frame, _| frame.tabs().len() == 1).await;
        assert_eq!(session.frame().active().unwrap().tab, first);
        assert!(session.frame().active().unwrap().loading);
    })
    .await
    .expect("the shell must handle tab actions and events before the slow response is released");

    session
        .act(Action::Submit(first.clone(), one.clone()))
        .await
        .unwrap();
    page(&mut session, &first, &one, "One", true, false).await;

    session.act(Action::Open).await.unwrap();
    let closing = session.frame().active().unwrap().tab.clone();
    session
        .act(Action::Submit(closing.clone(), slow_url))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .unwrap();
    timeout(Duration::from_secs(10), session.act(Action::Close(closing)))
        .await
        .expect("closing a loading tab must not wait for the response")
        .unwrap();
    let mut finished = false;
    until(&mut session, |frame, event| {
        finished |= matches!(event, SessionEvent::NavigationFinished);
        finished && frame.tabs().len() == 1
    })
    .await;
    assert_eq!(session.frame().tabs().len(), 1);
    let active = session.frame().active().unwrap();
    assert_eq!(active.tab, first);
    assert!(active.navigation_error.is_none());
}

#[tokio::test]
async fn shell_stops_a_held_load_without_a_navigation_error() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut session = Session::connect(&endpoint).await.unwrap();
    session.act(Action::Open).await.unwrap();
    let tab = session.frame().active().unwrap().tab.clone();
    let slow = Arc::new(SlowPage::default());
    let base = fixtures(slow.clone()).await;

    session
        .act(Action::Submit(tab.clone(), format!("{base}/slow")))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .unwrap();
    assert!(session.frame().active().unwrap().loading);

    timeout(
        Duration::from_secs(10),
        session.act(Action::Stop(tab.clone())),
    )
    .await
    .expect("Stop must return before the held response")
    .unwrap();
    timeout(Duration::from_secs(10), slow.disconnected.notified())
        .await
        .expect("Chromium must abandon the held request");
    let active = session.frame().active().unwrap();
    assert!(!active.loading);
    assert!(active.navigation_error.is_none());

    let one = format!("{base}/one");
    session
        .act(Action::Submit(tab.clone(), one.clone()))
        .await
        .unwrap();
    page(&mut session, &tab, &one, "One", true, false).await;
}

#[tokio::test]
async fn shell_shows_and_stops_a_peers_held_navigation() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    let tab = peer.open_tab(None).await.unwrap();
    let mut session = Session::connect(&endpoint).await.unwrap();
    let slow = Arc::new(SlowPage::default());
    let base = fixtures(slow.clone()).await;
    let slow_url = format!("{base}/slow");
    let (peer_tab, peer_url) = (tab.clone(), slow_url.clone());
    let navigation = tokio::spawn(async move {
        let result = peer.navigate(&peer_tab, &peer_url).await;
        (peer, result)
    });

    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .expect("the peer must reach the held response");
    until(&mut session, |_, event| {
        matches!(event, SessionEvent::Browser(Event::NavigationStarted { tab: started, url }) if started == &tab.0 && url == &slow_url)
    })
    .await;
    let active = session.frame().active().unwrap();
    assert!(active.loading, "the peer's navigation must show Stop");
    timeout(
        Duration::from_secs(10),
        session.act(Action::Stop(tab.clone())),
    )
    .await
    .expect("Stop must return before the held response")
    .unwrap();
    timeout(Duration::from_secs(10), slow.disconnected.notified())
        .await
        .expect("Chromium must abandon the peer's held request");
    let (mut peer, stopped) = timeout(Duration::from_secs(10), navigation)
        .await
        .expect("the peer's navigation must end promptly")
        .unwrap();
    assert_eq!(
        stopped.unwrap_err().code(),
        Some(ErrorCode::NavigationFailed)
    );
    let active = session.frame().active().unwrap();
    assert!(!active.loading);
    assert!(active.navigation_error.is_none());

    let peer_tab = tab.clone();
    let navigation = tokio::spawn(async move { peer.navigate(&peer_tab, &slow_url).await });
    timeout(Duration::from_secs(10), slow.requested.notified())
        .await
        .expect("the peer must reach the second held response");

    // Submit while the peer's second start event is still queued.
    let one = format!("{base}/one");
    session
        .act(Action::Submit(tab.clone(), one.clone()))
        .await
        .unwrap();
    let stopped = timeout(Duration::from_secs(10), navigation)
        .await
        .expect("Submit must stop the peer load before the held response")
        .unwrap()
        .unwrap_err();
    assert_eq!(stopped.code(), Some(ErrorCode::NavigationFailed));
    page(&mut session, &tab, &one, "One", true, false).await;
}

#[tokio::test]
async fn shell_connects_after_its_workspace_browser_crashed() {
    let (daemon, endpoint) = start_daemon().await;
    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    let old_tab = peer.open_tab(None).await.unwrap();
    let observer_token = Endpoint {
        token: None,
        ..endpoint.clone()
    }
    .workspace_token()
    .await
    .unwrap();
    let mut observer = Client::connect(&endpoint.socket, &observer_token)
        .await
        .unwrap();
    observer.open_tab(None).await.unwrap();

    let processes = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,comm="])
        .output()
        .unwrap();
    assert!(processes.status.success());
    let browsers: Vec<_> = String::from_utf8_lossy(&processes.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?;
            let parent = fields.next()?.parse::<u32>().ok()?;
            (parent == daemon.0.id() && fields.any(|name| name.contains("chrome-headless")))
                .then_some(pid.to_owned())
        })
        .collect();
    let [pid] = browsers.as_slice() else {
        panic!("expected one Chromium child of the test daemon, found {browsers:?}");
    };
    assert!(
        Command::new("kill")
            .args(["-9", pid])
            .status()
            .unwrap()
            .success()
    );

    // Discover the crash through a different workspace before the shell
    // subscribes, leaving the shell workspace's crash receipt outstanding.
    let receipt = observer.list_tabs().await.unwrap_err();
    assert_eq!(receipt.code(), Some(ErrorCode::BrowserCrashed));
    let mut session = Session::connect(&endpoint)
        .await
        .expect("the crash receipt must not disconnect the shell");
    assert!(session.frame().tabs().is_empty());
    assert_eq!(
        session.frame().browser_exit_message(),
        Some("The browser crashed. Open a new tab to continue.")
    );
    session.act(Action::Open).await.unwrap();
    assert_ne!(session.frame().active().unwrap().tab, old_tab);
    assert!(session.frame().browser_exit_message().is_none());
}

#[tokio::test]
async fn shell_browses_using_sdk_requests_and_events() {
    let (_daemon, endpoint) = start_daemon().await;
    let mut peer = Client::connect(&endpoint.socket, endpoint.token.as_ref().unwrap())
        .await
        .unwrap();
    let mut session = Session::connect(&endpoint).await.unwrap();

    session.act(Action::Open).await.unwrap();
    let first = session.frame().active().unwrap().tab.clone();
    let base = fixtures(Arc::new(SlowPage::default())).await;
    let (one, two) = (format!("{base}/one"), format!("{base}/%E6%97%A5%E6%9C%AC"));
    session
        .act(Action::Submit(first.clone(), format!(" {one} ")))
        .await
        .unwrap();
    page(&mut session, &first, &one, "One", true, false).await;

    session.act(Action::Open).await.unwrap();
    let second = session.frame().active().unwrap().tab.clone();
    assert_ne!(first, second);
    assert_eq!(peer.list_tabs().await.unwrap().len(), 2);
    session.act(Action::Select(first.clone())).await.unwrap();
    assert_eq!(session.frame().active().unwrap().tab, first);
    assert_eq!(session.frame().active().unwrap().url, one);

    session
        .act(Action::Submit(first.clone(), format!("{base}/日本")))
        .await
        .unwrap();
    page(&mut session, &first, &two, "日本", true, false).await;
    session.act(Action::Back(first.clone())).await.unwrap();
    page(&mut session, &first, &one, "One", true, true).await;
    session.act(Action::Forward(first.clone())).await.unwrap();
    page(&mut session, &first, &two, "日本", true, false).await;

    let revision = peer.tab_info(&first).await.unwrap().revision;
    session.act(Action::Reload(first.clone())).await.unwrap();
    until(&mut session, |_, event| {
        matches!(event, SessionEvent::Browser(Event::NavigationCommitted { tab, url }) if *tab == first.0 && *url == two)
    })
    .await;
    assert!(peer.tab_info(&first).await.unwrap().revision > revision);

    // An independent SDK client changes a background tab. The shell sees
    // that title and URL without running any shell action.
    peer.navigate(&second, &one).await.unwrap();
    until(&mut session, |frame, _| {
        frame
            .tabs()
            .iter()
            .any(|tab| tab.tab == second && tab.title == "One" && tab.url == one)
    })
    .await;
    assert_eq!(session.frame().active().unwrap().tab, first);

    session.act(Action::Close(first.clone())).await.unwrap();
    until(&mut session, |frame, _| frame.tabs().len() == 1).await;
    assert_eq!(session.frame().active().unwrap().tab, second);
    assert_eq!(peer.list_tabs().await.unwrap()[0].tab, second);

    let third = peer.open_tab(None).await.unwrap();
    until(&mut session, |frame, _| frame.tabs().len() == 2).await;
    peer.close_tab(&third).await.unwrap();
    assert!(matches!(
        session.act(Action::Select(third)).await,
        Err(ActionError::Sdk(error)) if error.code() == Some(ErrorCode::UnknownTab)
    ));
    assert_eq!(session.frame().active().unwrap().tab, second);
    until(&mut session, |frame, _| frame.tabs().len() == 1).await;

    session.act(Action::Close(second)).await.unwrap();
    until(&mut session, |frame, _| frame.tabs().is_empty()).await;
    assert!(session.frame().active().is_none());
    assert!(peer.list_tabs().await.unwrap().is_empty());
}

async fn page(session: &mut Session, tab: &Tab, url: &str, title: &str, back: bool, forward: bool) {
    until(session, |frame, _| {
        frame.active().is_some_and(|active| {
            active.tab == *tab
                && !active.loading
                && active.navigation_error.is_none()
                && active.url == url
                && active.title == title
                && active.can_go_back == back
                && active.can_go_forward == forward
        })
    })
    .await;
}
