//! The native tests' desktop lock, on lock files of its own: these tests open
//! no window and never take the real lock.
//!
//! Nothing here fails because the machine pauses for some seconds: a test
//! waits for what a process tells it, and gives up only after [`PATIENCE`].
//! No test signals a process: each one ends by itself after [`LEFT_BEHIND`].
#![cfg(target_os = "macos")]

use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::thread::sleep;
use std::time::{Duration, Instant};

#[path = "../../../tests/support/window_lock.rs"]
#[allow(dead_code, reason = "the native tests take the real lock")]
mod window_lock;
use window_lock::acquire_at;

/// Set in a process that [`holder`] runs in: what it does there.
const ROLE: &str = "CLAST_WINDOW_LOCK_TEST_ROLE";
/// The directory with that process's lock file.
const DIR: &str = "CLAST_WINDOW_LOCK_TEST_DIR";
const PATIENCE: Duration = Duration::from_secs(120);
const LEFT_BEHIND: Duration = Duration::from_secs(300);
/// Longer than the lock's time to stop a test after its limit.
const STOPPED: Duration = Duration::from_secs(12);

/// A child of a stuck holder, which the limit ends, and that child's own
/// background process, which it leaves alone: a build's compiler cache
/// serves other checkouts too. This one waits for `stop`, then writes
/// `survived`.
const CHILD: &str = "(i=0; while [ ! -e stop ] && [ $i -lt 1500 ]; do sleep 0.2; i=$((i+1)); done
    [ -e stop ] && : > survived) > /dev/null 2>&1 &
    exec sleep 300";

fn start(role: &str, dir: &Path, stderr: impl Into<Stdio>) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "holder", "--nocapture"])
        .env(ROLE, role)
        .env(DIR, dir)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .unwrap()
}

/// What `wait` returns, which it does unless something is stuck.
fn within<T: Send + 'static>(wait: impl FnOnce() -> T + Send + 'static, what: &str) -> T {
    let (done, result) = channel();
    std::thread::spawn(move || done.send(wait()));
    result
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|_| panic!("{what}"))
}

/// Runs as a separate process from the tests below, which say what it does.
#[test]
fn holder() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let dir = std::env::var_os(DIR).unwrap();
    let (lock, app) = (Path::new(&dir).join("lock"), Path::new(&dir).join("app"));
    let _desktop;
    match role.as_str() {
        "stuck" => {
            _desktop = acquire_at(&lock, Duration::from_secs(10));
            window_lock::owns(&app);
            let mut child = Command::new("/bin/sh")
                .args(["-c", CHILD])
                .current_dir(&dir)
                .spawn()
                .unwrap();
            // As a daemon starts the app: in a group of its own, and soon
            // no child of anything this process started.
            let shell = Command::new("/bin/sh")
                .args(["-c", "\"$0\" --exact holder --nocapture &"])
                .arg(std::env::current_exe().unwrap())
                .env(ROLE, "app")
                .process_group(0)
                .status();
            assert!(shell.unwrap().success());
            while UnixStream::connect(&app).is_err() {
                sleep(Duration::from_millis(10));
            }
            println!("ready");
            // Stuck here: the limit ends the child with this process.
            child.wait().unwrap();
        }
        "app" => {
            let _listener = UnixListener::bind(&app).unwrap();
            sleep(LEFT_BEHIND);
        }
        // Stuck in the lock's own line to stderr, which is full.
        "full" => _desktop = acquire_at(&lock, Duration::from_secs(1)),
        "released" => {
            let limit = Duration::from_secs(1);
            let start = Instant::now();
            let desktop = acquire_at(&lock, limit);
            let mut child = Command::new("sleep").arg("300").spawn().unwrap();
            // As late as this process can still tell that it was in time.
            sleep((limit - Duration::from_millis(50)).saturating_sub(start.elapsed()));
            drop(desktop);
            if start.elapsed() < limit {
                println!("in time");
            }
            sleep(STOPPED);
            let runs = child.try_wait().unwrap().is_none();
            child.kill().unwrap();
            println!("the child runs: {runs}");
            return;
        }
        role => panic!("{role}"),
    }
    sleep(LEFT_BEHIND);
}

#[test]
fn a_stuck_holder_is_stopped_with_its_processes_and_a_waiting_one_gets_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let errors = dir.path().join("stderr");
    let mut holder = start("stuck", dir.path(), File::create(&errors).unwrap());
    // The holder's child and its app write here too: it ends with the last.
    let mut output = BufReader::new(holder.stdout.take().unwrap());
    let mut output = within(
        move || {
            let mut line = String::new();
            while output.read_line(&mut line).unwrap() > 0 && line != "ready\n" {
                line.clear();
            }
            assert_eq!(line, "ready\n", "the holder ended");
            output
        },
        "the holder never started its processes",
    );

    // This limit is shorter than the wait: it counts from getting the lock.
    let limit = Duration::from_secs(4);
    let path = dir.path().join("lock");
    let waited = within(
        move || {
            let start = Instant::now();
            let _desktop = acquire_at(&path, limit);
            start.elapsed()
        },
        "the stuck holder keeps the lock",
    );
    assert!(waited > limit, "waited only {waited:?}");

    assert_eq!(holder.wait().unwrap().code(), Some(1));
    let errors = std::fs::read_to_string(errors).unwrap();
    assert!(
        errors.contains("window_lock-") && errors.contains("kept the desktop for 10."),
        "{errors}"
    );
    assert!(errors.contains("over the limit of 10s"), "{errors}");
    within(
        move || output.read_to_end(&mut Vec::new()).unwrap(),
        "the holder's child or its app still runs",
    );
    File::create(dir.path().join("stop")).unwrap();
    let survived = dir.path().join("survived");
    within(
        move || {
            while !survived.exists() {
                sleep(Duration::from_millis(10));
            }
        },
        "a process that was not the holder's own was stopped with it",
    );
}

#[test]
fn a_holder_that_cannot_write_to_stderr_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut full, _unread) = UnixStream::pair().unwrap();
    full.set_nonblocking(true).unwrap();
    for bytes in [4096, 1] {
        while full.write(&vec![0; bytes]).is_ok() {}
    }
    full.set_nonblocking(false).unwrap();
    let mut holder = start("full", dir.path(), OwnedFd::from(full));
    let status = within(move || holder.wait().unwrap(), "the holder was not stopped");
    assert_eq!(status.code(), Some(1));
    File::open(dir.path().join("lock"))
        .unwrap()
        .try_lock()
        .expect("free");
}

/// Dropped right before the limit, the lock neither ends the process nor
/// signals its child.
#[test]
fn a_lock_released_in_time_is_not_stopped() {
    for _ in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let holder = start("released", dir.path(), Stdio::inherit());
        let output = within(
            move || holder.wait_with_output().unwrap(),
            "the holder is stuck",
        );
        let said = String::from_utf8_lossy(&output.stdout);
        // Too late, the limit may have stopped it, and rightly.
        if said.contains("in time") {
            assert!(said.contains("the child runs: true"), "{said}");
            assert!(output.status.success(), "{:?}", output.status);
            return;
        }
    }
    panic!("the holder never released its lock in time");
}

#[test]
fn a_lock_can_be_taken_again_and_no_child_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    for _ in 0..2 {
        let desktop = acquire_at(&path, Duration::from_secs(600));
        let mut child = Command::new("sleep").arg("300").spawn().unwrap();
        let other = File::open(&path).unwrap();
        assert!(other.try_lock().is_err(), "held");
        drop(desktop);
        // Not at once: a process another test starts right now shares the
        // lock's file until it runs its program.
        within(move || other.lock().unwrap(), "the child keeps the lock");
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
