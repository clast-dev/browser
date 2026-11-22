use std::future::Future;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use clast_browser_sdk::{Client, ErrorCode, Notice, Tab};
use clast_browser_view::{AppKitHost, Bounds, ViewEvent, ViewHost};
use objc2::rc::{Retained, autoreleasepool};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSBackingStoreType, NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSDate, NSPoint, NSRect, NSRunLoop, NSSize};
use objc2_web_kit::WKWebView;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;

const FIRST: &str = "data:text/html,%3Ctitle%3EFirst%3C/title%3E%3Ch1%3EFirst%20document%3C/h1%3E";
const SECOND: &str =
    "data:text/html,%3Ctitle%3ESecond%3C/title%3E%3Ch1%3ESecond%20document%3C/h1%3E";
const FRAME: Bounds = Bounds {
    x: 12.0,
    y: 16.0,
    width: 420.0,
    height: 290.0,
};

pub(super) fn run() {
    let mtm = MainThreadMarker::new().unwrap();
    let application = NSApplication::sharedApplication(mtm);
    application.finishLaunching();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let daemon = runtime.block_on(Daemon::start());
    let token = runtime.block_on(daemon.workspace());
    let mut host = drive(&runtime, AppKitHost::connect(mtm, daemon.socket(), &token)).unwrap();
    let mut events = host.take_view_events().unwrap();
    assert_eq!(events.try_recv(), Ok(ViewEvent::Attached));
    let mut clients = drive(&runtime, Clients::connect(daemon.socket(), &token));
    assert_eq!(events.try_recv(), Ok(ViewEvent::Ready(clients.tab.clone())));
    let window = window(mtm);
    let parent = window.contentView().unwrap();
    host.mount(&clients.tab, &parent, FRAME).unwrap();
    assert_eq!(parent.subviews().count(), 1);
    resize_focus_inspect_and_detach(&host, &clients.tab, &window, &parent, &daemon);

    let revision = drive(
        &runtime,
        embedded_tab_navigates_through_the_sdk(&mut clients),
    );
    {
        let visible = parent
            .subviews()
            .firstObject()
            .unwrap()
            .downcast::<WKWebView>()
            .unwrap();
        // SAFETY: the fixture owns the AppKit thread.
        assert_eq!(unsafe { visible.title() }.unwrap().to_string(), "Second");
    }
    println!("embedded_tab_navigates_through_the_sdk passed");
    let revision = two_clients_keep_the_same_tab_across_view_sleep(
        &runtime,
        &mut clients,
        &host,
        &parent,
        revision,
    );
    println!("two_clients_keep_the_same_tab_across_view_sleep passed");

    assert_eq!(events.try_recv(), Ok(ViewEvent::Slept(clients.tab.clone())));
    assert_eq!(events.try_recv(), Ok(ViewEvent::Ready(clients.tab.clone())));
    host.mount(&clients.tab, &parent, FRAME).unwrap();
    assert_eq!(parent.subviews().count(), 1);
    println!("agent_wake_notifies_app_to_remount passed");
    drop(host);
    drive(&runtime, async {
        clients.wait_for_host_loss(revision).await;
        assert_eq!(events.recv().await, Err(RecvError::Closed));
    });
    assert_eq!(
        parent.subviews().count(),
        0,
        "host loss detaches the native view"
    );
    let replacement = AppKitHost::connect(mtm, daemon.socket(), &token);
    let mut host = drive(
        &runtime,
        two_clients_keep_the_same_tab_across_host_loss(&mut clients, revision, replacement),
    );
    let mut events = host.take_view_events().unwrap();
    assert_eq!(events.try_recv(), Ok(ViewEvent::Attached));
    assert_eq!(events.try_recv(), Ok(ViewEvent::Ready(clients.tab.clone())));
    host.mount(&clients.tab, &parent, FRAME).unwrap();
    drive(&runtime, clients.app.close_tab(&clients.tab)).unwrap();
    assert_eq!(parent.subviews().count(), 0);
    println!("two_clients_keep_the_same_tab_across_host_loss passed");
    drive(
        &runtime,
        slow_navigation_does_not_block_another_tab(&daemon, &token, &mut clients),
    );
    println!("slow_navigation_does_not_block_another_tab passed");
    window.close();
}

async fn slow_navigation_does_not_block_another_tab(
    daemon: &Daemon,
    token: &str,
    clients: &mut Clients,
) {
    let other = clients.app.open_tab(Some(SECOND)).await.unwrap();
    let slow = clients.app.open_tab(Some(FIRST)).await.unwrap();
    let navigating_tab = slow.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/slow", listener.local_addr().unwrap());
    let mut navigator = Client::connect(daemon.socket(), token).await.unwrap();
    let navigation = tokio::spawn(async move { navigator.navigate(&navigating_tab, &url).await });
    let (stream, _) = tokio::time::timeout(Duration::from_secs(4), listener.accept())
        .await
        .expect("tab A did not start its navigation")
        .unwrap();
    let mut stream = BufReader::new(stream);
    eventually(async {
        let mut headers = String::new();
        loop {
            headers.clear();
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            if headers == "\r\n" {
                break;
            }
        }
    })
    .await;

    let snapshot = tokio::time::timeout(Duration::from_secs(4), clients.agent.snapshot(&other))
        .await
        .expect("tab B's snapshot was blocked by tab A's held navigation")
        .unwrap();
    assert!(snapshot.content.text.contains("Second document"));
    assert!(
        !navigation.is_finished(),
        "tab A is still waiting for its response"
    );
    stream
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\nConnection: close\r\n\r\nSlow")
        .await
        .unwrap();
    navigation.await.unwrap().unwrap();
    assert!(
        clients.agent.snapshot(&other).await.is_ok(),
        "host is still attached"
    );
    clients.app.close_tab(&slow).await.unwrap();
    clients.app.close_tab(&other).await.unwrap();
}

async fn embedded_tab_navigates_through_the_sdk(clients: &mut Clients) -> u64 {
    let before = clients.agent.snapshot(&clients.tab).await.unwrap();
    assert!(before.content.text.contains("First document"));
    clients.agent.navigate(&clients.tab, SECOND).await.unwrap();
    let after = clients.agent.snapshot(&clients.tab).await.unwrap();
    assert!(after.content.text.contains("Second document"));
    assert!(after.revision > before.revision);
    clients.assert_shared_tab(after.revision).await;
    after.revision
}

fn two_clients_keep_the_same_tab_across_view_sleep(
    runtime: &tokio::runtime::Runtime,
    clients: &mut Clients,
    host: &AppKitHost,
    parent: &NSView,
    revision: u64,
) -> u64 {
    let still = drive(runtime, host.sleep(&clients.tab)).unwrap();
    assert!(still.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(
        parent.subviews().count(),
        0,
        "sleep destroys the mounted view"
    );
    assert!(matches!(
        host.mount(&clients.tab, parent, FRAME),
        Err(clast_browser_view::Error::NoView(_))
    ));
    drive(runtime, async {
        eventually(async {
            while clients.agent.usage().await.unwrap().unloaded_tabs != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        clients.assert_shared_tab(revision).await;
        let awake = clients.assert_reloaded(revision).await;
        assert_eq!(clients.agent.usage().await.unwrap().unloaded_tabs, 0);
        awake
    })
}

async fn two_clients_keep_the_same_tab_across_host_loss(
    clients: &mut Clients,
    revision: u64,
    replacement: impl Future<Output = clast_browser_view::Result<AppKitHost>>,
) -> AppKitHost {
    let host = replacement.await.unwrap();
    clients.assert_reloaded(revision).await;
    host
}

struct Clients {
    app: Client,
    agent: Client,
    tab: Tab,
}

impl Clients {
    async fn connect(socket: &std::path::Path, token: &str) -> Self {
        let mut app = Client::connect(socket, token).await.unwrap();
        let agent = Client::connect(socket, token).await.unwrap();
        let tab = app.open_tab(Some(FIRST)).await.unwrap();
        Self { app, agent, tab }
    }

    async fn assert_shared_tab(&mut self, revision: u64) {
        for client in [&mut self.app, &mut self.agent] {
            let visible = client.list_tabs().await.unwrap();
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].tab, self.tab);
            assert_eq!(visible[0].url, SECOND);
            assert_eq!(visible[0].title.text, "Second");
            assert_eq!(visible[0].revision, revision);
        }
    }

    async fn assert_reloaded(&mut self, revision: u64) -> u64 {
        let reloaded = self.agent.snapshot(&self.tab).await.unwrap();
        assert!(reloaded.revision > revision);
        assert!(reloaded.content.text.contains("Second document"));
        assert_eq!(
            self.agent.take_notice(),
            Some(Notice::Reloaded {
                tab: self.tab.0.clone(),
                url: SECOND.into(),
            })
        );
        self.assert_shared_tab(reloaded.revision).await;
        reloaded.revision
    }

    async fn wait_for_host_loss(&mut self, revision: u64) {
        eventually(async {
            loop {
                if let Err(error) = self.agent.snapshot(&self.tab).await {
                    assert_eq!(error.code(), Some(ErrorCode::HostUnavailable));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        self.assert_shared_tab(revision).await;
    }
}

async fn eventually(work: impl Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(4), work)
        .await
        .unwrap();
}

fn resize_focus_inspect_and_detach(
    host: &AppKitHost,
    tab: &Tab,
    window: &NSWindow,
    parent: &NSView,
    daemon: &Daemon,
) {
    let view = parent
        .subviews()
        .firstObject()
        .unwrap()
        .downcast::<WKWebView>()
        .unwrap();
    let resized = Bounds {
        width: 512.0,
        height: 320.0,
        ..FRAME
    };
    host.set_bounds(tab, resized).unwrap();
    assert_eq!(
        view.frame(),
        NSRect::new(NSPoint::new(12.0, 16.0), NSSize::new(512.0, 320.0))
    );
    host.focus(tab).unwrap();
    let focused = window
        .firstResponder()
        .unwrap()
        .downcast::<NSView>()
        .unwrap();
    assert!(
        focused.isDescendantOf(&view),
        "the tab owns the first responder"
    );

    // SAFETY: this fixture uses macOS 13.3+ on the AppKit thread.
    assert!(!unsafe { view.isInspectable() });
    host.devtools(tab, true).unwrap();
    assert!(unsafe { view.isInspectable() });
    daemon.assert_no_process_tree_tcp_listeners();
    host.unmount(tab).unwrap();
    host.unmount(tab).unwrap();
    assert!(!unsafe { view.isInspectable() });
    assert_eq!(parent.subviews().count(), 0);
    host.mount(tab, parent, FRAME).unwrap();
    println!("resize_focus_inspect_and_detach passed");
}

fn window(mtm: MainThreadMarker) -> Retained<NSWindow> {
    // SAFETY: this is the AppKit thread and Retained owns the window.
    unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(640.0, 480.0)),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window
    }
}

fn drive<T: Send>(runtime: &tokio::runtime::Runtime, work: impl Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            runtime.block_on(async { tokio::time::timeout(Duration::from_secs(45), work).await })
        });
        let appkit = NSRunLoop::mainRunLoop();
        while !task.is_finished() {
            autoreleasepool(|_| appkit.runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01)));
        }
        task.join().unwrap().expect("native fixture timed out")
    })
}

struct Daemon {
    state: tempfile::TempDir,
    socket: std::path::PathBuf,
    child: Child,
}

impl Daemon {
    fn assert_no_process_tree_tcp_listeners(&self) {
        let daemon = self.child.id();
        let ps = Command::new("ps")
            .args(["-axo", "pid=,ppid="])
            .output()
            .unwrap();
        assert!(ps.status.success());
        let processes = String::from_utf8(ps.stdout).unwrap();
        let mut pids = vec![daemon, std::process::id()];
        let mut index = 0;
        while index < pids.len() {
            let parent = pids[index];
            pids.extend(processes.lines().filter_map(|line| {
                let mut fields = line.split_whitespace();
                let child: u32 = fields.next()?.parse().ok()?;
                (fields.next()?.parse::<u32>().ok()? == parent).then_some(child)
            }));
            index += 1;
        }
        let list = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let listeners = Command::new("lsof")
            .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-p", &list])
            .output()
            .unwrap();
        assert_eq!(
            listeners.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&listeners.stdout)
        );
        assert!(
            listeners.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&listeners.stderr)
        );
    }

    async fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Self {
            state,
            socket,
            child,
        };
        tokio::time::timeout(Duration::from_secs(60), async {
            while tokio::net::UnixStream::connect(daemon.socket())
                .await
                .is_err()
            {
                assert!(
                    daemon.child.try_wait().unwrap().is_none(),
                    "clast-browserd exited before listening"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("clast-browserd did not start");
        daemon
    }

    fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    async fn workspace(&self) -> String {
        let owner = std::fs::read_to_string(self.state.path().join("owner-token")).unwrap();
        Client::connect(self.socket(), &owner)
            .await
            .unwrap()
            .create_hosted_workspace()
            .await
            .unwrap()
            .token
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Give the daemon time to reap its Chromium child and profile.
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = Command::new("kill")
                .arg(self.child.id().to_string())
                .status();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
