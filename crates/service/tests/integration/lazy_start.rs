//! #924: the service answers before it has a browser, starts one only for
//! a call that needs it, and installs it in the background.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_engine::fake::FakeEngine;
use clast_browser_engine::{DynEngine, Engine as _};
use clast_browser_sdk::{Client, ErrorCode, WorkspaceEngine, WorkspaceOptions};
use clast_browser_service::{Config, Installer, Service};

use crate::processes;

/// A service on the fake engine that launches it through `installer`,
/// counting launches.
fn service(
    dir: &Path,
    installer: Arc<Installer<()>>,
    launches: Arc<AtomicUsize>,
) -> (PathBuf, String) {
    let socket = dir.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = Config {
        files_dir: dir.join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(move || {
            let (installer, launches) = (installer.clone(), launches.clone());
            Box::pin(async move {
                installer.get().await?;
                launches.fetch_add(1, Ordering::SeqCst);
                Ok(DynEngine::new(FakeEngine))
            })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::unstarted("fake", FakeEngine.capabilities(), config);
    tokio::spawn(service.serve(listener));
    (socket, owner)
}

async fn workspace(socket: &Path, owner: &str) -> Client {
    let grant = Client::connect(socket, owner)
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    Client::connect(socket, &grant.token).await.unwrap()
}

/// A download that waits for `release` and counts its runs; each run
/// fails while `fail` holds runs left to fail.
struct Download {
    runs: AtomicUsize,
    release: Mutex<bool>,
    released: std::sync::Condvar,
    fail: AtomicUsize,
}

impl Download {
    fn new(fail: usize) -> Arc<Self> {
        Arc::new(Self {
            runs: AtomicUsize::new(0),
            release: Mutex::new(false),
            released: std::sync::Condvar::new(),
            fail: AtomicUsize::new(fail),
        })
    }

    fn installer(self: &Arc<Self>) -> Arc<Installer<()>> {
        let me = self.clone();
        let installer = Installer::new(move |progress| {
            me.runs.fetch_add(1, Ordering::SeqCst);
            progress(64_000_000, Some(128_000_000));
            let mut released = me.release.lock().unwrap();
            while !*released {
                released = me.released.wait(released).unwrap();
            }
            *released = false;
            if me.fail.load(Ordering::SeqCst) > 0 {
                me.fail.fetch_sub(1, Ordering::SeqCst);
                return Err(io::Error::other("mirror answered 503"));
            }
            Ok(())
        });
        Arc::new(installer.with_grace(Duration::from_millis(50)))
    }

    fn finish(&self) {
        *self.release.lock().unwrap() = true;
        self.released.notify_all();
    }
}

async fn eventually_opens(ws: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match ws.open_tab(Some("http://fixture.test/a")).await {
            Ok(_) => return,
            Err(e) if e.code() == Some(ErrorCode::BrowserInstalling) => {}
            Err(e) => panic!("{e}"),
        }
        assert!(Instant::now() < deadline, "the install never finished");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_first_calls_share_one_download_and_work_once_it_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let download = Download::new(0);
    let launches = Arc::new(AtomicUsize::new(0));
    let (socket, owner) = service(dir.path(), download.installer(), launches.clone());
    let mut a = workspace(&socket, &owner).await;
    let mut b = workspace(&socket, &owner).await;

    let (ra, rb) = tokio::join!(
        a.open_tab(Some("http://fixture.test/a")),
        b.open_tab(Some("http://fixture.test/b")),
    );
    for e in [ra.unwrap_err(), rb.unwrap_err()] {
        assert_eq!(e.code(), Some(ErrorCode::BrowserInstalling), "{e}");
        assert!(e.to_string().contains("64 of 128 MB"), "{e}");
    }

    download.finish();
    eventually_opens(&mut a).await;
    b.open_tab(Some("http://fixture.test/b")).await.unwrap();
    assert_eq!(download.runs.load(Ordering::SeqCst), 1);
    assert_eq!(launches.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_download_is_reported_once_and_the_next_call_retries() {
    let dir = tempfile::tempdir().unwrap();
    let download = Download::new(1);
    let launches = Arc::new(AtomicUsize::new(0));
    let (socket, owner) = service(dir.path(), download.installer(), launches.clone());
    let mut ws = workspace(&socket, &owner).await;

    let e = ws.open_tab(None).await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::BrowserInstalling), "{e}");
    download.finish();
    let deadline = Instant::now() + Duration::from_secs(5);
    let failed = loop {
        let e = ws.open_tab(None).await.unwrap_err();
        if e.code() != Some(ErrorCode::BrowserInstalling) {
            break e;
        }
        assert!(Instant::now() < deadline, "the download never failed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(failed.code(), Some(ErrorCode::BrowserInstallFailed));
    assert!(
        failed.to_string().contains("mirror answered 503"),
        "{failed}"
    );

    // The next call starts the download again, and it succeeds this time.
    let e = ws.open_tab(None).await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::BrowserInstalling), "{e}");
    download.finish();
    eventually_opens(&mut ws).await;
    assert_eq!(download.runs.load(Ordering::SeqCst), 2);
    assert_eq!(launches.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_that_need_no_browser_never_start_one() {
    let dir = tempfile::tempdir().unwrap();
    let download = Download::new(0);
    let launches = Arc::new(AtomicUsize::new(0));
    let (socket, owner) = service(dir.path(), download.installer(), launches.clone());

    let mut ws = workspace(&socket, &owner).await;
    // Usage needs `Budget`, which the fake lacks; the daemon test covers it.
    assert!(ws.list_tabs().await.unwrap().is_empty());
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let sessions = owner.browser().list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(
        owner
            .browser()
            .session_tabs(&sessions[0].id)
            .await
            .unwrap()
            .is_empty()
    );
    owner.browser().settings().await.unwrap();

    assert_eq!(download.runs.load(Ordering::SeqCst), 0);
    assert_eq!(launches.load(Ordering::SeqCst), 0);
}

/// `clast-browserd` with an empty cache and no `--chrome`: nothing is
/// downloaded or launched until a call needs the browser.
struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    fn socket(&self) -> PathBuf {
        self.dir.path().join("b.sock")
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().join("cache")
    }

    fn start_with(env: &[(&str, &str)]) -> (Self, Instant) {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .envs(env.iter().copied())
            .arg("--socket")
            .arg(dir.path().join("b.sock"))
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .arg("--cache-dir")
            .arg(dir.path().join("cache"))
            .env_remove("CLAST_BROWSER_FREEZE_AFTER")
            .env_remove("CLAST_BROWSER_UNLOAD_IDLE_AFTER")
            .env_remove("CLAST_BROWSER_ENGINE_SLEEP_AFTER")
            .env_remove("CLAST_BROWSER_MAX_LOADED_TABS")
            .env_remove("CLAST_BROWSER_SESSION_SETTLE_AFTER")
            .env_remove("CLAST_BROWSER_SESSION_KEEP_SETTLED")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        (Self { child, dir }, started)
    }

    /// Whether the daemon has a child process: Chromium.
    fn has_children(&self) -> bool {
        let daemon = self.child.id();
        processes::all().iter().any(|p| p.ppid == daemon)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_answers_hello_at_once_and_starts_no_browser_unused() {
    let daemon_engine = if cfg!(target_os = "macos") {
        "firefox"
    } else {
        "webkit"
    };
    let (daemon, started) = Daemon::start_with(&[("CLAST_BROWSER_ENGINE", daemon_engine)]);
    while !clast_browser_os::local::answers(&daemon.socket()) {
        assert!(started.elapsed() < Duration::from_secs(5), "never bound");
        std::thread::sleep(Duration::from_millis(2));
    }
    let token = std::fs::read_to_string(daemon.dir.path().join("state/owner-token")).unwrap();
    // From the bound socket, not the spawn: a loaded host can take hundreds
    // of milliseconds to start any process. A hello that waited for a start
    // also leaves a download or a browser behind, checked below.
    let bound = Instant::now();
    let mut owner = Client::connect(&daemon.socket(), &token).await.unwrap();
    let answered = bound.elapsed();
    assert!(
        answered < Duration::from_secs(1),
        "hello after {answered:?}"
    );

    std::fs::write(
        daemon.dir.path().join("state/settings.toml"),
        "[sessions]\nengine = 'chromium'\n",
    )
    .unwrap();
    let grant = owner.create_workspace().await.unwrap();
    let created = owner.last_identity().unwrap();
    assert_eq!(created.engine.as_deref(), Some("chromium"));
    let mut ws = Client::connect(&daemon.socket(), &grant.token)
        .await
        .unwrap();
    assert!(ws.list_tabs().await.unwrap().is_empty());
    ws.usage().await.unwrap();
    owner.browser().list_sessions().await.unwrap();
    owner.browser().settings().await.unwrap();

    assert!(!daemon.has_children(), "the daemon started a browser");
    let cached = std::fs::read_dir(daemon.cache()).map_or(0, |d| d.count());
    assert_eq!(cached, 0, "the daemon started a download");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_daemon_exits_promptly_during_a_download() {
    // A proxy that accepts and never answers: the download hangs.
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let (mut daemon, started) = Daemon::start_with(&[
        ("HTTPS_PROXY", &url),
        ("https_proxy", &url),
        ("ALL_PROXY", &url),
        ("NO_PROXY", ""),
    ]);
    while !clast_browser_os::local::answers(&daemon.socket()) {
        assert!(started.elapsed() < Duration::from_secs(5), "never bound");
        std::thread::sleep(Duration::from_millis(2));
    }
    let token = std::fs::read_to_string(daemon.dir.path().join("state/owner-token")).unwrap();
    let mut owner = Client::connect(&daemon.socket(), &token).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut ws = Client::connect(&daemon.socket(), &grant.token)
        .await
        .unwrap();
    let e = ws.open_tab(None).await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::BrowserInstalling), "{e}");
    let (_stalled, _) = proxy.accept().unwrap();

    // SAFETY: signalling the child this test spawned.
    #[cfg(unix)]
    unsafe {
        libc::kill(daemon.child.id() as i32, libc::SIGTERM);
    }
    // Windows has no such signal: end the session and ask over the socket.
    #[cfg(windows)]
    {
        owner.browser().end_session(&grant.workspace).await.unwrap();
        let endpoint = clast_browser_sdk::Endpoint {
            socket: daemon.socket(),
            state_dir: Some(daemon.dir.path().join("state")),
            token: None,
            host_token: None,
        };
        while endpoint.stop_service().await.is_err() {
            assert!(started.elapsed() < Duration::from_secs(60), "still busy");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let stopped = Instant::now();
    while daemon.child.try_wait().unwrap().is_none() {
        assert!(
            stopped.elapsed() < Duration::from_secs(5),
            "the daemon waited for its download"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
