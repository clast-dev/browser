//! #23: a WebKit workspace against a real clast-browserd, which starts this
//! app windowless (`--engine-host`) from beside itself and hands it the
//! workspace. The page runs at full speed with no window the person sees.
#![cfg(target_os = "macos")]

use std::path::Path;
use std::time::{Duration, Instant};

use clast_browser_sdk::{Client, Tab};
use tokio::time::{sleep, timeout};

#[path = "support/daemon.rs"]
mod daemon;

/// Ends the engine host this test's daemon started, if any, by the process
/// id behind its instance socket in the test's own state directory: it runs
/// in its own process group and outlives the daemon. Other sessions' apps
/// are never touched. Looked up at drop, so a failed start is cleaned too.
struct EngineHost(std::path::PathBuf);

impl Drop for EngineHost {
    fn drop(&mut self) {
        let instance = self.0.clone();
        // Off this test's runtime, which may be the one dropping this.
        let pid = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .ok()?;
            runtime.block_on(async {
                let stream = tokio::net::UnixStream::connect(&instance).await.ok()?;
                stream.peer_cred().ok()?.pid()
            })
        })
        .join()
        .ok()
        .flatten();
        if let Some(pid) = pid {
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
    }
}

/// The page's tick count, read from its paragraph.
async fn ticks(agent: &mut Client, tab: &Tab) -> Option<u64> {
    let snapshot = agent.snapshot(tab).await.unwrap();
    let text = &snapshot.content.text;
    let at = text.find("count ")? + "count ".len();
    text[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[tokio::test]
async fn the_daemon_starts_the_app_windowless_and_its_page_runs_at_full_speed() {
    let _one = STORES.lock().await;
    let shell = env!("CARGO_BIN_EXE_clast-browser-shell");
    let (_daemon, endpoint) = daemon::start().await;
    // The daemon looks for the app beside itself.
    let beside = daemon::build_daemon().with_file_name("clast-browser-shell");
    assert_eq!(
        beside,
        Path::new(shell),
        "the app is built beside the daemon"
    );

    let _host = EngineHost(endpoint.socket.with_extension("shell.sock"));

    let before = stores();
    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let mut owner = Client::connect(&endpoint.socket, &owner).await.unwrap();
    let grant = owner.create_workspace().await.unwrap();
    assert_eq!(grant.host_token, "", "no client hosts this workspace");
    let created = owner.last_identity().unwrap();
    assert_eq!(created.engine.as_deref(), Some("webkit"));

    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    // Counts animation frames. Timers keep running in a view in no window
    // (the unthrottle switches), but frames stop there
    // (`docs/view-hosting.md`, "Hidden WebKit tabs"): only a parked view
    // draws.
    let page = "data:text/html,<title>hidden</title><p id=p>count 0</p>\
                <script>let n=0;const f=()=>{p.textContent='count '+(++n);requestAnimationFrame(f)};\
                requestAnimationFrame(f)</script>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let identity = agent.last_identity().unwrap();
    assert_eq!(identity.engine.as_deref(), Some("webkit"));
    eprintln!(
        "default workspace identity.engine = {}",
        identity.engine.as_deref().unwrap()
    );
    let first = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(n) = ticks(&mut agent, &tab).await.filter(|n| *n > 0) {
                return (n, Instant::now());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the hidden page drew a frame");
    sleep(Duration::from_secs(3)).await;
    let last = ticks(&mut agent, &tab).await.unwrap();
    let rate = (last - first.0) as f64 / first.1.elapsed().as_secs_f64();
    assert!(
        rate >= 20.0,
        "{rate:.1} frames/s; a parked page holds 20 or more"
    );
    // The app is killed after the test; ending the workspace first deletes
    // its store.
    owner.end_session(&grant.workspace).await.unwrap();
    timeout(Duration::from_secs(60), async {
        while stores() != before {
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("ending the workspace deleted its store");
}

/// The process id behind the app's instance socket, if one listens.
async fn app_pid(instance: &Path) -> Option<i32> {
    let stream = tokio::net::UnixStream::connect(instance).await.ok()?;
    stream.peer_cred().ok()?.pid()
}

/// Serves `/set`, which sets a persistent cookie, and every other path,
/// which shows the cookie the request carried.
async fn cookie_server() -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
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
            let set = if request.starts_with("GET /set ") {
                "Set-Cookie: login=kept; Max-Age=3600; Path=/\r\n"
            } else {
                ""
            };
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

/// Held by each test that creates a WebKit workspace, so one test's new
/// store is the only one that appears while it runs.
static STORES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// WebKit has persistent stores by identifier from macOS 14; before, a
/// workspace keeps an ephemeral store.
fn persistent_stores() -> bool {
    let version = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .unwrap();
    let major = String::from_utf8_lossy(&version.stdout);
    major
        .split('.')
        .next()
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap()
        >= 14
}

/// The app's persistent WebKit stores, by directory name.
fn stores() -> std::collections::BTreeSet<String> {
    let dir = std::env::home_dir()
        .unwrap()
        .join("Library/WebKit/clast-browser-shell/WebsiteDataStore");
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The app quits: the next call starts it again, and the workspace's
/// cookie is still there. Ending the workspace deletes its store.
#[tokio::test]
async fn a_workspace_keeps_its_cookies_when_the_app_quits_until_it_ends() {
    if !persistent_stores() {
        eprintln!("skipped: WebKit has persistent stores from macOS 14");
        return;
    }
    let _one = STORES.lock().await;
    let (_daemon, endpoint) = daemon::start().await;
    let instance = endpoint.socket.with_extension("shell.sock");
    let _host = EngineHost(instance.clone());
    let base = cookie_server().await;
    let before = stores();

    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let mut owner = Client::connect(&endpoint.socket, &owner).await.unwrap();
    let grant = owner.create_webkit_workspace().await.unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&format!("{base}/set"))).await.unwrap();
    // The new app reopens this tab by its URL: at `/set` it would set the
    // cookie again and hide a lost one.
    let read = format!("{base}/read");
    agent.navigate(&tab, &read).await.unwrap();
    let first = app_pid(&instance)
        .await
        .expect("the daemon started the app");
    let ours: Vec<_> = stores().difference(&before).cloned().collect();
    assert_eq!(ours.len(), 1, "one new store: {ours:?}");

    std::process::Command::new("kill")
        .arg(first.to_string())
        .status()
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while app_pid(&instance).await == Some(first) {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the app quit");

    // The service may still be noticing the lost host: retry until the
    // workspace was handed to a new app.
    let text = timeout(Duration::from_secs(60), async {
        loop {
            if let Ok(tab) = agent.open_tab(Some(&read)).await {
                return agent.snapshot(&tab).await.unwrap().content.text;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("a new app hosts the workspace");
    assert!(text.contains("cookie login=kept"), "{text}");
    let second = app_pid(&instance).await.expect("an app hosts it");
    assert_ne!(second, first, "a new app process");

    owner.end_session(&grant.workspace).await.unwrap();
    timeout(Duration::from_secs(60), async {
        while stores().contains(&ours[0]) {
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("ending the workspace deleted its store");
}

/// The page's timer ticks and animation frames, read from its paragraph.
async fn counts(agent: &mut Client, tab: &Tab) -> (u64, u64) {
    let snapshot = agent.snapshot(tab).await.unwrap();
    let text = &snapshot.content.text;
    let read = |label: &str| -> u64 {
        let at = text.find(label).expect("the page shows its counts") + label.len();
        text[at..]
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or_default()
    };
    (read("ticks "), read("frames "))
}

/// #23's App Nap check: macOS naps only a bundled app, so this runs the
/// built `Clast Browser.app` (`scripts/mac-app.sh --no-install`), named by
/// `CLAST_APP`. Its daemon starts the bundle's app as engine host, and a
/// hidden page must keep 1 timer tick/s and drawing in every 10 s window
/// for `CLAST_HIDDEN_SECONDS` (default 600). Leave the Mac idle while it
/// runs: App Nap and WebKit's own throttling start during user idle.
#[tokio::test]
#[ignore = "needs a built app bundle in CLAST_APP and ten idle minutes"]
async fn the_bundled_app_keeps_a_hidden_page_running_while_idle() {
    let app =
        std::path::PathBuf::from(std::env::var("CLAST_APP").expect("CLAST_APP names the bundle"));
    let seconds: u64 = std::env::var("CLAST_HIDDEN_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let (_daemon, endpoint) =
        daemon::start_from(app.join("Contents/MacOS/clast-browserd"), None).await;
    let _host = EngineHost(endpoint.socket.with_extension("shell.sock"));
    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let grant = Client::connect(&endpoint.socket, &owner)
        .await
        .unwrap()
        .create_webkit_workspace()
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let page = "data:text/html,<title>soak</title><p id=p></p><script>\
                let t=0,f=0;const show=()=>p.textContent='ticks '+t+' frames '+f;\
                setInterval(()=>{t++;show()},100);\
                const d=()=>{f++;requestAnimationFrame(d)};requestAnimationFrame(d)</script>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    sleep(Duration::from_secs(2)).await;

    let window = Duration::from_secs(10);
    let mut slow = Vec::new();
    let (mut before, mut at) = (counts(&mut agent, &tab).await, Instant::now());
    for n in 1..=seconds / window.as_secs() {
        sleep(window).await;
        let asked = Instant::now();
        let now = counts(&mut agent, &tab).await;
        let answered = asked.elapsed();
        let span = at.elapsed().as_secs_f64();
        let ticks = (now.0 - before.0) as f64 / span;
        let frames = (now.1 - before.1) as f64 / span;
        eprintln!(
            "{:>4} s: {ticks:.1} ticks/s, {frames:.1} frames/s, snapshot {} ms",
            n * window.as_secs(),
            answered.as_millis()
        );
        if ticks < 1.0 || frames == 0.0 {
            slow.push(n * window.as_secs());
        }
        (before, at) = (now, Instant::now());
    }
    assert!(
        slow.is_empty(),
        "throttled in the windows ending at {slow:?} s"
    );
}
