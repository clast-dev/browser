//! `bridge` carries one connection to this machine's service over its
//! standard input and output, for a client on another machine that starts it
//! through `ssh`. Here a socket whose every connection starts the command
//! stands in for `ssh`, so the SDK's own client is at the other end.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use clast_browser_engine_fake::{DrivingEngine, KeyLog};
use clast_browser_os::local;
use clast_browser_sdk::{Client, DriveInput, Endpoint, ErrorCode, FrameFormat, Tab};
use clast_browser_service::Service;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;

pub const SOON: Duration = Duration::from_secs(20);

fn bridge(state: &Path) -> Child {
    bridge_with(state, &[])
}

fn bridge_with(state: &Path, options: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .arg("bridge")
        .args(options)
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env_remove("CLAST_BROWSER_SOCKET")
        // The service here is this test's, not one to replace.
        .env("CLAST_BROWSER_AUTOSTART", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// A service with an agent that has a tab.
pub struct Server {
    pub state: PathBuf,
    pub session: String,
    pub tab: Tab,
    pub agent: Client,
    dir: tempfile::TempDir,
}

pub async fn server() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("s");
    std::fs::create_dir(&state).unwrap();
    let socket = state.join("browser.sock");
    let listener = local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(DrivingEngine(KeyLog::default()), state.join("files"));
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    tokio::spawn(service.serve(listener));

    let mut person = Client::connect(&socket, &owner).await.unwrap();
    let grant = person.create_workspace().await.unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    Server {
        state,
        session: grant.workspace,
        tab,
        agent,
        dir,
    }
}

impl Server {
    pub async fn agent_has_its_tab(&mut self) {
        while self.agent.reload(&self.tab).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// An endpoint on the "laptop" that reaches the server only through
/// `bridge`.
struct Remote {
    server: Server,
    laptop: Endpoint,
}

async fn remote() -> Remote {
    remote_with(&[]).await
}

async fn remote_with(options: &'static [&'static str]) -> Remote {
    let server = server().await;
    let laptop = server.dir.path().join("l");
    std::fs::create_dir(&laptop).unwrap();
    // The laptop knows no token.
    std::fs::write(laptop.join("owner-token"), "").unwrap();
    let near = laptop.join("browser.sock");
    let listener = local::Listener::bind(&near).unwrap();
    let state = server.state.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut child = bridge_with(&state, options);
            tokio::spawn(async move {
                let (mut read, mut write) = stream.into_split();
                let mut input = child.stdin.take().unwrap();
                let mut output = child.stdout.take().unwrap();
                let up = async {
                    let _ = tokio::io::copy(&mut read, &mut input).await;
                    drop(input);
                    std::future::pending::<()>().await;
                };
                // As `ssh`, it leaves when the command does. A Windows pipe
                // stays open while either half of it does, and what the
                // person said last may have reached a command that just ended.
                tokio::select! {
                    () = up => {}
                    _ = tokio::io::copy(&mut output, &mut write) => {}
                }
                drop((read, write));
                child.wait().await.unwrap();
            });
        }
    });
    Remote {
        server,
        laptop: Endpoint {
            socket: near,
            state_dir: Some(laptop),
            token: None,
            host_token: None,
        },
    }
}

pub const CLICK: DriveInput = DriveInput::Click {
    x: 1.0,
    y: 2.0,
    count: 1,
    extend: false,
};

#[tokio::test]
async fn a_person_elsewhere_lists_watches_drives_and_hands_back_by_leaving() {
    let mut r = remote().await;
    let sessions = r.laptop.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].id, r.server.session);

    let mut watch = r
        .laptop
        .watch(&r.server.session, &r.server.tab)
        .await
        .unwrap();
    let frame = timeout(SOON, watch.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(frame.format, FrameFormat::Png);

    let mut driver = r.laptop.driver().await.unwrap();
    let browser = driver.browser();
    browser
        .drive(&r.server.session, &r.server.tab, CLICK)
        .await
        .unwrap();
    let refused = r.server.agent.reload(&r.server.tab).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));

    // The person's machine goes away without handing back.
    drop(driver);
    timeout(SOON, r.server.agent_has_its_tab()).await.unwrap();
}

/// A network that fails without a word closes no connection.
#[tokio::test]
async fn a_person_who_falls_silent_for_too_long_loses_the_tab() {
    let mut r = remote_with(&["--silence-limit", "3"]).await;
    let mut driver = r.laptop.driver().await.unwrap();
    let (session, tab) = (r.server.session.clone(), r.server.tab.clone());
    let click = async |driver: &mut Client| {
        let browser = driver.browser();
        browser.drive(&session, &tab, CLICK).await
    };
    // Longer than the limit in all, but never silent for that long.
    for _ in 0..8 {
        click(&mut driver).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let refused = r.server.agent.reload(&r.server.tab).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));
    timeout(SOON, r.server.agent_has_its_tab()).await.unwrap();
    let last = timeout(SOON, click(&mut driver)).await;
    assert!(last.expect("an answer").is_err(), "still connected");
}

#[test]
fn a_silence_limit_is_a_number_of_seconds_above_zero() {
    for options in [&["--silence-limit"][..], &["--silence-limit", "0"], &["x"]] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
            .arg("bridge")
            .args(options)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{options:?}");
        assert!(out.stdout.is_empty());
    }
}

#[tokio::test]
async fn the_newer_protocol_with_its_binary_images_passes_too() {
    let r = remote().await;
    let person = Client::connect_negotiated(&r.laptop.socket, "").await;
    let person = person.unwrap();
    let mut person = person;
    assert!(person.multiplex().is_some(), "protocol 4");
    let sessions = person.browser().list_sessions().await.unwrap();
    assert_eq!(sessions[0].id, r.server.session);
    let browser = person.browser();
    browser
        .drive(&r.server.session, &r.server.tab, CLICK)
        .await
        .unwrap();
    let browser = person.browser();
    browser
        .drive_end(&r.server.session, &r.server.tab)
        .await
        .unwrap();
    let watch = clast_browser_sdk::Watch::open(person, &r.server.session, &r.server.tab).await;
    let mut watch = watch.unwrap();
    let frame = timeout(SOON, watch.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(frame.image, clast_browser_engine_fake::FAKE_PNG);
}

/// Its input stays open here, as `ssh` leaves it: the command must end
/// because the service hung up.
#[tokio::test]
async fn a_token_of_its_own_is_not_replaced_and_the_refusal_arrives() {
    let r = remote().await;
    let mut child = bridge(&r.server.state);
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"{\"type\":\"hello\",\"protocol\":3,\"token\":\"wrong\"}\n")
        .await
        .unwrap();
    let mut said = String::new();
    let mut output = child.stdout.take().unwrap();
    timeout(SOON, output.read_to_string(&mut said))
        .await
        .unwrap()
        .unwrap();
    assert!(said.contains("\"unauthorized\""), "{said}");
    let status = timeout(SOON, child.wait()).await.unwrap().unwrap();
    assert!(status.success(), "{status}");
    drop(input);
}

#[tokio::test]
async fn the_owner_token_is_never_printed() {
    let r = remote().await;
    let owner = std::fs::read_to_string(r.server.state.join("owner-token")).unwrap();
    let mut child = bridge(&r.server.state);
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"{\"type\":\"hello\",\"protocol\":3,\"token\":\"\"}\n")
        .await
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut said = String::new();
    timeout(SOON, output.read_line(&mut said))
        .await
        .unwrap()
        .unwrap();
    assert!(said.contains("\"owner\""), "{said}");
    drop(input);
    timeout(SOON, output.read_to_string(&mut said))
        .await
        .unwrap()
        .unwrap();
    let out = timeout(SOON, child.wait_with_output()).await.unwrap();
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
    let errors = String::from_utf8(out.stderr).unwrap();
    assert!(!said.contains(&owner) && !errors.contains(&owner));
}

#[tokio::test]
async fn without_a_service_it_fails_and_says_so_only_on_standard_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = bridge(dir.path());
    let hello = b"{\"type\":\"hello\",\"protocol\":3,\"token\":\"wrong\"}\n";
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(hello).await;
    let out = timeout(SOON, child.wait_with_output()).await.unwrap();
    let out = out.unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.starts_with("clast-browser: "), "{said}");
}

#[tokio::test]
async fn a_first_message_without_an_end_is_refused() {
    let r = remote().await;
    let mut child = bridge(&r.server.state);
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(&vec![b'x'; 64 << 10]).await;
    let out = timeout(SOON, child.wait_with_output()).await.unwrap();
    let out = out.unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}
