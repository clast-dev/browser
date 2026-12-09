//! Chromium profile lifetime and storage through the public SDK.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{Client, Notice, Tab};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Service {
    child: Child,
    socket: PathBuf,
    state: tempfile::TempDir,
}

impl Service {
    async fn launch(args: &[&str]) -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path())
            .args(args)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut service = Self {
            child,
            socket,
            state,
        };
        let deadline = Instant::now() + Duration::from_secs(600);
        while tokio::net::UnixStream::connect(&service.socket)
            .await
            .is_err()
        {
            if let Some(status) = service.child.try_wait().unwrap() {
                panic!("clast-browserd exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        service
    }

    async fn owner(&self) -> Client {
        let token = std::fs::read_to_string(self.state.path().join("owner-token")).unwrap();
        Client::connect(&self.socket, &token).await.unwrap()
    }

    async fn workspace(&self) -> Client {
        let grant = self
            .owner()
            .await
            .create_chromium_workspace()
            .await
            .unwrap();
        Client::connect(&self.socket, &grant.token).await.unwrap()
    }

    fn browsers(&self) -> Vec<u32> {
        let ps = Command::new("ps")
            .args(["-A", "-o", "pid=,ppid=,comm="])
            .output()
            .unwrap();
        assert!(ps.status.success());
        let service = self.child.id();
        String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid: u32 = fields.next()?.parse().ok()?;
                let parent: u32 = fields.next()?.parse().ok()?;
                (parent == service && fields.next()?.contains("chrome-headless")).then_some(pid)
            })
            .collect()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn fixture() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/profile-storage.html",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .and_then(|target| target.split('?').next());
                let (status, body) = if path == Some("/profile-storage.html") {
                    ("200 OK", include_str!("profile-storage.html"))
                } else {
                    ("404 Not Found", "")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    url
}

async fn profile_storage(ws: &mut Client, tab: &Tab) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = ws.snapshot(tab).await.unwrap().content.text;
        if page.contains("IndexedDB=") {
            return page;
        }
        assert!(
            Instant::now() < deadline,
            "storage probe did not finish: {page}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn chromium_profile_keeps_site_storage_across_sleep() {
    let url = fixture().await;
    let service =
        Service::launch(&["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]).await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{url}?write=kept")))
        .await
        .unwrap();
    let expected = "IndexedDB=kept CacheStorage=kept sessionStorage=kept frameStorage=kept";
    let before = profile_storage(&mut ws, &tab).await;
    assert!(before.contains(expected), "{before}");
    let [first] = service.browsers()[..] else {
        panic!("expected one Chromium process before sleep");
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browser never slept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    ws.snapshot(&tab).await.unwrap();
    assert_eq!(
        ws.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url,
        })
    );
    let after = profile_storage(&mut ws, &tab).await;
    let [woken] = service.browsers()[..] else {
        panic!("expected one Chromium process after sleep");
    };
    assert_ne!(woken, first);
    assert!(after.contains(expected), "after sleep: {after}");
}

#[tokio::test]
async fn chromium_profile_is_removed_after_ending_a_session() {
    let service = Service::launch(&["--engine-sleep-after", "off"]).await;
    let mut owner = service.owner().await;
    let grant = owner.create_chromium_workspace().await.unwrap();
    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    ws.open_tab(None).await.unwrap();
    let [pid] = service.browsers()[..] else {
        panic!("expected one Chromium process");
    };
    let args = Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    assert!(args.status.success());
    let args = String::from_utf8(args.stdout).unwrap();
    let (_, args) = args.split_once("--user-data-dir=").unwrap();
    let (path, _) = args.split_once(" --").unwrap();
    let profile = Path::new(path);
    assert!(profile.is_dir(), "{}", profile.display());

    owner.end_session(&grant.workspace).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while profile.exists() {
        assert!(
            Instant::now() < deadline,
            "{} remains after end",
            profile.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(service.browsers().is_empty());
}

#[tokio::test]
async fn chromium_profile_storage_is_isolated_between_sessions() {
    let url = fixture().await;
    let service = Service::launch(&["--engine-sleep-after", "off"]).await;
    let mut alice = service.workspace().await;
    let mut bob = service.workspace().await;
    let alice_tab = alice
        .open_tab(Some(&format!("{url}?write=alice")))
        .await
        .unwrap();
    let page = profile_storage(&mut alice, &alice_tab).await;
    assert!(
        page.contains("IndexedDB=alice CacheStorage=alice sessionStorage=alice frameStorage=alice"),
        "{page}"
    );
    let bob_tab = bob.open_tab(Some(&url)).await.unwrap();
    let page = profile_storage(&mut bob, &bob_tab).await;
    assert!(
        page.contains(
            "IndexedDB=missing CacheStorage=missing sessionStorage=missing frameStorage=missing"
        ),
        "{page}"
    );
    assert_eq!(
        service.browsers().len(),
        2,
        "one Chromium process per session"
    );
}

/// A session's own browser sleeps while a call of another session runs:
/// only its own calls keep it awake.
#[tokio::test]
async fn a_busy_session_keeps_no_other_sessions_browser_awake() {
    // Accepts and never answers: a navigation there stays in flight.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let service =
        Service::launch(&["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]).await;
    let mut idle = service.workspace().await;
    idle.open_tab(None).await.unwrap();
    let mut busy = service.workspace().await;
    let tab = busy.open_tab(None).await.unwrap();
    assert_eq!(service.browsers().len(), 2);
    let calling = tokio::spawn(async move { busy.navigate(&tab, &hang).await });

    let deadline = Instant::now() + Duration::from_secs(15);
    while service.browsers().len() != 1 {
        assert!(
            Instant::now() < deadline,
            "the idle session's browser never slept"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!calling.is_finished(), "the busy session's call still runs");
    calling.abort();
}
