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
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::thread::sleep;
use std::time::Duration;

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
/// The limit of a lock here. Where its order matters, it comes when a file
/// appears instead ([`appears`]).
const LIMIT: Duration = Duration::from_secs(1);

/// A child of a stuck holder, which the limit ends, and that child's own
/// background process, which it leaves alone: a build's compiler cache
/// serves other checkouts too. This one writes `started`, waits for `stop`,
/// then writes `survived`.
const CHILD: &str =
    "(: > started; i=0; while [ ! -e stop ] && [ $i -lt 1500 ]; do sleep 0.2; i=$((i+1)); done
    [ -e stop ] && : > survived) > /dev/null 2>&1 &
    exec sleep 300";

fn holder_command(role: &str, dir: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "holder", "--nocapture"])
        .env(ROLE, role)
        .env(DIR, dir)
        .stdout(Stdio::piped());
    command
}

/// Runs a holder to its end.
fn run(mut holder: Command) -> (Option<i32>, String) {
    let output = within(move || holder.output().unwrap(), "the holder is stuck");
    let said = [output.stdout, output.stderr].concat();
    (output.status.code(), String::from_utf8(said).unwrap())
}

fn appears(path: &Path) {
    while !path.exists() {
        sleep(Duration::from_millis(10));
    }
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
    let limit = Path::new(&dir).join("limit");
    let at_limit = limit.clone();
    let at_limit = move |_| appears(&at_limit);
    let _desktop;
    match role.as_str() {
        "stuck" => {
            _desktop = acquire_at(&lock, LIMIT, at_limit);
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
            appears(&Path::new(&dir).join("started"));
            println!("ready");
            // Stuck here: the limit ends the child with this process.
            child.wait().unwrap();
        }
        "app" => {
            let _listener = UnixListener::bind(&app).unwrap();
            sleep(LEFT_BEHIND);
        }
        // Stuck in the lock's own line to stderr, which is full.
        "full" => _desktop = acquire_at(&lock, LIMIT, sleep),
        "released" => {
            let (watched, watch) = channel::<()>();
            let desktop = acquire_at(&lock, LIMIT, move |left| {
                let _watched = &watched;
                at_limit(left);
            });
            let mut child = Command::new("sleep").arg("300").spawn().unwrap();
            drop(desktop);
            File::create(limit).unwrap();
            // Fails once the limit has come for each of the lock's threads
            // and they have ended.
            watch.recv().unwrap_err();
            let runs = child.try_wait().unwrap().is_none();
            child.kill().unwrap();
            assert!(runs, "the child was stopped");
            return;
        }
        "freed" | "exits" => {
            let desktop = acquire_at(&lock, LIMIT, at_limit);
            let mut child = Command::new("sleep").arg("300").spawn().unwrap();
            File::create(limit).unwrap();
            // Until the limit ends the child. The lock may reap it first.
            let _ = child.wait();
            if role == "exits" {
                // As AppKit ends an app: nothing is dropped.
                std::process::exit(0);
            }
            drop(desktop);
            println!("passed");
            return;
        }
        "replaces" => {
            _desktop = acquire_at(&lock, LIMIT, at_limit);
            let mut child = Command::new("sleep").arg("300").spawn().unwrap();
            // Brings the limit, and keeps the cleanup busy until `SIGKILL`.
            let mut stubborn = Command::new("/bin/sh")
                .args(["-c", "trap '' TERM; : > limit; exec sleep 300"])
                .current_dir(&dir)
                .spawn()
                .unwrap();
            let _ = child.wait();
            let mut replacement = Command::new("sleep").arg("300").spawn().unwrap();
            println!("replaced");
            let _ = (replacement.wait(), stubborn.wait());
        }
        "exits in time" => {
            _desktop = acquire_at(&lock, LIMIT, at_limit);
            std::process::exit(0);
        }
        "threadless" => {
            let path = lock.clone();
            std::panic::set_hook(Box::new(move |_| {
                let free = File::create(&path).unwrap().try_lock().is_ok();
                println!("panicked, lock free: {free}");
            }));
            _desktop = acquire_at(&lock, LIMIT, sleep);
        }
        role => panic!("{role}"),
    }
    sleep(LEFT_BEHIND);
}

#[test]
fn a_stuck_holder_is_stopped_with_its_processes_and_a_waiting_one_gets_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let errors = dir.path().join("stderr");
    let mut holder = holder_command("stuck", dir.path())
        .stderr(File::create(&errors).unwrap())
        .spawn()
        .unwrap();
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

    // The next holder's limit starts to count only with the lock, so after
    // the stuck one's message.
    let (path, log) = (dir.path().join("lock"), errors);
    let (counts, counted) = channel();
    std::thread::spawn(move || {
        let _desktop = acquire_at(&path, LIMIT, move |_| {
            let _ = counts.send(std::fs::read_to_string(&log).unwrap());
            sleep(LEFT_BEHIND);
        });
    });
    File::create(dir.path().join("limit")).unwrap();
    let errors = within(
        move || counted.recv().unwrap(),
        "the stuck holder keeps the lock",
    );
    assert_eq!(holder.wait().unwrap().code(), Some(1));
    for part in [
        "window_lock-",
        "kept the desktop for ",
        "over the limit of 1s",
    ] {
        assert!(errors.contains(part), "{errors}");
    }
    within(
        move || output.read_to_end(&mut Vec::new()).unwrap(),
        "the holder's child or its app still runs",
    );
    File::create(dir.path().join("stop")).unwrap();
    let survived = dir.path().join("survived");
    within(
        move || appears(&survived),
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
    let mut holder = holder_command("full", dir.path())
        .stderr(OwnedFd::from(full))
        .spawn()
        .unwrap();
    let status = within(move || holder.wait().unwrap(), "the holder was not stopped");
    assert_eq!(status.code(), Some(1));
    File::open(dir.path().join("lock"))
        .unwrap()
        .try_lock()
        .expect("free");
}

/// The limit comes right after the drop: the lock neither ends the process nor
/// signals its child.
#[test]
fn a_lock_released_before_the_limit_is_not_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (status, said) = run(holder_command("released", dir.path()));
    assert_eq!(status, Some(0), "{said}");
}

/// The drop comes right after the limit, which freed the holder by ending the
/// child it waited for.
#[test]
fn a_holder_that_the_limit_frees_still_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (status, said) = run(holder_command("freed", dir.path()));
    assert_eq!(status, Some(1), "{said}");
    assert!(!said.contains("passed"), "{said}");
}

/// As above, but the holder exits with success and never drops the lock.
#[test]
fn a_holder_that_the_limit_frees_cannot_exit_with_success() {
    let dir = tempfile::tempdir().unwrap();
    let (status, said) = run(holder_command("exits", dir.path()));
    assert_eq!(status, Some(1), "{said}");
    assert!(said.contains("over the limit of 1s"), "{said}");
}

/// As a test that restarts its daemon: the cleanup ends the old one, and the
/// test starts the next.
#[test]
fn a_child_started_during_the_cleanup_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    // Returns once no child has the holder's output open.
    let (status, said) = run(holder_command("replaces", dir.path()));
    assert_eq!(status, Some(1), "{said}");
    assert!(said.contains("replaced"), "{said}");
}

#[test]
fn a_holder_that_exits_before_the_limit_keeps_its_status() {
    let dir = tempfile::tempdir().unwrap();
    let (status, said) = run(holder_command("exits in time", dir.path()));
    assert_eq!(status, Some(0), "{said}");
}

/// A panic can block on a full stderr, so it must not come under the lock.
#[test]
fn a_holder_that_cannot_start_threads_never_takes_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut holder = holder_command("threadless", dir.path());
    // The holder runs on the main thread; no other gets a stack this large.
    holder.arg("--test-threads=1");
    holder.env("RUST_MIN_STACK", (1u64 << 60).to_string());
    let (_, said) = run(holder);
    assert!(said.contains("panicked, lock free: true"), "{said}");
}

#[test]
fn a_lock_can_be_taken_again_and_no_child_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    for _ in 0..2 {
        let desktop = acquire_at(&path, PATIENCE * 5, sleep);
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
