//! #23: a WebKit workspace against a real clast-browserd, which starts this
//! app windowless (`--engine-host`) from beside itself and hands it the
//! workspace. The page runs at full speed with no window the person sees.
#![cfg(target_os = "macos")]

use std::path::Path;
use std::time::{Duration, Instant};

use clast_browser_sdk::host::Host;
use clast_browser_sdk::{
    AppAnswer, AppHost, AppWant, Client, CookieSameSite, Endpoint, Event, FileActivity,
    FileOutcome, Notice, ProfileHost, SecretValue, SigninScope, SiteCookie, Tab, WorkspaceEngine,
    WorkspaceOptions,
};
use tokio::time::{sleep, timeout};

#[path = "support/daemon.rs"]
mod daemon;
#[path = "support/hidden_app.rs"]
mod hidden_app;
use hidden_app::{EngineHost, store_exists, stores};
#[path = "../../../tests/support/window_lock.rs"]
mod window_lock;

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
    let _one = one_at_a_time().await;
    let (_daemon, endpoint) = daemon::start().await;
    let _host = EngineHost::new(endpoint.socket.with_extension("shell.sock"));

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
    let ours = persistent_stores().then(|| own_store(&endpoint));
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
    owner.browser().end_session(&grant.workspace).await.unwrap();
    if let Some(ours) = ours {
        store_deleted(&ours).await;
    }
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

/// The stores of this test's spaces and workspaces.
fn own_stores(endpoint: &Endpoint) -> Vec<String> {
    stores(endpoint.state_dir.as_ref().unwrap())
}

/// The store of this test's only workspace.
fn own_store(endpoint: &Endpoint) -> String {
    let ours = own_stores(endpoint);
    assert_eq!(ours.len(), 1, "one store: {ours:?}");
    ours.into_iter().next().unwrap()
}

/// Waits until ending the workspace deleted its store `ours`.
async fn store_deleted(ours: &str) {
    timeout(Duration::from_secs(60), async {
        while store_exists(ours) {
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("ending the workspace deleted its store");
}

/// Held by each test that creates a WebKit workspace: every one starts an app
/// of its own, and one of them measures how fast its page runs.
async fn one_at_a_time() -> (window_lock::Desktop, tokio::sync::MutexGuard<'static, ()>) {
    static HERE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let here = HERE.lock().await;
    let everywhere = tokio::task::spawn_blocking(window_lock::acquire);
    (everywhere.await.unwrap(), here)
}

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

/// The app quits: the next call starts it again, and the workspace's
/// cookie is still there. Ending the workspace deletes its store.
#[tokio::test]
async fn a_workspace_keeps_its_cookies_when_the_app_quits_until_it_ends() {
    if !persistent_stores() {
        eprintln!("skipped: WebKit has persistent stores from macOS 14");
        return;
    }
    let _one = one_at_a_time().await;
    let (_daemon, endpoint) = daemon::start().await;
    let instance = endpoint.socket.with_extension("shell.sock");
    let _host = EngineHost::new(instance.clone());
    let base = cookie_server().await;

    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let mut owner = Client::connect(&endpoint.socket, &owner).await.unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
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
    let ours = own_store(&endpoint);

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

    let listed = endpoint.state_dir.as_ref().unwrap().join("spaces.json");
    let id = ours.replace('-', "").to_lowercase();
    let lists = || std::fs::read_to_string(&listed).is_ok_and(|file| file.contains(&id));
    assert!(lists(), "the service lists the running workspace's store");
    owner.browser().end_session(&grant.workspace).await.unwrap();
    store_deleted(&ours).await;
    // #255: once the app said the store is gone, and not before.
    timeout(Duration::from_secs(30), async {
        while lists() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the service drops the removed store from its list");
}

/// Stops the daemon and starts another on the same state directory, as an
/// update or a reboot does.
async fn restart(daemon: &mut daemon::Daemon, endpoint: &Endpoint) {
    let state = endpoint.state_dir.as_ref().unwrap();
    std::process::Command::new("kill")
        .arg(daemon.0.id().to_string())
        .status()
        .unwrap();
    daemon.0.wait().unwrap();
    daemon.0 = std::process::Command::new(daemon::build_daemon())
        .arg("--socket")
        .arg(&endpoint.socket)
        .arg("--state-dir")
        .arg(state)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(60), async {
        while tokio::net::UnixStream::connect(&endpoint.socket)
            .await
            .is_err()
        {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the new daemon serves");
}

/// The app quits and the service is killed, so nobody ends the workspace:
/// the next app deletes its store, and no running workspace's.
#[tokio::test]
async fn the_next_app_deletes_the_store_a_killed_service_left_behind() {
    if !persistent_stores() {
        eprintln!("skipped: WebKit has persistent stores from macOS 14");
        return;
    }
    let _one = one_at_a_time().await;
    let (mut daemon, endpoint) = daemon::start().await;
    let instance = endpoint.socket.with_extension("shell.sock");
    let _host = EngineHost::new(instance.clone());
    let base = cookie_server().await;
    let grant = owner(&endpoint)
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await;
    let mut agent = Client::connect(&endpoint.socket, &grant.unwrap().token)
        .await
        .unwrap();
    agent.open_tab(Some(&format!("{base}/set"))).await.unwrap();
    let left = own_store(&endpoint);

    quit_app(&instance).await;
    daemon.0.kill().unwrap();
    restart(&mut daemon, &endpoint).await;
    assert!(store_exists(&left), "no app ran to delete it");

    let mut owner = owner(&endpoint).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    agent.open_tab(Some(&format!("{base}/set"))).await.unwrap();
    store_deleted(&left).await;
    let running = own_store(&endpoint);
    owner.browser().end_session(&grant.workspace).await.unwrap();
    store_deleted(&running).await;
}

async fn owner(endpoint: &Endpoint) -> Client {
    let file = endpoint.state_dir.as_ref().unwrap().join("owner-token");
    let token = std::fs::read_to_string(file).unwrap();
    Client::connect(&endpoint.socket, &token).await.unwrap()
}

/// Agents of `projects` in their own spaces, let in by a stand-in for the
/// person's window: outside the profile, joins are allowed at once.
async fn own_spaces(endpoint: &Endpoint, projects: [&str; 2]) -> [(String, Client); 2] {
    let window = owner(endpoint)
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await;
    let window = window.unwrap();
    let _views = Host::connect(&endpoint.socket, &window.host_token, "webkit", &["open"])
        .await
        .unwrap();
    let mut host = Client::connect(&endpoint.socket, &window.host_token)
        .await
        .unwrap();
    let _events = Client::connect(&endpoint.socket, &window.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    host.browser().set_joinable(Some("Window")).await.unwrap();
    let mut joined = Vec::new();
    for project in projects {
        let mut pairing = Client::pair(&endpoint.socket).await.unwrap();
        let grant = pairing
            .request_own_space(&window.workspace, "agent", project)
            .await
            .unwrap();
        let agent = Client::connect(&endpoint.socket, &grant.token)
            .await
            .unwrap();
        joined.push((grant.workspace, agent));
    }
    joined.try_into().ok().unwrap()
}

/// Clicks the page's button and types in its field, `times` each; the
/// page's count and text after it.
async fn click_and_type(agent: &mut Client, tab: &Tab, times: usize) -> String {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let of = |role: &str| {
        let line = text.lines().find(|l| l.contains(role)).expect(role);
        let at = line.find("[ref=").expect("a ref") + "[ref=".len();
        line[at..].split(']').next().unwrap().to_owned()
    };
    let (button, field) = (of("button"), of("textbox"));
    for _ in 0..times {
        agent.click(tab, &button).await.unwrap();
        agent.type_text(tab, &field, "x").await.unwrap();
    }
    agent.snapshot(tab).await.unwrap().content.text
}

/// #21: two projects' own spaces in the real app. Their cookies are apart,
/// both agents click and type at once, and a login and the open tabs are
/// still there after the app and the service both went away. Deleting a
/// space deletes its store.
#[tokio::test]
async fn own_spaces_are_apart_and_outlive_the_app_and_the_service() {
    if !persistent_stores() {
        eprintln!("skipped: WebKit has persistent stores from macOS 14");
        return;
    }
    let _one = one_at_a_time().await;
    let (mut daemon, endpoint) = daemon::start().await;
    let instance = endpoint.socket.with_extension("shell.sock");
    let _host = EngineHost::new(instance.clone());
    let base = cookie_server().await;
    let read = format!("{base}/read");

    let [(_, mut a), (_, mut b)] = own_spaces(&endpoint, ["/a", "/b"]).await;
    let login = a.open_tab(Some(&format!("{base}/set"))).await.unwrap();
    a.navigate(&login, &read).await.unwrap();
    let text = a.snapshot(&login).await.unwrap().content.text;
    assert!(text.contains("cookie login=kept"), "{text}");
    let other = b.open_tab(Some(&read)).await.unwrap();
    let text = b.snapshot(&other).await.unwrap().content.text;
    assert!(text.contains("cookie none"), "{text}");
    b.close_tab(&other).await.unwrap();

    let page = "data:text/html,<title>Input</title>\
                <button onclick='n.textContent=++c'>Add</button><input aria-label=Field>\
                <p id=n>0</p><script>let c=0</script>";
    let (on_a, on_b) = (
        a.open_tab(Some(page)).await.unwrap(),
        b.open_tab(Some(page)).await.unwrap(),
    );
    let (in_a, in_b) = tokio::join!(
        click_and_type(&mut a, &on_a, 5),
        click_and_type(&mut b, &on_b, 5)
    );
    for text in [in_a, in_b] {
        assert!(text.contains("xxxxx") && text.contains('5'), "{text}");
    }
    a.close_tab(&on_a).await.unwrap();
    let ours = own_stores(&endpoint);
    assert_eq!(ours.len(), 2, "a store each: {ours:?}");
    drop((a, b));

    let app = app_pid(&instance).await.expect("the app runs");
    std::process::Command::new("kill")
        .arg(app.to_string())
        .status()
        .unwrap();
    restart(&mut daemon, &endpoint).await;
    let [(space_a, mut a), (space_b, _b)] = own_spaces(&endpoint, ["/a", "/b"]).await;
    let tabs = timeout(Duration::from_secs(60), async {
        loop {
            if let Ok(tabs) = a.list_tabs().await {
                return tabs;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("a new app hosts the space");
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].url, read);
    let text = a.snapshot(&tabs[0].tab).await.unwrap().content.text;
    assert!(text.contains("cookie login=kept"), "{text}");

    let mut owner = owner(&endpoint).await;
    assert!(
        owner.browser().end_session(&space_a).await.is_err(),
        "not by End"
    );
    owner.browser().delete_space(&space_a).await.unwrap();
    owner.browser().delete_space(&space_b).await.unwrap();
    for store in &ours {
        store_deleted(store).await;
    }
}

/// Stops the app behind `instance` and waits until it is gone.
async fn quit_app(instance: &Path) {
    let app = app_pid(instance).await.expect("the app runs");
    std::process::Command::new("kill")
        .arg(app.to_string())
        .status()
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while app_pid(instance).await == Some(app) {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the app quit");
}

/// A cookie of the person's profile that a plain HTTP page is sent.
fn profile_cookie(name: &str, domain: &str) -> SiteCookie {
    let later = std::time::SystemTime::now() + Duration::from_secs(3600);
    let later = later.duration_since(std::time::UNIX_EPOCH).unwrap();
    SiteCookie {
        name: name.into(),
        value: "mine".into(),
        domain: domain.into(),
        path: "/".into(),
        expires: Some(later.as_secs() as i64),
        secure: false,
        http_only: true,
        same_site: Some(CookieSameSite::Lax),
    }
}

/// `agent` asks for the sign-in to app.localhost, which the person allows
/// "always for this site". Two of the site's cookies are copied, and none of
/// another site's.
async fn sign_in(profile: &mut ProfileHost, agent: &mut Client) {
    let allow = async {
        loop {
            if let Some(Event::SiteSigninRequested { request, .. }) = profile.next().await.unwrap()
            {
                let cookies = vec![
                    profile_cookie("host", "app.localhost"),
                    profile_cookie("wide", ".app.localhost"),
                    profile_cookie("other", "other.localhost"),
                ];
                let scope = SigninScope::Site;
                return profile.allow_site_signin(request, scope, cookies).await;
            }
        }
    };
    let (signin, allowed) = tokio::join!(
        agent.signin().request_site_signin("app.localhost", None),
        allow
    );
    allowed.unwrap();
    let signin = signin.unwrap();
    assert_eq!((signin.copied, signin.refused), (2, vec!["other".into()]));
}

async fn revoke(owner: &mut Client) {
    for approval in owner.signin().list_site_signins().await.unwrap() {
        owner
            .signin()
            .revoke_site_signin(&approval.approval)
            .await
            .unwrap();
    }
}

/// The page's text once an app hosts the space again.
async fn reopened(agent: &mut Client) -> (Tab, String) {
    timeout(Duration::from_secs(60), async {
        loop {
            if let Ok(tabs) = agent.list_tabs().await
                && let Some(open) = tabs.into_iter().next()
                && let Ok(page) = agent.snapshot(&open.tab).await
            {
                return (open.tab, page.content.text);
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("an app hosts the space")
}

/// #198: a site the person approved sees them as signed in inside the
/// agent's space, until the approval ends: revoked while the app runs or
/// while it is gone, or with the service that held it. The tab that loads
/// again after that is sent no cookie.
#[tokio::test]
async fn a_site_sign_in_reaches_a_space_until_its_approval_ends() {
    if !persistent_stores() {
        eprintln!("skipped: WebKit has persistent stores from macOS 14");
        return;
    }
    let _one = one_at_a_time().await;
    let (mut daemon, endpoint) = daemon::start().await;
    let instance = endpoint.socket.with_extension("shell.sock");
    let _host = EngineHost::new(instance.clone());
    let base = cookie_server().await;
    let at = |host: &str| format!("{}/read", base.replace("127.0.0.1", host));
    let mut profile = ProfileHost::attach(owner(&endpoint).await).await.unwrap();
    let mut person = owner(&endpoint).await;

    let [(space, mut a), (other, mut b)] = own_spaces(&endpoint, ["/a", "/b"]).await;
    let tab = a.open_tab(Some(&at("app.localhost"))).await.unwrap();
    let text = a.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("cookie none"), "{text}");

    sign_in(&mut profile, &mut a).await;
    a.reload(&tab).await.unwrap();
    let text = a.snapshot(&tab).await.unwrap().content.text;
    assert!(
        text.contains("host=mine") && text.contains("wide=mine"),
        "{text}"
    );
    let elsewhere = a.open_tab(Some(&at("other.localhost"))).await.unwrap();
    let text = a.snapshot(&elsewhere).await.unwrap().content.text;
    assert!(text.contains("cookie none"), "another site: {text}");
    a.close_tab(&elsewhere).await.unwrap();
    let apart = b.open_tab(Some(&at("app.localhost"))).await.unwrap();
    let text = b.snapshot(&apart).await.unwrap().content.text;
    assert!(text.contains("cookie none"), "another space: {text}");

    revoke(&mut person).await;
    a.reload(&tab).await.unwrap();
    let text = a.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("cookie none"), "revoked: {text}");

    sign_in(&mut profile, &mut a).await;
    quit_app(&instance).await;
    let (_, text) = reopened(&mut a).await;
    assert!(text.contains("host=mine"), "the app restarted: {text}");
    quit_app(&instance).await;
    revoke(&mut person).await;
    let (_, text) = reopened(&mut a).await;
    assert!(text.contains("cookie none"), "revoked asleep: {text}");

    sign_in(&mut profile, &mut a).await;
    drop((a, b, profile, person));
    restart(&mut daemon, &endpoint).await;
    let [(_, mut a), _b] = own_spaces(&endpoint, ["/a", "/b"]).await;
    let (_, text) = reopened(&mut a).await;
    assert!(text.contains("cookie none"), "the service ended: {text}");

    let ours = own_stores(&endpoint);
    let mut person = owner(&endpoint).await;
    person.browser().delete_space(&space).await.unwrap();
    person.browser().delete_space(&other).await.unwrap();
    for store in &ours {
        store_deleted(store).await;
    }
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
    let _host = EngineHost::new(endpoint.socket.with_extension("shell.sock"));
    let owner =
        std::fs::read_to_string(endpoint.state_dir.as_ref().unwrap().join("owner-token")).unwrap();
    let grant = Client::connect(&endpoint.socket, &owner)
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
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

/// Serves a page with a `target="_blank"` link at `/` and the page it
/// opens at `/popup`.
async fn popup_server() -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            // WebKit also opens connections it does not use yet.
            tokio::spawn(async move {
                let mut request = vec![0; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let body = if request[..n].starts_with(b"GET /popup ") {
                    "<title>Popup</title><button>Inside popup</button><p id=p>count 0</p>\
                 <script>let n=0;const f=()=>{p.textContent='count '+(++n);requestAnimationFrame(f)};\
                 requestAnimationFrame(f)</script>"
                } else if request[..n].starts_with(b"GET /refused ") {
                    "<title>Refused</title><script>window.open('/popup')</script>\
                 <button onclick=\"window.open('/popup'); window.open('/popup')\">Open two</button>"
                } else {
                    "<title>Links</title><a href=/popup target=_blank>Open in a new tab</a>"
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

/// #534: a `target="_blank"` link an agent clicks in a WebKit workspace
/// opens a tab the agent lists and uses.
#[tokio::test]
async fn a_blank_link_opens_a_tab_the_agent_lists_and_uses() {
    let _one = one_at_a_time().await;
    let (_daemon, endpoint) = daemon::start().await;
    let _host = EngineHost::new(endpoint.socket.with_extension("shell.sock"));
    let mut owner = owner(&endpoint).await;
    let grant = owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let opener = agent.open_tab(Some(&popup_server().await)).await.unwrap();
    let text = agent.snapshot(&opener).await.unwrap().content.text;
    let line = text
        .lines()
        .find(|l| l.contains("Open in a new tab"))
        .unwrap();
    let at = line.find("[ref=").expect("a ref") + "[ref=".len();
    let link = line[at..].split(']').next().unwrap().to_owned();
    agent.click(&opener, &link).await.unwrap();
    let tabs = timeout(Duration::from_secs(20), async {
        loop {
            let tabs = agent.list_tabs().await.unwrap();
            if tabs.iter().any(|t| t.url.ends_with("/popup")) {
                return tabs;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the link's tab is listed");
    assert_eq!(tabs.len(), 2, "{tabs:?}");
    let popup = tabs.iter().find(|t| t.url.ends_with("/popup")).unwrap();
    assert_eq!(popup.opener.as_ref(), Some(&opener), "names its opener");
    let page = agent.snapshot(&popup.tab).await.unwrap();
    assert!(page.content.text.contains("Inside popup"), "{page:?}");
    // The app parks the popup's view as it does any tab, so it draws.
    timeout(Duration::from_secs(10), async {
        while ticks(&mut agent, &popup.tab).await.is_none_or(|n| n == 0) {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the popup draws frames");
    owner.browser().end_session(&grant.workspace).await.unwrap();
}

/// #596: an agent hears of the windows that a page of a WebKit workspace was
/// refused: one on load, which comes before the app knows the tab's name, and
/// the second one of a click.
#[tokio::test]
async fn an_agent_hears_of_the_popups_a_webkit_page_was_refused() {
    let _one = one_at_a_time().await;
    let (_daemon, endpoint) = daemon::start().await;
    let _host = EngineHost::new(endpoint.socket.with_extension("shell.sock"));
    let mut owner = owner(&endpoint).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let connect = || Client::connect(&endpoint.socket, &grant.token);
    let mut events = connect().await.unwrap().subscribe().await.unwrap();
    let mut agent = connect().await.unwrap();
    // The tabs named by every report until the stream is quiet.
    let mut refused = async || {
        let mut tabs = Vec::new();
        while let Ok(event) = timeout(Duration::from_secs(2), events.next()).await {
            if let Event::PopupRefused { tab } = event.unwrap().expect("the stream is open") {
                tabs.push(Tab(tab));
            }
        }
        tabs
    };

    let url = format!("{}/refused", popup_server().await);
    let first = agent.open_tab(Some(&url)).await.unwrap();
    let second = agent.open_tab(Some(&url)).await.unwrap();
    assert_eq!(refused().await, [first, second.clone()], "on load");
    assert_eq!(agent.list_tabs().await.unwrap().len(), 2);
    click_named(&mut agent, &second, "Open two").await;
    assert_eq!(refused().await, [second], "the click's second window");
    assert_eq!(agent.list_tabs().await.unwrap().len(), 3);
    owner.browser().end_session(&grant.workspace).await.unwrap();
}

/// A page with a download and a file input that says what became of it.
async fn file_server() -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            // WebKit also opens connections it does not use yet.
            tokio::spawn(async move {
                let mut request = vec![0; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let report = request[..n].starts_with(b"GET /report");
                let (head, body) = match report {
                    true => (
                        "Content-Type: application/octet-stream\r\n\
                     Content-Disposition: attachment; filename=\"report.bin\"",
                        "the report",
                    ),
                    false => (
                        "Content-Type: text/html",
                        "<title>Files</title><a href=/report>Report</a>\
                     <input type=file aria-label=Pick onchange=\"this.files[0].text()\
                     .then(text => out.textContent = 'got ' + text)\" \
                     oncancel=\"out.textContent = 'cancelled'\"><p id=out></p>",
                    ),
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\n{head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

async fn click_named(agent: &mut Client, tab: &Tab, name: &str) {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let line = text.lines().find(|line| line.contains(name));
    let line = line.unwrap_or_else(|| panic!("no {name}: {text}"));
    let (_, rest) = line.split_once("[ref=").unwrap();
    let r = rest.split_once(']').unwrap().0.to_owned();
    agent.click(tab, &r).await.unwrap();
}

/// What the agent's calls told it of its files, once they did.
async fn told(agent: &mut Client, tab: &Tab) -> (FileActivity, FileOutcome) {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(Notice::FileActivity {
                activity, outcome, ..
            }) = agent.take_notice()
            {
                return (activity, outcome);
            }
            sleep(Duration::from_millis(25)).await;
            agent.snapshot(tab).await.unwrap();
        }
    })
    .await
    .expect("the agent hears of its file")
}

async fn page_says(agent: &mut Client, tab: &Tab, want: &str) {
    let says = async {
        while !agent
            .snapshot(tab)
            .await
            .unwrap()
            .content
            .text
            .contains(want)
        {
            sleep(Duration::from_millis(25)).await;
        }
    };
    let says = timeout(Duration::from_secs(10), says).await;
    says.unwrap_or_else(|_| panic!("the page never said {want}"));
}

async fn asks(app: &mut AppHost) -> (u64, AppWant) {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Event::AppRequested { request, want, .. } = app.next().await.unwrap().unwrap() {
                return (request, want);
            }
        }
    })
    .await
    .expect("the page asks the app")
}

/// #533: the pages of an agent's WebKit session ask the apps attached to it,
/// through the service, as Chromium's do.
#[tokio::test]
async fn an_agents_webkit_page_asks_the_apps_of_its_session_for_files() {
    let _one = one_at_a_time().await;
    let (_daemon, endpoint) = daemon::start().await;
    let _host = EngineHost::new(endpoint.socket.with_extension("shell.sock"));
    let base = file_server().await;
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| SecretValue(folder.path().join(name).to_str().unwrap().into());

    let mut creator = owner(&endpoint).await;
    let grant = creator
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Webkit))
        .await
        .unwrap();
    let mut agent = Client::connect(&endpoint.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent.open_tab(Some(&base)).await.unwrap();
    let ours = persistent_stores().then(|| own_store(&endpoint));

    // Nobody answers: the agent is told, and the page goes on.
    click_named(&mut agent, &tab, "Report").await;
    let nobody = |what| (what, FileOutcome::NoApp);
    assert_eq!(told(&mut agent, &tab).await, nobody(FileActivity::Download));
    click_named(&mut agent, &tab, "Pick").await;
    let picker = nobody(FileActivity::FilePicker);
    assert_eq!(told(&mut agent, &tab).await, picker);
    page_says(&mut agent, &tab, "cancelled").await;

    let session = Some(grant.workspace.as_str());
    let mut app = AppHost::attach(owner(&endpoint).await, session)
        .await
        .unwrap();
    // The app hears of it a moment after the service.
    let (request, want) = timeout(Duration::from_secs(10), async {
        loop {
            click_named(&mut agent, &tab, "Report").await;
            let asked = timeout(Duration::from_millis(500), app.next()).await;
            if let Ok(Ok(Some(Event::AppRequested { request, want, .. }))) = asked {
                return (request, want);
            }
        }
    })
    .await
    .expect("the download asks");
    let named = matches!(&want, AppWant::Download { filename, url }
        if filename == "report.bin" && *url == format!("{base}/report"));
    assert!(named, "{want:?}");
    let save = AppAnswer::Save {
        path: path("report.bin"),
        replace: false,
    };
    app.answer(request, save).await.unwrap();
    let ended = timeout(Duration::from_secs(10), async {
        loop {
            if let Event::AppDownloadEnded { request, saved } = app.next().await.unwrap().unwrap() {
                return (request, saved);
            }
        }
    });
    assert_eq!(ended.await.unwrap(), (request, true));
    let saved = std::fs::read_to_string(folder.path().join("report.bin")).unwrap();
    assert_eq!(saved, "the report");
    while told(&mut agent, &tab).await != (FileActivity::Download, FileOutcome::Finished) {}

    std::fs::write(folder.path().join("mine.txt"), "my file").unwrap();
    click_named(&mut agent, &tab, "Pick").await;
    let (request, want) = asks(&mut app).await;
    assert_eq!(want, AppWant::Files { multiple: false });
    let paths = vec![path("mine.txt")];
    app.answer(request, AppAnswer::Files { paths })
        .await
        .unwrap();
    page_says(&mut agent, &tab, "got my file").await;

    click_named(&mut agent, &tab, "Report").await;
    let (request, _) = asks(&mut app).await;
    app.answer(request, AppAnswer::Refuse).await.unwrap();

    // Another document ends the question.
    for name in ["Pick", "Report"] {
        click_named(&mut agent, &tab, name).await;
        let (request, _) = asks(&mut app).await;
        agent.reload(&tab).await.unwrap();
        let late = app.answer(request, AppAnswer::Refuse).await;
        assert_eq!(
            late.unwrap_err().code(),
            Some(clast_browser_sdk::ErrorCode::UnknownRequest),
            "{name}"
        );
    }
    creator
        .browser()
        .end_session(&grant.workspace)
        .await
        .unwrap();
    // A download that is over keeps nothing of it.
    if let Some(ours) = ours {
        store_deleted(&ours).await;
    }
}
