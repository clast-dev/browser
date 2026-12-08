//! The native tests' desktop lock, on lock files of its own: these tests open
//! no window and never take the real lock.
#![cfg(target_os = "macos")]

use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

#[path = "../../../tests/support/window_lock.rs"]
#[allow(dead_code, reason = "the native tests take the real lock")]
mod window_lock;
use window_lock::acquire_at;

/// Set in the process that gets stuck: the directory with its lock file.
const STUCK_IN: &str = "CLAST_WINDOW_LOCK_TEST_STUCK_IN";
const STUCK_LIMIT: Duration = Duration::from_secs(8);

/// Ends the processes of a failed test.
struct KillOnDrop(Vec<String>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg("-KILL")
            .args(&self.0)
            .stderr(Stdio::null())
            .status();
    }
}

fn runs(pid: &str) -> bool {
    let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
    let stat = String::from_utf8(ps.unwrap().stdout).unwrap();
    !stat.trim().is_empty() && !stat.starts_with('Z')
}

/// Runs as a separate process from `a_stuck_holder_is_stopped_...`: it takes
/// the lock, starts processes as a native test does and never returns.
#[test]
fn stuck_holder() {
    let Some(dir) = std::env::var_os(STUCK_IN) else {
        return;
    };
    let dir = Path::new(&dir);
    let _desktop = acquire_at(&dir.join("lock"), STUCK_LIMIT);
    // `set -m` gives the background process its own group, as the daemon
    // gives the app. The first shell keeps running; the second ends before
    // the limit and leaves its process behind.
    let _shells = [("child", "wait"), ("orphan", "sleep 4")].map(|(name, then)| {
        Command::new("/bin/sh")
            .args([
                "-c",
                &format!(
                    "set -m; sleep 600 & echo $$ $! > {name}.new; mv {name}.new {name}; {then}"
                ),
            ])
            .current_dir(dir)
            .spawn()
            .unwrap()
    });
    loop {
        std::thread::park();
    }
}

#[test]
fn a_stuck_holder_is_stopped_with_its_processes_and_a_waiting_one_gets_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let errors = dir.path().join("stderr");
    let mut holder = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stuck_holder"])
        .env(STUCK_IN, dir.path())
        .stdout(Stdio::null())
        .stderr(File::create(&errors).unwrap())
        .spawn()
        .unwrap();
    let mut cleanup = KillOnDrop(vec![holder.id().to_string()]);
    let deadline = Instant::now() + Duration::from_secs(30);
    for name in ["child", "orphan"] {
        let pids = loop {
            if let Ok(pids) = std::fs::read_to_string(dir.path().join(name)) {
                break pids;
            }
            assert!(Instant::now() < deadline, "the holder started no {name}");
            std::thread::sleep(Duration::from_millis(10));
        };
        cleanup.0.extend(pids.split_whitespace().map(str::to_owned));
    }
    let started = cleanup.0[1..].to_vec();
    assert_eq!(started.len(), 4);
    assert!(started.iter().all(|pid| runs(pid)), "{started:?}");

    // This limit is shorter than the wait: it counts from getting the lock.
    let limit = Duration::from_secs(2);
    let (got, lock) = channel();
    let path = dir.path().join("lock");
    let start = Instant::now();
    std::thread::spawn(move || {
        let desktop = acquire_at(&path, limit);
        let waited = start.elapsed();
        drop(desktop);
        let _ = got.send(waited);
    });
    let waited = lock
        .recv_timeout(Duration::from_secs(60))
        .expect("the stuck holder keeps the lock");
    assert!(waited > limit, "waited only {waited:?}");

    assert_eq!(holder.wait().unwrap().code(), Some(1));
    let errors = std::fs::read_to_string(errors).unwrap();
    assert!(
        errors.contains("window_lock-") && errors.contains("kept the desktop for "),
        "{errors}"
    );
    assert!(errors.contains("over the limit of 8s"), "{errors}");
    for pid in &started {
        let deadline = Instant::now() + Duration::from_secs(5);
        while runs(pid) {
            assert!(Instant::now() < deadline, "{pid} of {started:?} still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    cleanup.0.clear();
}

/// A watch that outlived its lock would end this test process.
#[test]
fn a_released_lock_has_no_limit_and_no_child_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let limit = Duration::from_secs(2);
    for _ in 0..2 {
        let desktop = acquire_at(&path, limit);
        let mut child = Command::new("sleep").arg("600").spawn().unwrap();
        let _cleanup = KillOnDrop(vec![child.id().to_string()]);
        let other = File::open(&path).unwrap();
        assert!(other.try_lock().is_err(), "held");
        drop(desktop);
        other.try_lock().expect("free while the child runs");
        std::thread::sleep(limit + Duration::from_millis(500));
        assert!(child.try_wait().unwrap().is_none(), "the child runs");
    }
}
