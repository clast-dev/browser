//! The shell starts `clast-browserd` when none answers, against a real daemon.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

use clast_browser_sdk::Endpoint;
use clast_browser_shell::launch::{LaunchError, Service, ensure_service};
use clast_browser_shell::{Action, Session, TabCommand};

#[path = "support/daemon.rs"]
mod daemon;

/// Set in the launcher child process: the state directory to start in.
const CHILD_STATE: &str = "CLAST_SHELL_TEST_LAUNCH_STATE";
const CHILD_DAEMON: &str = "CLAST_SHELL_TEST_LAUNCH_DAEMON";

/// Stops a daemon this test started but does not own as a child process.
struct Started(u32);

impl Drop for Started {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.0.to_string()).status();
    }
}

fn endpoint(state: &Path) -> Endpoint {
    Endpoint {
        socket: state.join("browser.sock"),
        state_dir: Some(state.into()),
        token: None,
        host_token: None,
    }
}

fn unused() -> Result<PathBuf, LaunchError> {
    panic!("a running service must not start another daemon")
}

/// Runs as a separate process from `a_started_service_outlives_the_shell`:
/// it starts the daemon, prints its pid and exits, as a quitting shell would.
#[tokio::test]
async fn launcher_child() {
    let (Some(state), Some(daemon)) = (
        std::env::var_os(CHILD_STATE),
        std::env::var_os(CHILD_DAEMON),
    ) else {
        return;
    };
    let service = ensure_service(&endpoint(Path::new(&state)), || Ok(daemon.into()))
        .await
        .unwrap();
    let Service::Started(pid) = service else {
        panic!("expected a started daemon, got {service:?}");
    };
    println!("browserd-pid={pid}");
}

#[tokio::test]
async fn a_started_service_outlives_the_shell() {
    let state = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "launcher_child", "--nocapture"])
        .env(CHILD_STATE, state.path())
        .env(CHILD_DAEMON, daemon::build_daemon())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A single-threaded libtest prints `test launcher_child ... ` before the
    // test runs, so the marker can follow it on the same line.
    let pid = stdout
        .split_once("browserd-pid=")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("the launcher prints the daemon's pid:\n{stdout}"))
        .parse()
        .unwrap();
    let _started = Started(pid);

    // The launcher has exited; its daemon serves a full shell session.
    let endpoint = endpoint(state.path());
    let session = Session::connect(&endpoint).await.unwrap();
    assert!(session.frame().tabs().is_empty());
    assert_eq!(
        ensure_service(&endpoint, unused).await.unwrap(),
        Service::Running
    );
}

/// The daemon looks for the app beside itself (#23).
#[test]
fn the_app_is_built_beside_the_daemon() {
    assert_eq!(
        daemon::build_daemon().with_file_name("clast-browser-shell"),
        Path::new(env!("CARGO_BIN_EXE_clast-browser-shell"))
    );
}

#[tokio::test]
async fn a_running_service_is_attached_not_started_again() {
    let (_daemon, endpoint) = daemon::start().await;
    assert_eq!(
        ensure_service(&endpoint, unused).await.unwrap(),
        Service::Running
    );
    // A session that provisions its own workspace acts for the person, so
    // it may take a tab over.
    let mut session = Session::connect(&endpoint).await.unwrap();
    session
        .act(Action::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let tab = session.frame().active().unwrap().tab.clone();
    session.act(Action::TakeControl(tab)).await.unwrap();
}

#[tokio::test]
async fn two_shells_starting_at_once_share_one_daemon() {
    let state = tempfile::tempdir().unwrap();
    let daemon = daemon::build_daemon();
    let endpoint = endpoint(state.path());
    let (first, second) = tokio::join!(
        ensure_service(&endpoint, || Ok(daemon.clone())),
        ensure_service(&endpoint, || Ok(daemon.clone())),
    );
    let started: Vec<_> = [first.unwrap(), second.unwrap()]
        .into_iter()
        .filter_map(|service| match service {
            Service::Started(pid) => Some(Started(pid)),
            Service::Running => None,
        })
        .collect();
    assert_eq!(started.len(), 1, "exactly one daemon keeps running");
    Session::connect(&endpoint).await.unwrap();
}

/// #518: a service that exits closes its socket first and holds its locks
/// until its browsers are closed.
#[tokio::test]
async fn a_shell_starting_during_a_shutdown_starts_a_service_after_it() {
    let state = tempfile::tempdir().unwrap();
    let locks = ["lock", "browser.sock.lock"].map(|name| {
        let file = std::fs::File::create(state.path().join(name)).unwrap();
        file.try_lock().unwrap();
        file
    });
    let endpoint = endpoint(state.path());
    let daemon = daemon::build_daemon();
    let exited = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        drop(locks);
    };
    let (service, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(ensure_service(&endpoint, || Ok(daemon)), exited)
    })
    .await
    .expect("the shell waits for a service nobody starts");
    let Service::Started(pid) = service.unwrap() else {
        panic!("expected a started daemon");
    };
    let _started = Started(pid);
    Session::connect(&endpoint).await.unwrap();
}

#[tokio::test]
async fn a_daemon_on_another_socket_fails_the_start_at_once() {
    let (_daemon, serving) = daemon::start().await;
    let other = tempfile::tempdir().unwrap();
    let endpoint = Endpoint {
        socket: other.path().join("browser.sock"),
        ..serving
    };
    let daemon = daemon::build_daemon();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        ensure_service(&endpoint, || Ok(daemon)),
    )
    .await
    .expect("a state directory held for another socket must not wait for this one")
    .unwrap_err();
    assert!(matches!(error, LaunchError::Exited { .. }), "{error}");
}

#[tokio::test]
async fn a_daemon_that_fails_to_start_reports_its_log() {
    let state = tempfile::tempdir().unwrap();
    let error = ensure_service(&endpoint(state.path()), || Ok("/usr/bin/false".into()))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, LaunchError::Exited { log, .. } if log == &state.path().join("browserd.log")),
        "{error}"
    );
}
