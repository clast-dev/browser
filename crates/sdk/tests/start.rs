//! What `Endpoint::ensure_service_with` says about a `clast-browser` it
//! cannot use (#530). Shell scripts stand in for the binaries.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clast_browser_os::local::Listener;
use clast_browser_sdk::{Endpoint, Ensured, Error};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[allow(dead_code)]
#[path = "../../../tests/support/service_state.rs"]
mod service_state;
use service_state::StateDir;

fn endpoint(state: &Path) -> Endpoint {
    Endpoint {
        socket: state.join("browser.sock"),
        token: None,
        host_token: None,
        state_dir: Some(state.to_owned()),
    }
}

fn script(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("clast-browser");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    // A process another test forks meanwhile can hold the file open for
    // writing until it runs its own program.
    let busy = std::io::ErrorKind::ExecutableFileBusy;
    let version = || std::process::Command::new(&path).arg("--version").output();
    while version().is_err_and(|e| e.kind() == busy) {
        std::thread::sleep(Duration::from_millis(10));
    }
    path
}

async fn refusal(state: &Path, daemon: &Path) -> String {
    match endpoint(state).ensure_service_with(daemon).await {
        Err(Error::Binary(message)) => message,
        other => panic!("expected Error::Binary, got {other:?}"),
    }
}

/// Stands in for a running service without sessions; never returns.
async fn answer_status(socket: &Path, min: u32, max: u32) {
    let listener = Listener::bind(socket).unwrap();
    let status = format!(
        "{{\"type\":\"status\",\"protocol_min\":{min},\"protocol_max\":{max},\"build\":\"other\",\"sessions\":[]}}\n"
    );
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        assert!(line.contains("status"), "only asked, never stopped: {line}");
        write.write_all(status.as_bytes()).await.unwrap();
    }
}

fn names_the_fix(message: &str) {
    for part in ["CLAST_BROWSERD", "ensure_service_with"] {
        assert!(message.contains(part), "{message}");
    }
}

#[tokio::test]
async fn a_missing_binary_is_named() {
    let dir = StateDir::new("cb530");
    let daemon = dir.path().join("clast-browser");
    let message = refusal(dir.path(), &daemon).await;
    assert!(message.contains(daemon.to_str().unwrap()), "{message}");
    names_the_fix(&message);

    let message = refusal(dir.path(), Path::new("clast-browser-of-nobody")).await;
    assert!(message.contains("on PATH"), "{message}");
    names_the_fix(&message);
}

/// Before `serve`, `clast-browser` answered any unknown verb with its usage.
#[tokio::test]
async fn a_binary_from_before_serve_is_too_old_and_never_started() {
    let dir = StateDir::new("cb530");
    let daemon = script(dir.path(), "echo 'usage: clast-browser CHANGE' >&2; exit 2");
    let message = refusal(dir.path(), &daemon).await;
    assert!(message.contains("is too old"), "{message}");
    assert!(message.contains(daemon.to_str().unwrap()), "{message}");
    names_the_fix(&message);
    assert!(!dir.path().join("service.log").exists());
}

#[tokio::test]
async fn a_binary_that_cannot_run_here_says_why() {
    let dir = StateDir::new("cb530");
    let daemon = script(
        dir.path(),
        "echo \"version 'GLIBC_2.39' not found\" >&2; exit 1",
    );
    let message = refusal(dir.path(), &daemon).await;
    assert!(message.contains("GLIBC_2.39"), "{message}");
    names_the_fix(&message);
}

/// The script reports its start and this test answers in its place, as a
/// service of another protocol.
#[tokio::test]
async fn a_started_service_of_another_protocol_is_named() {
    for (min, max, says) in [(1, 2, "install a current"), (98, 99, "update the client")] {
        let dir = StateDir::new("cb530");
        let started = dir.path().join("started");
        let daemon = script(
            dir.path(),
            &format!(
                "[ \"$1\" = --version ] || touch '{}'",
                started.to_str().unwrap()
            ),
        );
        let socket = dir.path().join("browser.sock");
        let service = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            answer_status(&socket, min, max).await
        };
        let message = tokio::select! {
            message = refusal(dir.path(), &daemon) => message,
            () = service => unreachable!(),
        };
        assert!(
            message.contains(&format!("protocol {min}-{max}")),
            "{message}"
        );
        assert!(message.contains(says), "{message}");
        assert!(message.contains("CLAST_BROWSERD"), "{message}");
    }
}

/// A service that can serve this client is not stopped for a binary that
/// could not take its place.
#[tokio::test]
async fn an_unusable_binary_leaves_the_running_service() {
    let dir = StateDir::new("cb530");
    let daemon = script(dir.path(), "exit 2");
    let ours = clast_browser_protocol::PROTOCOL_VERSION;
    let endpoint = endpoint(dir.path());
    let client = async {
        while !dir.path().join("browser.sock").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        endpoint.ensure_service_with(&daemon).await
    };
    tokio::select! {
        ensured = client => assert_eq!(ensured.unwrap(), Ensured::Running),
        () = answer_status(&endpoint.socket, ours, ours) => unreachable!(),
    }
}
