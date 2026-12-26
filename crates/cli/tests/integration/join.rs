//! #952: with no `CLAST_BROWSER_TOKEN`, the CLI joins the visible shell by
//! the person's approval, keeps the grant for later runs, and asks again
//! once the grant is revoked.

use std::path::Path;
use std::time::Duration;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::host::{Host, HostCalls, HostEvent, HostOp, HostResult, HostSender};
use clast_browser_sdk::{
    Client, Event, JoinRole, Subscription, Tab, WorkspaceEngine, WorkspaceOptions,
};
use clast_browser_service::Service;

fn command(state: &Path, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"));
    command
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn run(state: &Path, args: &[&str]) -> tokio::process::Child {
    command(state, args).spawn().unwrap()
}

/// #21: a grant to a project's own space is used again by that project
/// only, and ending the space takes the flag that says so.
#[tokio::test]
async fn an_own_space_grant_is_kept_for_its_project() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    service.set_auto_allow_join(false);
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    // No app ever hosts the space: the commands fail once they joined.
    service.set_webkit_host(state.join("no-app"), socket.clone(), None);
    service.set_webkit_host_timing(Duration::ZERO, Duration::ZERO);
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let (_host, mut requests, mut person) = open_window(&socket, &mut owner).await;
    let (one, two) = (state.join("one"), state.join("two"));
    std::fs::create_dir(&one).unwrap();
    std::fs::create_dir(&two).unwrap();
    let tabs = |project: &Path| {
        let mut command = command(state, &["tabs"]);
        command.env("CLAST_BROWSER_MODE", "own-space");
        command.current_dir(project).spawn().unwrap()
    };

    let first = tabs(&one);
    let asked = request(&mut requests).await.expect("the first run asks");
    person.browser().answer_join(asked, true).await.unwrap();
    let (_, _, err) = finished(first).await;
    assert!(err.contains("app"), "only the app is missing: {err}");
    let again = tabs(&one);
    assert_eq!(request(&mut requests).await, None, "no second request");
    finished(again).await;
    let other = tabs(&two);
    let asked = request(&mut requests).await.expect("another project asks");
    // The person lets that one into the window: the grant is its own too.
    person
        .browser()
        .allow_join_in(asked, None, false, JoinRole::Agent)
        .await
        .unwrap();
    let (code, _, err) = finished(other).await;
    assert_eq!(code, 0, "{err}");
    let again = tabs(&two);
    assert_eq!(request(&mut requests).await, None, "no second request");
    assert_eq!(finished(again).await.0, 0);
    let first = tabs(&one);
    let asked = request(&mut requests).await.expect("not the other's grant");
    person.browser().answer_join(asked, false).await.unwrap();
    finished(first).await;

    let sessions = owner.browser().list_sessions().await.unwrap();
    let space = sessions.iter().find(|s| s.space.is_some()).unwrap();
    let (code, _, err) = finished(run(state, &["sessions", "end", &space.id]).await).await;
    assert_eq!(code, 1);
    assert!(err.contains("deletes its logins"), "{err}");
    let delete = ["sessions", "end", &space.id, "--delete-space"];
    assert_eq!(finished(run(state, &delete).await).await.0, 0);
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
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));

    // No window yet: no token and nothing to join is an error, not a new
    // headless workspace.
    let (code, _, err) = finished(run(state, &["tabs"]).await).await;
    assert_eq!(code, 1, "{err}");
    let hint = if cfg!(windows) {
        "in PowerShell: $env:CLAST_BROWSER_TOKEN"
    } else if cfg!(target_os = "macos") {
        "open the Clast Browser window"
    } else {
        "eval \"$(clast-browser workspace)\""
    };
    assert!(err.contains(hint), "{err}");
    // #927: elsewhere the window takes no joins.
    let window = err.contains("Clast Browser window");
    assert_eq!(window, cfg!(target_os = "macos"), "{err}");
    let (code, _, err) = finished(run(state, &["notes", "watch"]).await).await;
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("set CLAST_BROWSER_TOKEN"), "{err}");
    let window = err.contains("Clast Browser window");
    assert_eq!(window, cfg!(target_os = "macos"), "{err}");
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    assert!(owner.browser().list_sessions().await.unwrap().is_empty());

    // The shell: a connected host whose workspace takes agents.
    let shell = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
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
    person.browser().set_joinable(Some("Shell")).await.unwrap();

    let first = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("the first run asks");
    person.browser().answer_join(asked, true).await.unwrap();
    let (code, _, err) = finished(first).await;
    assert_eq!(code, 0, "{err}");
    let kept = state.join("cli-grant");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert!(kept.is_file());

    // A second run reuses the grant.
    let (code, _, err) = finished(run(state, &["tabs"]).await).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(request(&mut requests).await, None, "no second request");

    // Revoked in Manage Approved Agents: the next run asks again.
    for grant in person.browser().grants(None).await.unwrap() {
        person
            .browser()
            .revoke_grant(None, &grant.grant)
            .await
            .unwrap();
    }
    let again = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("asks after a revoke");
    person.browser().answer_join(asked, false).await.unwrap();
    let (code, _, err) = finished(again).await;
    assert_eq!(code, 1);
    assert!(err.contains("the person denied the request"), "{err}");
    assert!(!kept.exists(), "the revoked grant is forgotten");
}

/// #924: looking up a command's syntax never reaches the service, so the
/// person sees no join request.
#[tokio::test]
async fn help_connects_to_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let listener = clast_browser_os::local::Listener::bind(state.join("browser.sock")).unwrap();
    // From the start: a Windows pipe forgets a client that left before.
    let connected = tokio::spawn(async move { listener.accept().await.map(drop) });
    for args in [
        &["snapshot", "--help"][..],
        &["open", "--help"],
        &["open", "-h"],
        &["click", "t1", "--help"],
        &["paste", "t1", "--help", "text"],
        &["--action", "a1", "navigate", "t1", "--help"],
        &["sessions", "end", "--help"],
        &["notes", "watch", "--help"],
        &["bridge", "--help"],
    ] {
        let (code, out, err) = finished(run(state, args).await).await;
        assert_eq!(code, 0, "{args:?}: {err}");
        assert!(out.starts_with("usage: clast-browser"), "{args:?}: {out}");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!connected.is_finished(), "a command connected");
}

/// A shell window: a connected host whose workspace takes agents, the
/// requests it sees, and the person's connection that answers them.
async fn open_window(
    socket: &Path,
    owner: &mut Client,
) -> ((HostCalls, HostSender), Subscription, Client) {
    let shell = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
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
    person.browser().set_joinable(Some("Shell")).await.unwrap();
    (host, requests, person)
}

#[tokio::test]
async fn a_grant_of_a_window_that_quit_is_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    service.set_auto_allow_join(false);
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();

    let (host, mut requests, mut person) = open_window(&socket, &mut owner).await;
    let first = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("the first run asks");
    person.browser().answer_join(asked, true).await.unwrap();
    assert_eq!(finished(first).await.0, 0);

    // The window quits while the service keeps running, and a new one
    // opens: the next run asks the new window instead of the old one.
    drop((host, requests, person));
    let (_host, mut requests, mut person) = open_window(&socket, &mut owner).await;
    let again = run(state, &["tabs"]).await;
    let asked = request(&mut requests).await.expect("asks the new window");
    person.browser().answer_join(asked, true).await.unwrap();
    let (code, _, err) = finished(again).await;
    assert_eq!(code, 0, "{err}");
}

/// #565: `claim CODE` turns a Copy for Agent code into a token for the
/// shared tab alone, with no prompt, and the code works once.
#[tokio::test]
async fn claim_prints_a_token_for_the_shared_tab_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (service, owner) = Service::new(FakeEngine, state.join("files"));
    service.set_auto_allow_join(false);
    std::fs::write(state.join("owner-token"), &owner).unwrap();
    let socket = state.join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    tokio::spawn(service.serve(listener));
    let mut owner = Client::connect(&socket, &owner).await.unwrap();
    let shell = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let caps = ["open", "snapshot"];
    let (mut calls, send) = Host::connect(&socket, &shell.host_token, "webkit", &caps)
        .await
        .unwrap();
    let mut events = Client::connect(&socket, &shell.host_token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    for tab in ["fixture-shared", "fixture-private"] {
        send.event(tab, HostEvent::Opened { opener: None })
            .await
            .unwrap();
        while !matches!(events.next().await.unwrap().unwrap(), Event::TabOpened { tab: id, .. } if id == tab)
        {
        }
    }
    let mut person = Client::connect(&socket, &shell.host_token).await.unwrap();
    let shared = Tab("fixture-shared".into());
    let sender = send.clone();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            assert!(matches!(call.call, HostOp::Snapshot { .. }), "{call:?}");
            let page = HostResult::Snapshot {
                held: None,
                content: "- document\n  - button \"Save\" [ref=e1]".into(),
                url: "http://fixture.test/a".into(),
            };
            sender.reply(call.id, 1, Ok(page)).await.unwrap();
        }
    });
    let snap = person.snapshot(&shared).await.unwrap();
    let (_, r#ref) = snap.content.text.split_once("[ref=").unwrap();
    let r#ref = r#ref.split(']').next().unwrap();
    let note = person
        .notes()
        .create_note(&shared, r#ref, snap.revision, "make it blue", false);
    note.await.unwrap();
    let share = person.browser().share_tab_with_notes(&shared).await;
    let code = share.unwrap().code;

    let (status, out, err) = finished(run(state, &["claim", &code]).await).await;
    assert_eq!(status, 0, "{err}");
    // The shell evaluates stdout: the notes go to stderr (#567).
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(err.contains("make it blue"), "{err}");
    let token = out
        .trim()
        .strip_prefix("export CLAST_BROWSER_TOKEN=")
        .expect("an export line")
        .to_owned();
    let mut tabs = command(state, &["tabs"]);
    tabs.env("CLAST_BROWSER_TOKEN", &token);
    let (status, out, err) = finished(tabs.spawn().unwrap()).await;
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("fixture-shared"), "{out}");
    assert!(!out.contains("fixture-private"), "{out}");

    let mut console = command(state, &["console", "--tab", &shared.0]);
    console.env("CLAST_BROWSER_TOKEN", &token);
    let (status, out, err) = finished(console.spawn().unwrap()).await;
    assert_eq!(status, 1, "{err}");
    assert!(out.is_empty() && err.contains("Forbidden"), "{out}\n{err}");

    // The code may also come on stdin, kept out of the process list.
    let private = Tab("fixture-private".into());
    let code_two = person.browser().share_tab(&private).await.unwrap().code;
    let mut piped = command(state, &["claim"]);
    piped.stdin(std::process::Stdio::piped());
    let mut child = piped.spawn().unwrap();
    use tokio::io::AsyncWriteExt as _;
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{code_two}\n").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let (status, out, err) = finished(child).await;
    assert_eq!(status, 0, "{err}");
    assert!(out.starts_with("export CLAST_BROWSER_TOKEN="), "{out}");

    let (status, _, err) = finished(run(state, &["claim", &code]).await).await;
    assert_eq!(status, 1);
    assert!(err.contains("InvalidCode"), "{err}");
}
