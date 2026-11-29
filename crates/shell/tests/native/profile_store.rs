//! #94: the person's windows share one persistent profile store. Two shell
//! windows against a real clast-browserd see each other's cookies; ending
//! an agent's WebKit workspace, which has a store of its own, leaves them in
//! place; and a window opened afterwards still has them.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use clast_browser_sdk::{Client, Endpoint, Tab};
use clast_browser_shell::{Shell, open_shell};
use gpui::{AsyncApp, Entity, WindowHandle};
use gpui_component::Root;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

type ShellWindow = WindowHandle<Root>;

/// Serves `/set/<name>`, which sets the persistent cookie `<name>=1`, and
/// every other path, which shows the cookies the request carried.
async fn cookie_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..n]).into_owned();
            let cookie = request
                .lines()
                .find_map(|l| l.strip_prefix("Cookie: "))
                .unwrap_or("none")
                .to_owned();
            let set = request
                .strip_prefix("GET /set/")
                .and_then(|rest| rest.split(' ').next())
                .map(|name| format!("Set-Cookie: {name}=1; Max-Age=3600; Path=/\r\n"))
                .unwrap_or_default();
            let body = format!("<title>Cookie</title><p>cookie {cookie}</p>");
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{set}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    base
}

/// A shell window and the agent connection to its workspace.
struct Window {
    handle: ShellWindow,
    agent: Client,
    tab: Tab,
}

impl Window {
    async fn show(&mut self, url: &str) -> String {
        self.agent.navigate(&self.tab, url).await.unwrap();
        self.agent.snapshot(&self.tab).await.unwrap().content.text
    }
}

async fn open_window(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: &Endpoint,
) -> Window {
    let (handle, shell): (ShellWindow, Entity<Shell>) = cx.update(|cx| {
        let handle = open_shell(cx, runtime, Ok(endpoint.clone()), false);
        let shell = handle
            .update(cx, |root, _, _| {
                root.view().clone().downcast().ok().unwrap()
            })
            .unwrap();
        (handle, shell)
    });
    let mut waited = 0;
    let (token, tab) = loop {
        let ready = cx.update(|cx| {
            let shell = shell.read(cx);
            Some((
                shell.workspace_token()?.to_owned(),
                shell.frame().active()?.tab.clone(),
            ))
        });
        if let Some(ready) = ready {
            break ready;
        }
        assert!(waited < 800, "the window never connected");
        waited += 1;
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    };
    let socket = endpoint.socket.clone();
    let agent = runtime
        .spawn(async move { Client::connect(socket, &token).await.unwrap() })
        .await
        .unwrap();
    Window { handle, agent, tab }
}

/// Runs `step` on the runtime, so the main thread keeps pumping AppKit.
async fn on_runtime<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    step: impl Future<Output = T> + Send + 'static,
) -> T {
    runtime.spawn(step).await.unwrap()
}

async fn two_windows_share_a_profile_that_outlives_other_workspaces(
    cx: &mut AsyncApp,
    runtime: &tokio::runtime::Handle,
    endpoint: Endpoint,
    base: String,
) {
    let mut first = open_window(cx, runtime, &endpoint).await;
    let mut second = open_window(cx, runtime, &endpoint).await;
    let (read, set_a, set_b) = (
        format!("{base}/read"),
        format!("{base}/set/a"),
        format!("{base}/set/b"),
    );

    // A cookie a page sets in either window shows in the other.
    let (mut first, mut second, text) = on_runtime(runtime, async move {
        first.show(&set_a).await;
        let text = second.show(&read).await;
        (first, second, text)
    })
    .await;
    assert!(
        text.contains("a=1"),
        "the second window sees the first's cookie: {text}"
    );
    let read = format!("{base}/read");
    let (mut first, second, text) = on_runtime(runtime, async move {
        second.show(&set_b).await;
        let text = first.show(&read).await;
        (first, second, text)
    })
    .await;
    assert!(
        text.contains("a=1") && text.contains("b=1"),
        "the first sees the second's: {text}"
    );

    // An agent's WebKit workspace has a store of its own; ending it removes
    // that store, not the profile's.
    let state_dir = endpoint.state_dir.clone().unwrap();
    let socket = endpoint.socket.clone();
    let read = format!("{base}/read");
    let _hidden = crate::hidden_app::EngineHost(endpoint.socket.with_extension("shell.sock"));
    let before = crate::hidden_app::stores();
    let (first, text) = on_runtime(runtime, async move {
        let owner = std::fs::read_to_string(state_dir.join("owner-token")).unwrap();
        let mut owner = Client::connect(&socket, owner.trim()).await.unwrap();
        let grant = owner.create_webkit_workspace().await.unwrap();
        let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
        let tab = agent.open_tab(Some(&read)).await.unwrap();
        let agents = agent.snapshot(&tab).await.unwrap().content.text;
        let ours: Vec<_> = crate::hidden_app::stores()
            .difference(&before)
            .cloned()
            .collect();
        assert_eq!(ours.len(), 1, "one new store: {ours:?}");
        owner.end_session(&grant.workspace).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), async {
            while crate::hidden_app::stores().contains(&ours[0]) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("ending the workspace deleted its store");
        let text = first.show(&read).await;
        assert!(
            agents.contains("cookie none"),
            "the agent workspace starts signed out: {agents}"
        );
        (first, text)
    })
    .await;
    assert!(
        text.contains("a=1") && text.contains("b=1"),
        "the profile kept its cookies: {text}"
    );

    // A window opened after the others closed still has them.
    drop(second);
    first
        .handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    drop(first);
    let mut reopened = open_window(cx, runtime, &endpoint).await;
    let read = format!("{base}/read");
    let text = on_runtime(runtime, async move { reopened.show(&read).await }).await;
    assert!(
        text.contains("a=1") && text.contains("b=1"),
        "a reopened window has the profile's cookies: {text}"
    );
}

pub(crate) fn run() {
    if !objc2::available!(macos = 14.0) {
        println!("skipped profile_store (macOS 14 or later)");
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (daemon, endpoint) = runtime.block_on(crate::daemon::start());
    let base = runtime.block_on(cookie_server());
    gpui_platform::application()
        .with_assets(clast_browser_shell::ShellAssets)
        .run(move |cx| {
            cx.spawn(async move |cx| {
                let result = {
                    let mut test =
                        std::pin::pin!(two_windows_share_a_profile_that_outlives_other_workspaces(
                            cx,
                            runtime.handle(),
                            endpoint,
                            base,
                        ));
                    std::future::poll_fn(|cx| {
                        catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(cx))).map_or_else(
                            |panic| std::task::Poll::Ready(Err(panic)),
                            |poll| poll.map(Ok),
                        )
                    })
                    .await
                };
                drop(daemon);
                if result.is_err() {
                    std::process::exit(1);
                }
                println!("profile_store passed");
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
