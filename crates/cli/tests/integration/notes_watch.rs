//! #951: `notes watch` wakes an agent in any harness: it prints a line per
//! open request revision, `--once` exits on the first, and it survives a
//! restart of the service.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use clast_browser_engine_fake::FakeEngine;
use clast_browser_os::local::{Listener, Stream};
use clast_browser_sdk::{Client, Tab, WorkspaceOptions, session_key};
use clast_browser_service::Service;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::task::{JoinHandle, JoinSet};

/// A service on its own runtime, so stopping it closes every connection,
/// as a daemon restart does.
struct Daemon {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Daemon {
    fn start(state: &Path) -> Self {
        let state = state.to_owned();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (ready, started) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let (service, owner) = Service::new(FakeEngine, state.join("files"));
                std::fs::write(state.join("owner-token"), &owner).unwrap();
                let socket = state.join("browser.sock");
                let _ = std::fs::remove_file(&socket);
                let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
                tokio::spawn(service.serve(listener));
                ready.send(()).unwrap();
                let _ = tokio::task::spawn_blocking(move || stopped.recv()).await;
            });
        });
        started.recv().unwrap();
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

async fn owner(state: &Path) -> Client {
    let token = std::fs::read_to_string(state.join("owner-token")).unwrap();
    Client::connect(state.join("browser.sock"), &token)
        .await
        .unwrap()
}

/// `notes watch` with `args`, stdout piped.
fn watch(
    state: &Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> (Child, Lines<BufReader<ChildStdout>>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(["notes", "watch"])
        .args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    (child, lines)
}

async fn line(lines: &mut Lines<BufReader<ChildStdout>>, within: Duration) -> String {
    tokio::time::timeout(within, lines.next_line())
        .await
        .expect("a line in time")
        .unwrap()
        .expect("watch still running")
}

/// Pins a note on the fake page's button and sends it; its id.
async fn send(person: &mut Client, tab: &Tab) -> String {
    let revision = person.tab_info(tab).await.unwrap().revision;
    let note = person
        .notes()
        .create_note(tab, "e1", revision, "make it blue", false)
        .await
        .unwrap();
    person.notes().send_notes().await.unwrap();
    note.note
}

fn state_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_owned();
    (dir, state)
}

#[tokio::test]
async fn watch_prints_the_open_notes_then_each_note_sent() {
    let (_dir, state) = state_dir();
    let _daemon = Daemon::start(&state);
    let grant = owner(&state).await.create_workspace().await.unwrap();
    let mut person = Client::connect(state.join("browser.sock"), &grant.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let before = send(&mut person, &tab).await;

    let (mut child, mut lines) = watch(&state, &[("CLAST_BROWSER_TOKEN", &grant.token)], &[]);
    // A note sent before the watch started is still waiting.
    let first = line(&mut lines, Duration::from_secs(10)).await;
    assert_eq!(first, format!("note\t{before}\t{}\topen\t2", tab.0));
    for _ in 0..3 {
        let note = send(&mut person, &tab).await;
        let got = line(&mut lines, Duration::from_secs(1)).await;
        assert_eq!(got, format!("note\t{note}\t{}\topen\t2", tab.0));
    }
    person
        .notes()
        .edit_note(&before, 2, "make it green")
        .await
        .unwrap();
    assert_eq!(
        line(&mut lines, Duration::from_secs(1)).await,
        format!("note\t{before}\t{}\topen\t3", tab.0)
    );

    // Saving unchanged text and acknowledging the request do not wake the watch.
    person
        .notes()
        .edit_note(&before, 3, "make it green")
        .await
        .unwrap();
    person
        .notes()
        .acknowledge_note_at(&before, 3)
        .await
        .unwrap();
    let next = send(&mut person, &tab).await;
    let got = line(&mut lines, Duration::from_secs(1)).await;
    assert_eq!(got, format!("note\t{next}\t{}\topen\t2", tab.0));
    assert!(child.try_wait().unwrap().is_none(), "it keeps running");
}

#[tokio::test]
async fn watch_reports_group_changes_as_refreshes() {
    let (_dir, state) = state_dir();
    let _daemon = Daemon::start(&state);
    let grant = owner(&state).await.create_workspace().await.unwrap();
    let mut person = Client::connect(state.join("browser.sock"), &grant.host_token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let ids = [send(&mut person, &tab).await, send(&mut person, &tab).await];
    let (_child, mut lines) = watch(
        &state,
        &[("CLAST_BROWSER_TOKEN", &grant.token)],
        &["--json"],
    );
    for id in &ids {
        let opened: serde_json::Value =
            serde_json::from_str(&line(&mut lines, Duration::from_secs(10)).await).unwrap();
        assert_eq!(opened["event"], "note_changed");
        assert_eq!(opened["note"], *id);
    }
    person.notes().link_notes(&ids).await.unwrap();
    let changed: serde_json::Value =
        serde_json::from_str(&line(&mut lines, Duration::from_secs(1)).await).unwrap();
    assert_eq!(
        changed,
        serde_json::json!({ "event": "note_group_changed", "tab": tab.0 })
    );
    let next = send(&mut person, &tab).await;
    let request: serde_json::Value =
        serde_json::from_str(&line(&mut lines, Duration::from_secs(1)).await).unwrap();
    assert_eq!(request["event"], "note_changed");
    assert_eq!(request["note"], next);
}

#[tokio::test]
async fn once_ignores_a_group_change_and_exits_on_a_request() {
    let (_dir, state) = state_dir();
    let _daemon = Daemon::start(&state);
    let grant = owner(&state).await.create_workspace().await.unwrap();
    let mut person = Client::connect(state.join("browser.sock"), &grant.host_token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let ids = [send(&mut person, &tab).await, send(&mut person, &tab).await];
    for id in &ids {
        person.notes().acknowledge_note_at(id, 2).await.unwrap();
    }

    let (mut child, mut lines) = watch(
        &state,
        &[("CLAST_BROWSER_TOKEN", &grant.token)],
        &["--once", "--json"],
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let linked = person.notes().link_notes(&ids).await.unwrap();
    assert!(
        linked
            .iter()
            .all(|note| note.group.as_ref() == Some(&ids[0]))
    );
    let output = tokio::time::timeout(Duration::from_millis(300), lines.next_line()).await;
    assert!(output.is_err(), "a link woke the watch: {output:?}");
    assert!(child.try_wait().unwrap().is_none());

    let note = send(&mut person, &tab).await;
    let request: serde_json::Value =
        serde_json::from_str(&line(&mut lines, Duration::from_secs(1)).await).unwrap();
    assert_eq!(request["event"], "note_changed");
    assert_eq!(request["note"], note);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn once_exits_on_the_first_note() {
    let (_dir, state) = state_dir();
    let _daemon = Daemon::start(&state);
    let grant = owner(&state).await.create_workspace().await.unwrap();
    let mut person = Client::connect(state.join("browser.sock"), &grant.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();

    let token = [("CLAST_BROWSER_TOKEN", grant.token.as_str())];
    let (mut child, mut lines) = watch(&state, &token, &["--once", "--json"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent = Instant::now();
    let note = send(&mut person, &tab).await;
    let got: serde_json::Value =
        serde_json::from_str(&line(&mut lines, Duration::from_secs(1)).await).unwrap();
    assert_eq!(
        got,
        serde_json::json!({
            "event": "note_changed", "note": note, "tab": tab.0, "status": "open",
            "request_revision": 2
        })
    );
    let status = tokio::time::timeout(Duration::from_secs(1), child.wait())
        .await
        .expect("exits after the note")
        .unwrap();
    assert!(status.success());
    assert!(sent.elapsed() < Duration::from_secs(1));

    // Another tab's note does not end a watch of this one.
    let other = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let (mut child, mut lines) = watch(&state, &token, &["--once", "--tab", &other.0]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    send(&mut person, &tab).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(child.try_wait().unwrap().is_none());
    let note = send(&mut person, &other).await;
    let got = line(&mut lines, Duration::from_secs(1)).await;
    assert_eq!(got, format!("note\t{note}\t{}\topen\t2", other.0));
    let status = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
    assert!(status.expect("exits").unwrap().success());
}

#[tokio::test]
async fn watch_finds_the_harness_session_again_after_a_restart() {
    let (_dir, state) = state_dir();
    let thread = [("T3CODE_THREAD_ID", "thread-951")];
    let key =
        session_key(|name| (name == "T3CODE_THREAD_ID").then(|| "thread-951".into())).unwrap();
    let daemon = Daemon::start(&state);
    let agent = owner(&state)
        .await
        .create_keyed_workspace(&key, WorkspaceOptions::default())
        .await
        .unwrap();
    let mut person = Client::connect(state.join("browser.sock"), &agent.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let before = send(&mut person, &tab).await;

    // No token: it resumes the harness session's workspace, as MCP does.
    let (mut child, mut lines) = watch(&state, &thread, &[]);
    let first = line(&mut lines, Duration::from_secs(10)).await;
    assert_eq!(first, format!("note\t{before}\t{}\topen\t2", tab.0));

    drop(person);
    drop(daemon);
    let _daemon = Daemon::start(&state);
    let missed = line(&mut lines, Duration::from_secs(10)).await;
    assert!(
        missed.starts_with("notes_missed\treconnected\t"),
        "{missed}"
    );
    assert!(missed.ends_with("read notes"), "{missed}");

    let agent = owner(&state)
        .await
        .create_keyed_workspace(&key, WorkspaceOptions::default())
        .await
        .unwrap();
    let mut person = Client::connect(state.join("browser.sock"), &agent.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let note = send(&mut person, &tab).await;
    let got = line(&mut lines, Duration::from_secs(1)).await;
    assert_eq!(got, format!("note\t{note}\t{}\topen\t2", tab.0));
    assert!(child.try_wait().unwrap().is_none());
}

/// A socket the watch can lose without losing its workspace or notes.
fn relay(socket: &Path, service: PathBuf) -> JoinHandle<()> {
    let relay = Listener::bind(socket).unwrap();
    tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            let (mut client, _) = relay.accept().await.unwrap();
            let mut daemon = Stream::connect(&service).await.unwrap();
            connections.spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut daemon).await;
            });
        }
    })
}

#[tokio::test]
async fn watch_reconnect_shows_only_the_new_request_revision_in_the_same_workspace() {
    let (_dir, state) = state_dir();
    let _daemon = Daemon::start(&state);
    let service = state.join("browser.sock");
    let grant = owner(&state).await.create_workspace().await.unwrap();
    let mut person = Client::connect(&service, &grant.token).await.unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let edited = send(&mut person, &tab).await;
    let unchanged = send(&mut person, &tab).await;

    let socket = state.join("relay.sock");
    let proxy = relay(&socket, service.clone());
    let (_child, mut lines) = watch(
        &state,
        &[
            ("CLAST_BROWSER_TOKEN", &grant.token),
            ("CLAST_BROWSER_SOCKET", socket.to_str().unwrap()),
        ],
        &[],
    );
    for note in [&edited, &unchanged] {
        assert_eq!(
            line(&mut lines, Duration::from_secs(10)).await,
            format!("note\t{note}\t{}\topen\t2", tab.0)
        );
    }

    proxy.abort();
    let _ = proxy.await;
    #[cfg(unix)]
    std::fs::remove_file(&socket).unwrap();
    person
        .notes()
        .edit_note(&edited, 2, "make it green")
        .await
        .unwrap();
    let proxy = relay(&socket, service);
    assert_eq!(
        line(&mut lines, Duration::from_secs(5)).await,
        format!("note\t{edited}\t{}\topen\t3", tab.0)
    );
    let missed = line(&mut lines, Duration::from_secs(1)).await;
    assert!(
        missed.starts_with("notes_missed\treconnected\t"),
        "{missed}"
    );
    let next = send(&mut person, &tab).await;
    assert_eq!(
        line(&mut lines, Duration::from_secs(1)).await,
        format!("note\t{next}\t{}\topen\t2", tab.0)
    );
    proxy.abort();
}

#[tokio::test]
async fn with_nothing_to_watch_it_says_how_to_get_a_workspace() {
    let (_dir, state) = state_dir();
    let _daemon = Daemon::start(&state);
    let (mut child, _lines) = watch(&state, &[], &[]);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let out = Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(["notes", "watch", "--bogus"])
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", &state)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "a bad option is a usage error");
}
