//! #933: a service manager holds the socket and starts the service on the
//! first connection. The service serves the socket it is handed and never
//! unlinks it; `install-service` writes the units that do this, and
//! `uninstall-service` removes them.
#![cfg(unix)]

use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::{Instant, sleep};

#[path = "../../../tests/support/build_daemon.rs"]
mod build;
#[path = "../../../tests/support/service_state.rs"]
mod service_state;
use service_state::StateDir;

const CLI: &str = env!("CARGO_BIN_EXE_clast-browser");

/// Exits soon after the test stops using it.
const SETTINGS: &str = "[service]\nexit_idle_after = \"2s\"\n";

fn state_dir() -> StateDir {
    let dir = StateDir::new("cb933");
    std::fs::write(dir.path().join("settings.toml"), SETTINGS).unwrap();
    dir
}

/// One request on a connection, and its answer.
async fn ask(stream: std::os::unix::net::UnixStream, message: Value) -> Value {
    stream.set_nonblocking(true).unwrap();
    let (read, mut write) = tokio::net::UnixStream::from_std(stream)
        .unwrap()
        .into_split();
    write
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    let mut reader = BufReader::new(read);
    tokio::time::timeout(Duration::from_secs(20), reader.read_line(&mut line))
        .await
        .expect("the service answered")
        .unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
}

fn connect(socket: &Path) -> std::os::unix::net::UnixStream {
    std::os::unix::net::UnixStream::connect(socket).unwrap()
}

/// Starts `clast-browser serve` as systemd does: the socket as descriptor
/// 3, `LISTEN_PID` its pid and `LISTEN_FDS=1`.
///
/// The shell moves the socket there, not a `pre_exec`: with one, `spawn` on
/// macOS can wait until a process that another test started at the same moment
/// ends. Meanwhile the service closes a connection that has sent nothing, which
/// is the likely cause of #669.
fn activate(listener: &UnixListener, socket: &Path, state: &Path) -> tokio::process::Child {
    tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(
            r#"exec 3<&0 </dev/null
export LISTEN_PID=$$ LISTEN_FDS=1
exec "$0" serve --socket "$1" --state-dir "$2""#,
        )
        .arg(CLI)
        .arg(socket)
        .arg(state)
        .env_clear()
        .stdin(OwnedFd::from(listener.try_clone().unwrap()))
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn exits(child: &mut tokio::process::Child) -> std::process::ExitStatus {
    tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("the service exited")
        .unwrap()
}

#[tokio::test]
async fn the_service_serves_the_socket_it_is_handed_and_leaves_it_for_the_next_start() {
    let dir = state_dir();
    let state = dir.path();
    let socket = state.join("browser.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    // The first connection arrives before the service runs, as with launchd
    // or systemd starting it on that connection.
    let early = connect(&socket);
    let mut first = activate(&listener, &socket, state);
    let status = ask(early, json!({ "type": "status" })).await;
    assert_eq!(status["type"], "status", "{status}");
    let token = std::fs::read_to_string(state.join("owner-token")).unwrap();
    #[cfg(target_os = "macos")]
    {
        let client = clast_browser_sdk::Client::connect(&socket, token.trim())
            .await
            .unwrap();
        assert_eq!(
            client.peer_pid(),
            first.id(),
            "measure the daemon, not the listener's owner"
        );
    }

    // Unused, it exits; the socket stays, still accepting connections.
    assert!(exits(&mut first).await.success());
    assert!(socket.exists(), "the service left the manager's socket");
    let waiting = connect(&socket);

    // The next start serves it again, with a new owner token.
    let mut second = activate(&listener, &socket, state);
    let status = ask(waiting, json!({ "type": "status" })).await;
    assert_eq!(status["type"], "status", "{status}");
    assert_ne!(
        std::fs::read_to_string(state.join("owner-token")).unwrap(),
        token
    );
    assert!(exits(&mut second).await.success());
    assert!(socket.exists());
}

/// The CLI as a person runs it, with this test's state dir and `HOME`.
fn cli(state: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    cli_with(state, home, CLI.as_ref(), args)
}

/// [`cli`] with `daemon` as the service it would start.
fn cli_with(state: &Path, home: &Path, daemon: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(CLI)
        .args(args)
        .env_clear()
        .env("CLAST_BROWSERD", daemon)
        .env("CLAST_BROWSER_STATE_DIR", state)
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(
            ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
                .into_iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .output()
        .unwrap()
}

fn text(out: &std::process::Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Whether a `clast-browser serve` for `state` runs.
fn serving(state: &Path) -> bool {
    std::process::Command::new("pgrep")
        .args(["-f", "--"])
        .arg(format!("--state-dir {}", state.display()))
        .output()
        .is_ok_and(|o| o.status.success())
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// A service manager this test can use: launchd on macOS, a user systemd
/// on Linux. The Linux units go to the real `~/.config/systemd/user`, which
/// is the one the user manager reads.
fn manager_home(dir: &Path) -> Option<std::path::PathBuf> {
    if cfg!(target_os = "macos") {
        return Some(dir.to_owned());
    }
    let user_systemd = std::process::Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .output()
        .is_ok_and(|o| !o.stdout.is_empty());
    user_systemd.then(|| std::env::var_os("HOME").map(Into::into))?
}

/// Uninstalls when the test ends, also when it fails midway.
struct Uninstall<'a>(&'a Path, &'a Path);

impl Drop for Uninstall<'_> {
    fn drop(&mut self) {
        let _ = cli(self.0, self.1, &["uninstall-service"]);
    }
}

#[tokio::test]
async fn installed_units_start_the_service_on_the_first_connection() {
    let dir = state_dir();
    let state = dir.path();
    let socket = state.join("browser.sock");
    let home_dir = tempfile::tempdir().unwrap();
    let Some(home) = manager_home(home_dir.path()) else {
        eprintln!("skipped: no user systemd here");
        return;
    };

    let _uninstall = Uninstall(state, &home);
    // A copy, so the test can update it in place.
    let installed = home_dir.path().join("clast-browser");
    let replace_installed = || {
        let partial = home_dir.path().join("clast-browser.new");
        std::fs::copy(CLI, &partial).unwrap();
        // A copy may keep the source's time; the build id needs a new one.
        std::fs::File::options()
            .write(true)
            .open(&partial)
            .unwrap()
            .set_modified(std::time::SystemTime::now())
            .unwrap();
        std::fs::rename(&partial, &installed).unwrap();
    };
    replace_installed();
    let out = cli_with(state, &home, &installed, &["install-service"]);
    assert!(out.status.success(), "{}", text(&out));
    let files: Vec<_> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(std::path::PathBuf::from)
        .collect();
    assert!(
        !files.is_empty() && files.iter().all(|f| f.exists()),
        "{files:?}"
    );

    // Installing checked that a connection starts it; unused, it exits and
    // the manager keeps the socket.
    wait_for("the unused service to exit", || !serving(state)).await;
    assert!(socket.exists());

    // The next service stays while the test compares its owner token, also
    // when a busy machine takes longer than 2 s between two commands.
    let settings = state.join("settings.toml");
    std::fs::write(&settings, SETTINGS.replace("2s", "10m")).unwrap();

    // A command connects, and the manager, not the client, starts it.
    let out = cli(state, &home, &["sessions", "list"]);
    assert!(out.status.success(), "{}", text(&out));
    let log = std::fs::read_to_string(state.join("service.log")).unwrap_or_default();
    assert!(
        !log.contains("clast-browser: started"),
        "no client started it: {log}"
    );

    // A client that would start another binary uses the installed one:
    // only that one ever comes back from the manager.
    let other = build::build_daemon();
    let owner_token = || std::fs::read_to_string(state.join("owner-token")).unwrap();
    let mut tokens = Vec::new();
    for _ in 0..2 {
        let out = cli_with(state, &home, &other, &["sessions", "list"]);
        assert!(out.status.success(), "{}", text(&out));
        tokens.push(owner_token());
    }
    assert_eq!(tokens[0], tokens[1], "the installed service was kept");
    let token = owner_token();

    // The installed binary updated in place: a client stops the unused old
    // build, the manager starts the new one, and the client uses it.
    std::fs::write(&settings, SETTINGS).unwrap();
    replace_installed();
    let out = cli(state, &home, &["sessions", "list"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_ne!(owner_token(), token, "a new service answered");
    let log = std::fs::read_to_string(state.join("service.log")).unwrap_or_default();
    assert!(!log.contains("clast-browser: started"), "{log}");

    // A session keeps it: the service itself refuses the stop.
    let out = cli(state, &home, &["workspace", "--engine", "chromium"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = cli(state, &home, &["uninstall-service"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("w1"),
        "{}",
        text(&out)
    );
    assert!(files.iter().all(|f| f.exists()), "the units stay");
    let out = cli(state, &home, &["sessions", "end", "w1"]);
    assert!(out.status.success(), "{}", text(&out));

    // The session ends after 10 s, then the service exits idle. Uninstall
    // wakes a new one, with a new owner token, and stops that.
    let deadline = Instant::now() + Duration::from_secs(40);
    while serving(state) {
        assert!(Instant::now() < deadline, "the service did not exit");
        sleep(Duration::from_millis(250)).await;
    }
    let out = cli(state, &home, &["uninstall-service"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(files.iter().all(|f| !f.exists()), "{}", text(&out));
    wait_for("the service to stop", || !serving(state)).await;
    assert!(
        std::os::unix::net::UnixStream::connect(&socket).is_err(),
        "nothing listens after uninstall"
    );
    assert!(state.join("settings.toml").exists(), "the state dir stays");

    let out = cli(state, &home, &["uninstall-service"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(out.stdout.is_empty(), "nothing left to remove");

    // A service that can no longer start answers no stop, and the manager
    // starts it again and again for the waiting connection. Uninstall still
    // removes the units, also when each start takes a while to fail.
    let slow = home_dir.path().join("slow/clast-browser");
    std::fs::create_dir(slow.parent().unwrap()).unwrap();
    std::fs::write(
        &slow,
        format!("#!/bin/sh\nsleep 0.3\nexec '{CLI}' \"$@\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = cli_with(state, &home, &slow, &["install-service"]);
    assert!(out.status.success(), "{}", text(&out));
    wait_for("the unused service to exit", || !serving(state)).await;
    std::fs::write(state.join("settings.toml"), "[service]\nbogus = 1\n").unwrap();
    let out = cli(state, &home, &["uninstall-service"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(files.iter().all(|f| !f.exists()), "{}", text(&out));
    assert_no_units_listed(&files);
}

/// On Linux, no unit of `files` stays listed, failed or not.
fn assert_no_units_listed(files: &[std::path::PathBuf]) {
    if !cfg!(target_os = "linux") {
        return;
    }
    for file in files {
        let unit = file.file_name().unwrap().to_string_lossy();
        let out = std::process::Command::new("systemctl")
            .args(["--user", "list-units", "--all", "--no-legend", &unit])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "{unit} is still listed: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// #841: these read as errors of the socket and named no file.
#[tokio::test]
async fn a_file_that_an_install_or_uninstall_cannot_write_is_named() {
    let dir = state_dir();
    let state = dir.path();
    let home = tempfile::tempdir().unwrap();
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // What the command says after its name, once it failed.
    let refusal = |command: &str| {
        let out = cli(state, home.path(), &[command]);
        assert!(!out.status.success(), "{}", text(&out));
        let said = String::from_utf8(out.stderr).unwrap();
        let last = said.lines().last().unwrap_or_default();
        last.strip_prefix("clast-browser: ").unwrap().to_owned()
    };

    mode(state, 0o500);
    let lock = state.join("start.lock");
    let reason = std::fs::write(&lock, "").unwrap_err();
    let said = refusal("install-service");
    mode(state, 0o700);
    assert_eq!(said, format!("{}: {reason}", lock.display()));

    let units = home.path().join(if cfg!(target_os = "macos") {
        "Library/LaunchAgents"
    } else {
        ".config/systemd/user"
    });
    std::fs::create_dir_all(&units).unwrap();
    mode(&units, 0o500);
    let said = refusal("install-service");
    let unit = Path::new(said.strip_suffix(&format!(": {reason}")).expect(&said));
    assert_eq!(unit.parent(), Some(&*units), "{said}");

    // Installed, as far as uninstalling can tell. In a folder that cannot be
    // searched it is not taken for missing.
    mode(&units, 0o700);
    std::fs::write(unit, "").unwrap();
    mode(&units, 0o400);
    assert_eq!(refusal("uninstall-service"), said);
    // Uninstalling asks the service manager to stop it first.
    if manager_home(home.path()).is_some() {
        mode(&units, 0o500);
        assert_eq!(refusal("uninstall-service"), said);
    }
    mode(&units, 0o700);
}

#[tokio::test]
async fn a_failed_install_leaves_no_units_and_clients_start_the_service() {
    let dir = state_dir();
    let state = dir.path();
    let home_dir = tempfile::tempdir().unwrap();
    let Some(home) = manager_home(home_dir.path()) else {
        eprintln!("skipped: no user systemd here");
        return;
    };
    // A file that cannot run.
    let broken = home_dir.path().join("clast-browser");
    std::fs::write(&broken, "not a program").unwrap();
    let out = cli_with(state, &home, &broken, &["install-service"]);
    assert!(!out.status.success(), "{}", text(&out));
    let out = cli(state, &home, &["uninstall-service"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(out.stdout.is_empty(), "the failed install left no units");

    // The clients' own start works again.
    let out = cli(state, &home, &["sessions", "list"]);
    assert!(out.status.success(), "{}", text(&out));
    let log = std::fs::read_to_string(state.join("service.log")).unwrap_or_default();
    assert!(log.contains("clast-browser: started"), "{log}");
    let _ = std::process::Command::new("pkill")
        .args(["-TERM", "-f", "--"])
        .arg(format!("--state-dir {}", state.display()))
        .status();
}

fn put_program(path: &Path, body: &str) {
    let partial = path.with_extension("new");
    std::fs::write(&partial, body).unwrap();
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&partial, path).unwrap();
}

/// #1253: systemd started such a service about three times a second, for days.
#[tokio::test]
async fn an_installed_service_that_cannot_start_is_named_and_not_started_without_end() {
    let dir = state_dir();
    let state = dir.path();
    let socket = state.join("browser.sock");
    let home_dir = tempfile::tempdir().unwrap();
    let Some(home) = manager_home(home_dir.path()) else {
        eprintln!("skipped: no user systemd here");
        return;
    };
    let _uninstall = Uninstall(state, &home);
    let program = home_dir.path().join("clast-browser");
    let works = format!("#!/bin/sh\nexec '{CLI}' \"$@\"\n");
    put_program(&program, &works);
    let out = cli_with(state, &home, &program, &["install-service"]);
    assert!(out.status.success(), "{}", text(&out));
    wait_for("the unused service to exit", || !serving(state)).await;

    // As the npm package's script does when its binary is gone.
    let starts = home_dir.path().join("starts");
    let gone = home_dir.path().join("gone/clast-browser");
    put_program(
        &program,
        &format!(
            "#!/bin/sh\necho >> '{}'\nexec '{}' \"$@\"\n",
            starts.display(),
            gone.display()
        ),
    );
    if cfg!(target_os = "linux") {
        // systemd drops the connection once the service ended. One from
        // before it noticed that the last service exited starts none.
        while !starts.exists() {
            let mut waiting = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let mut byte = [0; 1];
            let ended = tokio::io::AsyncReadExt::read(&mut waiting, &mut byte);
            let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
            assert!(matches!(ended, Ok(Ok(0) | Err(_))), "{ended:?}");
        }
        sleep(Duration::from_secs(2)).await;
        assert_eq!(std::fs::read_to_string(&starts).unwrap(), "\n");
    }
    let names_the_program = |why: &str| {
        let out = cli(state, &home, &["sessions", "list"]);
        assert!(!out.status.success(), "{}", text(&out));
        let said = String::from_utf8_lossy(&out.stderr);
        for part in [program.to_str().unwrap(), why, "install-service"] {
            assert!(said.contains(part), "{part}: {}", text(&out));
        }
    };
    names_the_program("does not run here");
    std::fs::remove_file(&program).unwrap();
    names_the_program("is missing");

    // Once it is back, a connection is enough. launchd sometimes never starts
    // a program again that was missing (#1255).
    if cfg!(target_os = "linux") {
        put_program(&program, &works);
        let status = ask(connect(&socket), json!({ "type": "status" })).await;
        assert_eq!(status["type"], "status", "{status}");
    }
}

/// systemd drops a connection that waits when the service ends (#1253).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_client_that_connects_while_an_installed_service_ends_gets_the_next_one() {
    let dir = state_dir();
    let state = dir.path();
    std::fs::write(
        state.join("settings.toml"),
        SETTINGS.replace("\"2s\"", "\"10m\""),
    )
    .unwrap();
    let home_dir = tempfile::tempdir().unwrap();
    let Some(home) = manager_home(home_dir.path()) else {
        eprintln!("skipped: no user systemd here");
        return;
    };
    let _uninstall = Uninstall(state, &home);
    let out = cli(state, &home, &["install-service"]);
    assert!(out.status.success(), "{}", text(&out));
    let token = || std::fs::read_to_string(state.join("owner-token")).unwrap();
    let first = token();
    let signal = |signal: &str| {
        let sent = std::process::Command::new("pkill")
            .args([signal, "-f", "--"])
            .arg(format!("--state-dir {}", state.display()))
            .status();
        assert!(sent.unwrap().success());
    };

    // Stopped, it accepts nothing more: the client waits in the queue, where
    // its connection has the socket's path too.
    let open = || {
        let sockets = std::fs::read_to_string("/proc/net/unix").unwrap();
        let path = state.join("browser.sock");
        let ours = |line: &&str| line.ends_with(path.to_str().unwrap());
        sockets.lines().filter(ours).count()
    };
    wait_for("only the listener", || open() == 1).await;
    signal("-STOP");
    std::thread::scope(|threads| {
        let client = threads.spawn(|| cli(state, &home, &["sessions", "list"]));
        let deadline = Instant::now() + Duration::from_secs(20);
        while open() < 2 {
            assert!(Instant::now() < deadline, "the client did not connect");
            std::thread::sleep(Duration::from_millis(10));
        }
        signal("-KILL");
        let out = client.join().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    });
    assert_ne!(token(), first, "a new service answered");
}
