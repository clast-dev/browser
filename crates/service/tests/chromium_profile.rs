//! Chromium profile lifetime and storage through the public SDK.

#[path = "../../../tests/support/processes.rs"]
mod processes;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Client, Error, ErrorCode, JoinRole, Notice, Tab, WorkspaceEngine, WorkspaceGrant,
    WorkspaceOptions,
};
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
        let mut service = Self {
            child: Self::spawn(&socket, state.path(), args),
            socket,
            state,
        };
        service.listening().await;
        service
    }

    fn spawn(socket: &Path, state: &Path, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(socket)
            .arg("--state-dir")
            .arg(state)
            .args(args)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    async fn listening(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(600);
        while clast_browser_os::local::Stream::connect(&self.socket)
            .await
            .is_err()
        {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("clast-browserd exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Ends the service with `stop` and starts one on the same state.
    async fn restart(&mut self, stop: impl FnOnce(&mut Child)) {
        stop(&mut self.child);
        self.child = Self::spawn(&self.socket, self.state.path(), &[]);
        self.listening().await;
    }

    async fn owner(&self) -> Client {
        let token = std::fs::read_to_string(self.state.path().join("owner-token")).unwrap();
        Client::connect(&self.socket, &token).await.unwrap()
    }

    async fn workspace(&self) -> Client {
        let grant = self
            .owner()
            .await
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        Client::connect(&self.socket, &grant.token).await.unwrap()
    }

    /// The workspace of the person's own tabs, and their connection to it.
    async fn person(&self) -> (WorkspaceGrant, Client) {
        let mut owner = self.owner().await;
        let grant = owner.browser().create_person_workspace().await.unwrap();
        let person = Client::connect(&self.socket, &grant.host_token).await;
        (grant, person.unwrap())
    }

    fn browsers(&self) -> Vec<u32> {
        let service = self.child.id();
        processes::all()
            .into_iter()
            .filter(|p| p.ppid == service && p.command.contains("chrome-headless"))
            .map(|p| p.pid)
            .collect()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        processes::stop(&mut self.child);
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
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    ws.open_tab(None).await.unwrap();
    let [pid] = service.browsers()[..] else {
        panic!("expected one Chromium process");
    };
    let args = processes::command(pid);
    let (_, args) = args.split_once("--user-data-dir=").unwrap();
    let (path, _) = args.split_once(" --").unwrap();
    let profile = Path::new(path);
    assert!(profile.is_dir(), "{}", profile.display());

    owner.browser().end_session(&grant.workspace).await.unwrap();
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

/// A site whose `/login` signs in for a day, and whose pages say who is in.
async fn site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]).to_lowercase();
                let login = request.starts_with("get /login ");
                let cookie = match login {
                    true => "set-cookie: sid=ada; Max-Age=86400; HttpOnly\r\n",
                    false => "",
                };
                let body = match login || request.contains("sid=ada") {
                    true => "Hello Ada",
                    false => "Please sign in",
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n{cookie}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    url
}

/// What `url` says in a new tab.
async fn read(client: &mut Client, url: &str) -> String {
    let tab = client.open_tab(Some(url)).await.unwrap();
    client.snapshot(&tab).await.unwrap().content.text
}

/// #1049: whichever way the workspace, its browser or the service ends.
#[tokio::test]
async fn the_persons_sign_ins_outlast_their_workspace() {
    let site = site().await;
    let mut service = Service::launch(&[]).await;
    let (first, mut person) = service.person().await;
    let page = read(&mut person, &format!("{site}/login")).await;
    assert!(page.contains("Hello Ada"), "{page}");

    // The app quits and starts again within the grace of the last end.
    drop(person);
    let mut owner = service.owner().await;
    owner.browser().end_session(&first.workspace).await.unwrap();
    let (second, mut person) = service.person().await;
    let page = read(&mut person, &site).await;
    assert!(page.contains("Hello Ada"), "after a quit: {page}");
    let [browser] = service.browsers()[..] else {
        panic!("one browser at a time on the profile");
    };

    processes::kill(browser);
    let crashed = person.open_tab(None).await.unwrap_err();
    assert_eq!(crashed.code(), Some(ErrorCode::BrowserCrashed));
    let page = read(&mut person, &site).await;
    assert!(page.contains("Hello Ada"), "after a crash: {page}");

    // The app was killed: nobody ended its workspace.
    drop(person);
    let (_, mut person) = service.person().await;
    let page = read(&mut person, &site).await;
    assert!(page.contains("Hello Ada"), "after a killed app: {page}");
    // Its browser had to go first.
    assert_eq!(service.browsers().len(), 1);
    let sessions = owner.browser().list_sessions().await.unwrap();
    assert!(sessions.iter().all(|open| open.id != second.workspace));

    let page = read(&mut service.workspace().await, &site).await;
    assert!(page.contains("Please sign in"), "an agent's: {page}");

    for stop in [processes::stop, killed] {
        service.restart(stop).await;
        let (_, mut person) = service.person().await;
        let page = read(&mut person, &site).await;
        assert!(page.contains("Hello Ada"), "after a restart: {page}");
    }
    let page = read(&mut service.workspace().await, &site).await;
    assert!(page.contains("Please sign in"), "an agent's: {page}");
}

#[tokio::test]
async fn no_agent_gets_into_the_persons_workspace() {
    let service = Service::launch(&[]).await;
    let (grant, mut person) = service.person().await;
    assert_eq!(grant.token, "");
    let code = |e: Error| e.code();
    let refused = Client::connect(&service.socket, &grant.token).await;
    assert_eq!(refused.err().and_then(code), Some(ErrorCode::Unauthorized));
    let tab = person.open_tab(None).await.unwrap();
    let shared = person.browser().share_tab(&tab).await;
    assert_eq!(shared.err().and_then(code), Some(ErrorCode::Forbidden));
    let joinable = person.browser().set_joinable(Some("Mine")).await;
    assert_eq!(joinable.err().and_then(code), Some(ErrorCode::Forbidden));

    let mut owner = service.owner().await;
    for role in [JoinRole::Feature, JoinRole::App] {
        let granted = owner.browser().issue_grant(&grant.workspace, "x", role);
        let refused = granted.await.err().and_then(code);
        assert_eq!(refused, Some(ErrorCode::Forbidden));
    }

    // Whoever lists the sessions can tell it from an agent's.
    let _agent = service.workspace().await;
    let sessions = owner.browser().list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    for open in sessions {
        assert_eq!(open.person, open.id == grant.workspace, "{open:?}");
    }

    // Another copy of the app neither takes the tabs nor ends them.
    let second = owner.browser().create_person_workspace().await;
    assert_eq!(second.err().and_then(code), Some(ErrorCode::Busy));
    assert_eq!(person.list_tabs().await.unwrap().len(), 1);
    let refused = person.browser().create_person_workspace().await;
    assert_eq!(refused.err().and_then(code), Some(ErrorCode::Forbidden));
}

/// A browser whose service was killed can take a while to go. The next one
/// must not run on the same profile meanwhile: it would find it empty.
#[cfg(unix)]
#[tokio::test]
async fn the_persons_next_browser_waits_for_one_that_outlived_its_service() {
    let url = fixture().await;
    let mut service = Service::launch(&[]).await;
    let (_, mut person) = service.person().await;
    let write = format!("{url}?write=kept");
    let tab = person.open_tab(Some(&write)).await.unwrap();
    profile_storage(&mut person, &tab).await;
    let [stuck] = service.browsers()[..] else {
        panic!("expected one Chromium process");
    };
    signal(stuck, "STOP");
    service.restart(killed).await;

    let (_, mut person) = service.person().await;
    let opening = tokio::spawn(async move {
        let tab = person.open_tab(Some(&url)).await.unwrap();
        profile_storage(&mut person, &tab).await
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(service.browsers().is_empty(), "two on one profile");
    signal(stuck, "CONT");
    let page = opening.await.unwrap();
    assert!(page.contains("IndexedDB=kept CacheStorage=kept"), "{page}");
}

fn killed(child: &mut Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(unix)]
fn signal(pid: u32, name: &str) {
    let sent = Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status();
    assert!(sent.unwrap().success());
}

/// The 15 s `docs/reference.md` states, and some more for a busy machine.
#[cfg(unix)]
const ENDS_WITHIN: Duration = Duration::from_secs(20);

/// Browsers held by SIGSTOP. A failed test ends them: they would outlive it.
#[cfg(unix)]
struct Stuck(Vec<u32>);

#[cfg(unix)]
impl Drop for Stuck {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for pid in self.0.iter().map(u32::to_string) {
                let _ = Command::new("kill").args(["-9", &pid]).status();
            }
        }
    }
}

/// Stops the service, which has to end itself and the `stuck` browsers.
#[cfg(unix)]
async fn ends_in_time(service: &mut Service, stuck: &Stuck) {
    signal(service.child.id(), "TERM");
    let deadline = Instant::now() + ENDS_WITHIN;
    let status = loop {
        if let Some(status) = service.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the service did not end");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "{status}");
    let left = processes::all().into_iter().map(|p| p.pid);
    let left: Vec<_> = left.filter(|pid| stuck.0.contains(pid)).collect();
    assert!(left.is_empty(), "browsers outlived their service: {left:?}");
}

/// Each stuck browser gets 10 s to quit, all of them the same ones (#1240).
#[cfg(unix)]
#[tokio::test]
async fn a_service_ends_in_time_with_several_stuck_browsers() {
    let mut service = Service::launch(&["--engine-sleep-after", "off"]).await;
    for _ in 0..3 {
        service.workspace().await.open_tab(None).await.unwrap();
    }
    let stuck = Stuck(service.browsers());
    assert_eq!(stuck.0.len(), 3);
    for pid in &stuck.0 {
        signal(*pid, "STOP");
    }
    ends_in_time(&mut service, &stuck).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_service_ends_in_time_while_a_browser_hangs_as_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let hangs = dir.path().join("chrome-headless-hangs");
    // Written by another process: a child another test starts meanwhile
    // could hold the file open, and then it does not run.
    let script = r#"printf '#!/bin/sh\nkill -STOP $$\n' > "$0" && chmod +x "$0""#;
    let written = Command::new("sh").args(["-c", script]).arg(&hangs).status();
    assert!(written.unwrap().success());
    let mut service = Service::launch(&["--chrome", hangs.to_str().unwrap()]).await;
    let mut agent = service.workspace().await;
    let opening = tokio::spawn(async move { agent.open_tab(None).await });
    let deadline = Instant::now() + Duration::from_secs(20);
    while service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "no browser started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stuck = Stuck(service.browsers());
    ends_in_time(&mut service, &stuck).await;
    assert!(opening.await.unwrap().is_err());
}

/// The limit is for agents.
#[tokio::test]
async fn the_persons_workspace_needs_no_place_among_the_sessions() {
    let service = Service::launch(&["--max-sessions", "1"]).await;
    let _agent = service.workspace().await;
    service.person().await;
}

/// Only the last of them lives, whoever asks at the same time or takes the
/// end of an earlier one back.
#[tokio::test]
async fn the_person_has_one_workspace_at_a_time() {
    let service = Service::launch(&[]).await;
    let (first, person) = service.person().await;
    let (mut one, mut two, mut undo) = (
        service.owner().await,
        service.owner().await,
        service.owner().await,
    );
    undo.browser().end_session(&first.workspace).await.unwrap();
    let both = async {
        tokio::join!(
            one.browser().create_person_workspace(),
            two.browser().create_person_workspace(),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(person);
                // Until the first is closed for good.
                while undo.browser().cancel_end(&first.workspace).await.is_ok()
                    || undo.browser().end_session(&first.workspace).await.is_ok()
                {}
            }
        )
    };
    let (one, two, ()) = both.await;
    let made = [one.unwrap(), two.unwrap()];
    let deadline = Instant::now() + Duration::from_secs(10);
    let left = loop {
        let left = undo.browser().list_sessions().await.unwrap();
        if left.len() == 1 || Instant::now() > deadline {
            break left;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let [left] = &left[..] else {
        panic!("{left:?}");
    };
    let last = made.iter().find(|made| made.workspace == left.id);
    let last = Client::connect(&service.socket, &last.unwrap().host_token).await;
    last.unwrap().open_tab(None).await.unwrap();
}
