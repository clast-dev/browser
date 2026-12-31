//! What `Endpoint::ensure_service_with` says about a `clast-browser` it
//! cannot use (#530), and which file it takes for one (#722). Shell scripts
//! stand in for the binaries.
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
    script_named(dir, "clast-browser", body)
}

fn script_named(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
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

/// Stands in for a service without sessions, until a client stops it. Fails
/// when `stoppable` is not set and one tries.
async fn answer(socket: &Path, min: u32, max: u32, stoppable: bool) {
    answer_as("other", socket, min, max, stoppable).await;
}

/// [`answer`] as a service of `build`.
async fn answer_as(build: &str, socket: &Path, min: u32, max: u32, stoppable: bool) {
    let listener = Listener::bind(socket).unwrap();
    std::fs::write(socket.with_file_name("owner-token"), "owner").unwrap();
    let status = format!(
        "{{\"type\":\"status\",\"protocol_min\":{min},\"protocol_max\":{max},\"build\":\"{build}\",\"sessions\":[]}}\n"
    );
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        if line.contains("\"stop\"") {
            assert!(stoppable, "stopped a service it should keep");
            write.write_all(b"{\"type\":\"stopping\"}\n").await.unwrap();
            break;
        }
        write.write_all(status.as_bytes()).await.unwrap();
    }
    drop(listener);
    std::fs::remove_file(socket).unwrap();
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

/// One from between `serve` and `--version`.
#[tokio::test]
async fn a_binary_whose_usage_names_serve_is_started() {
    let dir = StateDir::new("cb530");
    let started = dir.path().join("started");
    let daemon = script(
        dir.path(),
        &format!(
            "[ \"$1\" = serve ] && exec touch '{}'; echo 'usage: clast-browser serve | open' >&2; exit 2",
            started.display()
        ),
    );
    let ours = clast_browser_protocol::PROTOCOL_VERSION;
    let endpoint = endpoint(dir.path());
    let service = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        answer(&endpoint.socket, ours, ours, false).await
    };
    tokio::select! {
        ensured = endpoint.ensure_service_with(&daemon) => assert_eq!(ensured.unwrap(), Ensured::Started),
        () = service => unreachable!(),
    }
}

/// #722: app bundlers add the target to a file's name.
#[tokio::test]
async fn a_renamed_binary_starts_as_clast_browser_does_or_is_refused() {
    let dir = StateDir::new("cb722");
    let refused = |body| {
        let daemon = script_named(dir.path(), "clast-browser-x86_64", body);
        let started = std::time::Instant::now();
        let dir = dir.path();
        async move {
            let message = refusal(dir, &daemon).await;
            assert!(started.elapsed() < Duration::from_secs(5), "{message}");
            assert!(message.contains("clast-browser-x86_64"), "{message}");
            names_the_fix(&message);
            message
        }
    };
    let message = refused("exit 1").await;
    assert!(message.contains("does not run here"), "{message}");
    let message = refused("echo 'true (GNU coreutils) 9.7'").await;
    assert!(message.contains("is not clast-browser"), "{message}");
    // `clast-browserd` under another name.
    let old = "echo 'unknown argument \"--version\"' >&2
        echo 'usage: clast-browser serve --socket PATH' >&2; exit 2";
    let message = refused(old).await;
    assert!(message.contains("is too old"), "{message}");
    assert!(!dir.path().join("service.log").exists());

    let started = dir.path().join("started");
    let body = format!(
        "[ \"$1\" = serve ] && touch '{}' || echo fc5040b-dirty",
        started.display()
    );
    let daemon = script_named(dir.path(), "clast-browser-x86_64", &body);
    let ours = clast_browser_protocol::PROTOCOL_VERSION;
    let endpoint = endpoint(dir.path());
    let service = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        answer(&endpoint.socket, ours, ours, false).await
    };
    tokio::select! {
        ensured = endpoint.ensure_service_with(&daemon) => assert_eq!(ensured.unwrap(), Ensured::Started),
        () = service => unreachable!(),
    }
}

/// #722: the npm package's `clast-browser` on `PATH` is a link to a script
/// beside the binary, and newer than it. That is no other build, not even
/// before the script gave a binary npm just unpacked its release time back.
#[tokio::test]
async fn a_script_beside_the_running_binary_does_not_replace_it() {
    let dir = StateDir::new("cb722");
    let binary = dir.path().join("clast-browser");
    std::fs::write(&binary, "the binary").unwrap();
    let file = std::fs::File::options().write(true).open(&binary).unwrap();
    let released = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    file.set_modified(released).unwrap();
    let running = clast_browser_sdk::exe_build(&binary).unwrap();
    let restore = format!(
        "touch -d 2023-11-14T22:13:20Z '{}'; echo 0.1.0",
        binary.display()
    );
    let launcher = script_named(dir.path(), "run.sh", &restore);
    file.set_modified(std::time::SystemTime::now()).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let daemon = bin.join("clast-browser");
    std::os::unix::fs::symlink(launcher, &daemon).unwrap();
    let ours = clast_browser_protocol::PROTOCOL_VERSION;
    let endpoint = endpoint(dir.path());
    let client = async {
        while !endpoint.socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for _ in 0..3 {
            let ensured = endpoint.ensure_service_with(&daemon).await;
            assert_eq!(ensured.unwrap(), Ensured::Running);
        }
        let build = clast_browser_sdk::exe_build(&binary).unwrap();
        assert_eq!(build, running, "the script ran");
    };
    tokio::select! {
        () = client => {}
        () = answer_as(&running, &endpoint.socket, ours, ours, false) => unreachable!(),
    }
}

/// #769: a service that is exiting closes a connection it took, with the
/// question read or not, or in the middle of its answer. The answer is the
/// next service's: here one that cannot serve this client, so that no guess
/// passes for it.
#[tokio::test]
async fn a_call_that_an_exiting_service_cuts_off_asks_the_next_one() {
    for said in [None, Some(""), Some("{\"type\":\"sta")] {
        let dir = StateDir::new("cb769");
        let endpoint = endpoint(dir.path());
        let exiting = Listener::bind(&endpoint.socket).unwrap();
        let service = async {
            let (mut stream, _) = exiting.accept().await.unwrap();
            if let Some(said) = said {
                let mut line = String::new();
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut line).await.unwrap();
                assert!(line.contains("status"), "{line}");
                stream.write_all(said.as_bytes()).await.unwrap();
            }
            drop((stream, exiting));
            std::fs::remove_file(&endpoint.socket).unwrap();
            answer(&endpoint.socket, 98, 99, false).await
        };
        let daemon = dir.path().join("clast-browser");
        let ensured = tokio::select! {
            ensured = endpoint.ensure_service_with(&daemon) => ensured,
            () = service => unreachable!(),
        };
        let Err(Error::Service(e)) = &ensured else {
            panic!("{said:?}, {ensured:?}");
        };
        assert_eq!(e.code, clast_browser_sdk::ErrorCode::ServiceOutdated);
    }
}

/// The script reports its start and this test answers in its place, as a
/// service of another protocol. It is stopped again, so that a matching
/// binary can start next.
#[tokio::test]
async fn a_started_service_of_another_protocol_is_named() {
    for (min, max, says) in [(1, 2, "install a current"), (98, 99, "update the client")] {
        let dir = StateDir::new("cb530");
        let started = dir.path().join("started");
        let daemon = script(
            dir.path(),
            &format!(
                "[ \"$1\" = --version ] && echo 0.1.0 || touch '{}'",
                started.to_str().unwrap()
            ),
        );
        let socket = dir.path().join("browser.sock");
        let service = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            answer(&socket, min, max, true).await
        };
        let (message, ()) = tokio::join!(refusal(dir.path(), &daemon), service);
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
    // As the npm package has it: the binary beside it tells the build.
    std::fs::write(dir.path().join("clast-browser"), "the binary").unwrap();
    let daemon = script_named(dir.path(), "run.sh", "exit 2");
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
        () = answer(&endpoint.socket, ours, ours, false) => unreachable!(),
    }
}

/// #841: these read as errors of the socket and named no file.
#[tokio::test]
async fn a_file_that_starting_cannot_write_is_named() {
    let dir = StateDir::new("cb841");
    let daemon = script(dir.path(), "echo 1.0.0");
    let endpoint = endpoint(dir.path());
    let refused = async |file: &str| match endpoint.ensure_service_with(&daemon).await {
        Err(e @ Error::File { .. }) => {
            let path = dir.path().join(file);
            let reason = std::fs::write(&path, "").unwrap_err();
            assert_eq!(e.to_string(), format!("{}: {reason}", path.display()));
        }
        other => panic!("expected Error::File, got {other:?}"),
    };
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
    };

    mode(dir.path(), 0o500);
    refused("start.lock").await;
    mode(dir.path(), 0o700);

    let log = dir.path().join("service.log");
    std::fs::write(&log, "").unwrap();
    mode(&log, 0o400);
    refused("service.log").await;
}

/// Another client is starting the service, so this one needs no binary.
#[tokio::test]
async fn a_client_without_a_binary_uses_the_service_another_one_starts() {
    let dir = StateDir::new("cb530");
    let ours = clast_browser_protocol::PROTOCOL_VERSION;
    let endpoint = endpoint(dir.path());
    let lock = std::fs::File::create(dir.path().join("start.lock")).unwrap();
    lock.try_lock().unwrap();
    let service = async {
        // Long enough for the client to find no service and wait.
        tokio::time::sleep(Duration::from_millis(300)).await;
        tokio::join!(answer(&endpoint.socket, ours, ours, false), async {
            drop(lock)
        });
    };
    let missing = dir.path().join("clast-browser");
    tokio::select! {
        ensured = endpoint.ensure_service_with(&missing) => assert_eq!(ensured.unwrap(), Ensured::Running),
        () = service => unreachable!(),
    }
}
