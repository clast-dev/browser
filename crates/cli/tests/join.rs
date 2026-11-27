//! #952: with no `CLAST_BROWSER_TOKEN`, the CLI joins the visible shell by
//! the person's approval, keeps the grant for later runs, and asks again
//! once the grant is revoked.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::host::{Host, HostCalls, HostSender};
use clast_browser_sdk::{Client, Event, Subscription};
use clast_browser_service::Service;

async fn run(state: &Path, args: &[&str]) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn finished(child: tokio::process::Child) -> (i32, String, String) {
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("the command ends")
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The next join request the shell sees.
async fn request(events: &mut Subscription) -> Option<u64> {
    let wait = async {
        loop {
            if let Event::JoinRequested { request, .. } = events.next().await.unwrap().unwrap() {
                return request;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(2), wait)
        .await
        .ok()
}

#[tokio::test]
async fn the_cli_joins_the_shell_once_and_asks_again_after_a_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    service.set_auto_allow_join(false);
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));

    // No window yet: no token and nothing to join is an error, not a new
    // headless workspace.
    let (code, _, err) = finished(run(state, &["tabs"]).await).await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("open the Clast Browser window"), "{err}");
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    assert!(owner.list_sessions().await.unwrap().is_empty());

    // The shell: a connected host whose workspace takes agents.
    let shell = owner.create_hosted_workspace().await.unwrap();
    let _host = Host::connect(&socket, &shell.host_token, "fake", &["open"])
        .await
        .unwrap();
    let mut requests = Client::connect(&socket, &shell.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &shell.host_token).await.unwrap();
    person.set_joinable(Some("Shell")).await.unwrap();

    let first = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("the first run asks");
    person.answer_join(asked, true).await.unwrap();
    let (code, _, err) = finished(first).await;
    assert_eq!(code, 0, "{err}");
    let kept = state.join("cli-grant");
    let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // A second run reuses the grant.
    let (code, _, err) = finished(run(state, &["tabs"]).await).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(request(&mut requests).await, None, "no second request");

    // Revoked in Manage Approved Agents: the next run asks again.
    for grant in person.list_grants().await.unwrap() {
        person.revoke_grant(&grant.grant).await.unwrap();
    }
    let again = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("asks after a revoke");
    person.answer_join(asked, false).await.unwrap();
    let (code, _, err) = finished(again).await;
    assert_eq!(code, 1);
    assert!(err.contains("the person denied the request"), "{err}");
    assert!(!kept.exists(), "the revoked grant is forgotten");
}

/// A shell window: a connected host whose workspace takes agents, the
/// requests it sees, and the person's connection that answers them.
async fn open_window(
    socket: &Path,
    owner: &mut Client,
) -> ((HostCalls, HostSender), Subscription, Client) {
    let shell = owner.create_hosted_workspace().await.unwrap();
    let host = Host::connect(socket, &shell.host_token, "fake", &["open"])
        .await
        .unwrap();
    let requests = Client::connect(socket, &shell.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let mut person = Client::connect(socket, &shell.host_token).await.unwrap();
    person.set_joinable(Some("Shell")).await.unwrap();
    (host, requests, person)
}

#[tokio::test]
async fn a_grant_of_a_window_that_quit_is_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    service.set_auto_allow_join(false);
    let socket = state.join("browser.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();

    let (host, mut requests, mut person) = open_window(&socket, &mut owner).await;
    let first = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("the first run asks");
    person.answer_join(asked, true).await.unwrap();
    assert_eq!(finished(first).await.0, 0);

    // The window quits while the service keeps running, and a new one
    // opens: the next run asks the new window instead of the old one.
    drop((host, requests, person));
    let (_host, mut requests, mut person) = open_window(&socket, &mut owner).await;
    let again = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("asks the new window");
    person.answer_join(asked, true).await.unwrap();
    let (code, _, err) = finished(again).await;
    assert_eq!(code, 0, "{err}");
}
