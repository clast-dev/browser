//! #925: a client that finds no service starts `clast-browserd` itself, and
//! the started service outlives the client.
//!
//! Keeps its own process because concurrent forks can delay test socket closure.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_os::local::Listener;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::{Instant, sleep};

#[path = "../../../tests/support/build_daemon.rs"]
mod build;
#[path = "../../../tests/support/processes.rs"]
mod processes;
#[path = "../../../tests/support/service_state.rs"]
mod service_state;
use service_state::StateDir;

/// Exits on its own soon after the test stops using it.
const SETTINGS: &str = "[service]\nexit_idle_after = \"2s\"\n";

fn state_dir() -> StateDir {
    let dir = StateDir::new("cb925");
    std::fs::write(dir.path().join("settings.toml"), SETTINGS).unwrap();
    dir
}

fn cli(state: &Path, daemon: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"));
    cmd.args(args)
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env("CLAST_BROWSERD", daemon);
    cmd
}

async fn run(state: &Path, daemon: &Path, args: &[&str]) -> Output {
    cli(state, daemon, args).output().await.unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn answers(socket: &Path) -> bool {
    clast_browser_os::local::Stream::connect(socket)
        .await
        .is_ok()
}

async fn wait_for(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(25)).await;
    }
}

/// Waits for the service to exit for want of use. Reads its log until then:
/// a connection counts as use, so polling the socket can keep it up (#235).
async fn exits_unused(state: &Path) {
    wait_for("the idle service to exit", async || {
        std::fs::read_to_string(state.join("service.log"))
            .unwrap()
            .contains("no session or client, exiting")
    })
    .await;
    let socket = state.join("browser.sock");
    wait_for("the socket to close", async || !answers(&socket).await).await;
}

fn log(state: &Path) -> String {
    let log = std::fs::read_to_string(state.join("service.log")).unwrap_or_default();
    let service = clast_browser_sdk::exe_build(&build::build_daemon());
    format!("the daemon's file is build {service:?}; service.log:\n{log}")
}

/// The starts the clients logged, by how (`setsid`, `systemd user unit`).
fn starts(state: &Path, how: &str) -> usize {
    std::fs::read_to_string(state.join("service.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("clast-browser: started") && l.contains(how))
        .count()
}

/// On macOS a build removes the binary first, even when nothing changed.
#[test]
fn a_later_build_leaves_the_daemon_under_test_in_place() {
    assert_ne!(build::build_daemon().file_name().unwrap(), "clast-browserd");

    let dir = tempfile::tempdir().unwrap();
    let built = dir.path().join("clast-browserd");
    std::fs::write(&built, "first").unwrap();
    let kept = build::keep(&built).unwrap();
    std::fs::remove_file(&built).unwrap();
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "first");

    // Publishing a new build, and the same one again, leaves one link.
    std::fs::write(&built, "second").unwrap();
    for _ in 0..2 {
        assert_eq!(build::keep(&built).unwrap(), kept);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "second");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

#[tokio::test]
async fn a_cli_call_starts_the_service_over_a_stale_socket_and_it_exits_when_unused() {
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    let socket = state.join("browser.sock");
    // A dead daemon's socket file: present, with no listener.
    #[cfg(unix)]
    drop(Listener::bind(&socket).unwrap());
    #[cfg(windows)]
    std::fs::write(&socket, "").unwrap();
    // A process that another test starts right now can inherit the listener
    // and hold it until it exits.
    wait_for("the dead socket to close", async || !answers(&socket).await).await;
    assert!(socket.exists());

    let out = run(state, &daemon, &["sessions", "list"]).await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(answers(&socket).await, "the service keeps running");
    assert_eq!(starts(state, ""), 1, "{}", log(state));

    let out = run(state, &daemon, &["sessions", "list"]).await;
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        starts(state, ""),
        1,
        "the running service is reused: {}",
        log(state)
    );

    // No session and no client: it exits after `service.exit_idle_after`.
    exits_unused(state).await;
}

/// #928: with no `CLAST_BROWSERD`, the client starts its own binary as
/// `clast-browser serve`, so client and service are one build.
#[tokio::test]
async fn a_cli_call_starts_its_own_binary_as_the_service() {
    let dir = state_dir();
    let state = dir.path();
    let socket = state.join("browser.sock");
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_clast-browser"))
        .args(["sessions", "list"])
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(answers(&socket).await, "the service keeps running");
    let ours = format!("started {}", env!("CARGO_BIN_EXE_clast-browser"));
    assert_eq!(starts(state, &ours), 1);
    exits_unused(state).await;
}

/// The first thing a person elsewhere does may be the first use of the day.
#[tokio::test]
async fn a_bridge_starts_the_service_and_speaks_as_its_owner() {
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    let mut child = cli(state, &daemon, &["bridge"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"{\"type\":\"hello\",\"protocol\":3,\"token\":\"\"}\n")
        .await
        .unwrap();
    let mut said = String::new();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    tokio::time::timeout(Duration::from_secs(30), output.read_line(&mut said))
        .await
        .unwrap()
        .unwrap();
    assert!(said.contains("\"owner\""), "{said}{}", log(state));
    assert_eq!(starts(state, ""), 1, "{}", log(state));
    drop(input);
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
    assert!(status.unwrap().unwrap().success());
    exits_unused(state).await;
}

#[tokio::test]
async fn simultaneous_starts_give_one_service() {
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    let runs: Vec<_> = (0..4)
        .map(|_| cli(state, &daemon, &["sessions", "list"]).output())
        .collect();
    for out in futures_join(runs).await {
        assert!(out.status.success(), "{}", text(&out));
    }
    assert_eq!(
        starts(state, ""),
        1,
        "exactly one client started it: {}",
        log(state)
    );
    // Its sessions, or a client just gone, keep it up.
    processes::stop_services(state);
}

async fn futures_join<F: Future<Output = std::io::Result<Output>> + Send + 'static>(
    runs: Vec<F>,
) -> Vec<Output> {
    let tasks: Vec<_> = runs.into_iter().map(tokio::spawn).collect();
    let mut outs = Vec::new();
    for task in tasks {
        outs.push(task.await.unwrap().unwrap());
    }
    outs
}

/// A stand-in for an older service: answers `status` with `status`, and
/// `stop` with `stop` (then goes away), recording every message.
fn old_service(socket: &Path, status: Value, stop: Value) -> Arc<Mutex<Vec<Value>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = Listener::bind(socket).unwrap();
    let (log, socket) = (seen.clone(), socket.to_owned());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            log.lock().unwrap().push(message.clone());
            let (answer, stopping) = match message["type"].as_str() {
                Some("status") => (status.clone(), false),
                Some("stop") => (stop.clone(), stop["type"] == "stopping"),
                _ => (
                    json!({ "type": "rejected", "error": { "code": "bad_request", "message": "no" } }),
                    false,
                ),
            };
            let mut text = answer.to_string();
            text.push('\n');
            write.write_all(text.as_bytes()).await.unwrap();
            if stopping {
                drop(listener);
                let _ = std::fs::remove_file(&socket);
                return;
            }
        }
    });
    seen
}

/// Stands in for a service that is shutting down: it holds the locks a
/// service holds until it has exited.
fn hold_locks(state: &Path) -> [std::fs::File; 2] {
    ["lock", "browser.sock.lock"].map(|name| {
        let file = std::fs::File::create(state.join(name)).unwrap();
        file.try_lock().unwrap();
        file
    })
}

fn types(seen: &Mutex<Vec<Value>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|m| m["type"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn an_old_service_with_sessions_is_not_restarted_and_the_client_hears_why() {
    let daemon = PathBuf::from("/nonexistent/clast-browserd");
    let dir = state_dir();
    let state = dir.path();
    std::fs::write(state.join("owner-token"), "owner").unwrap();
    let seen = old_service(
        &state.join("browser.sock"),
        json!({ "type": "status", "protocol_min": 1, "protocol_max": 1, "build": "old", "sessions": ["w1", "w2"] }),
        json!({ "type": "stopping" }),
    );
    // `tabs` has no token, and would otherwise be told to set one.
    for verb in [&["sessions", "list"][..], &["tabs"]] {
        let out = run(state, &daemon, verb).await;
        assert!(!out.status.success(), "{}", text(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("ServiceOutdated") && err.contains("w1, w2"),
            "{err}"
        );
    }
    assert!(
        !types(&seen).contains(&"stop".to_owned()),
        "never asked to stop"
    );
}

#[tokio::test]
async fn an_old_service_without_sessions_is_replaced() {
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    std::fs::write(state.join("owner-token"), "old-owner\n").unwrap();
    let socket = state.join("browser.sock");
    let seen = old_service(
        &socket,
        json!({ "type": "status", "protocol_min": 1, "protocol_max": 1, "build": "old", "sessions": [] }),
        json!({ "type": "stopping" }),
    );
    let out = run(state, &daemon, &["sessions", "list"]).await;
    assert!(out.status.success(), "{}", text(&out));
    let stop = seen
        .lock()
        .unwrap()
        .iter()
        .find(|m| m["type"] == "stop")
        .cloned()
        .expect("asked the old service to stop");
    assert_eq!(stop["token"], "old-owner");
    assert_eq!(starts(state, ""), 1, "started its own: {}", log(state));
    exits_unused(state).await;
}

/// #530: a command without a token names the missing binary, not the token.
#[tokio::test]
async fn a_missing_daemon_is_named_without_a_token() {
    let dir = state_dir();
    let daemon = dir.path().join("clast-browser");
    let out = run(dir.path(), &daemon, &["tabs"]).await;
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(daemon.to_str().unwrap()), "{err}");
    assert!(err.contains("CLAST_BROWSERD"), "{err}");
}

/// #841: one that cannot write what starting the service needs names both.
#[cfg(unix)]
#[tokio::test]
async fn an_unwritable_state_directory_is_named_without_a_token() {
    use std::os::unix::fs::PermissionsExt;
    let dir = state_dir();
    let mode = |mode| std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(mode));
    mode(0o500).unwrap();
    let lock = dir.path().join("start.lock");
    let reason = std::fs::write(&lock, "").unwrap_err();
    let out = run(dir.path(), &dir.path().join("clast-browser"), &["tabs"]).await;
    mode(0o700).unwrap();
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    let named = format!("clast-browser: {}: {reason}", lock.display());
    assert_eq!(err.lines().next(), Some(&*named), "{err}");
    assert!(err.contains("CLAST_BROWSER_TOKEN"), "{err}");
}

/// #518: a service that exits closes its socket first and holds its locks
/// until its browsers are closed. A service started before that exits at once.
#[tokio::test]
async fn clients_that_call_during_an_idle_exit_start_one_service_after_it() {
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    let locks = hold_locks(state);
    let clients = tokio::spawn(futures_join(
        (0..2)
            .map(|_| cli(state, &daemon, &["sessions", "list"]).output())
            .collect(),
    ));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(starts(state, ""), 0, "started under the old service's lock");
    drop(locks);
    for out in clients.await.unwrap() {
        assert!(out.status.success(), "{}", text(&out));
    }
    assert_eq!(starts(state, ""), 1);
    exits_unused(state).await;
}

#[tokio::test]
async fn a_replaced_service_has_exited_before_the_new_one_starts() {
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    std::fs::write(state.join("owner-token"), "old-owner").unwrap();
    let locks = hold_locks(state);
    let seen = old_service(
        &state.join("browser.sock"),
        json!({ "type": "status", "protocol_min": 1, "protocol_max": 1, "build": "old", "sessions": [] }),
        json!({ "type": "stopping" }),
    );
    let client = tokio::spawn(cli(state, &daemon, &["sessions", "list"]).output());
    wait_for("the client to stop the old service", async || {
        types(&seen).contains(&"stop".to_owned())
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(starts(state, ""), 0, "started under the old service's lock");
    drop(locks);
    let out = client.await.unwrap().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(starts(state, ""), 1);
    exits_unused(state).await;
}

/// The agent that starts the service runs in a transient scope with
/// `KillMode=control-group`, as agents do on the VM. Ending the scope kills
/// every process in it; the service, a transient unit of its own, stays,
/// and so does another agent's session. Needs a user systemd.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_service_outlives_the_agent_scope_that_started_it() {
    let user_systemd = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !user_systemd {
        eprintln!("skipped: no user systemd here");
        return;
    }
    let daemon = build::build_daemon();
    let dir = state_dir();
    let state = dir.path();
    let socket = state.join("browser.sock");
    let scope = format!("clast-browser-test-agent-{}", std::process::id());
    let cli_bin = env!("CARGO_BIN_EXE_clast-browser");
    let mut agent = tokio::process::Command::new("systemd-run");
    agent
        .args(["--user", "--scope", "--quiet", "--unit", &scope])
        .args(["-p", "KillMode=control-group", "--", "sh", "-c"])
        .arg(format!("'{cli_bin}' sessions list && exec sleep 600"))
        .env_clear()
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env("CLAST_BROWSERD", &daemon)
        .kill_on_drop(true);
    for var in [
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "PATH",
        "HOME",
    ] {
        if let Some(value) = std::env::var_os(var) {
            agent.env(var, value);
        }
    }
    let mut agent = agent.spawn().unwrap();
    wait_for("the agent to start the service", async || {
        answers(&socket).await
    })
    .await;
    // The client logs the start once `systemd-run` returns, which can be
    // after the service already answers (#58).
    wait_for("the agent to log the start", async || starts(state, "") > 0).await;
    assert_eq!(
        starts(state, "systemd user unit"),
        1,
        "{:?}",
        std::fs::read_to_string(state.join("service.log"))
    );

    // Another agent's session on the same service.
    let out = run(state, &daemon, &["workspace"]).await;
    assert!(out.status.success(), "{}", text(&out));
    let stop = std::process::Command::new("systemctl")
        .args(["--user", "stop", &format!("{scope}.scope")])
        .status()
        .unwrap();
    assert!(stop.success());
    let _ = agent.wait().await;

    sleep(Duration::from_millis(500)).await;
    assert!(answers(&socket).await, "the service survived the agent");
    let out = run(state, &daemon, &["sessions", "list"]).await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("w1"),
        "the other agent's session is still there: {}",
        text(&out)
    );
    // Its sessions, or a client just gone, keep it up.
    processes::stop_services(state);
}
