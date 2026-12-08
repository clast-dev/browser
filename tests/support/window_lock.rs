use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Overrides [`LIMIT`], in whole seconds.
const LIMIT_VAR: &str = "CLAST_NATIVE_WINDOW_LIMIT_SECS";
/// How long one test may keep the desktop. The slowest healthy one took 80 s
/// on a busy Mac; a test may also build the daemon in this time.
const LIMIT: Duration = Duration::from_secs(600);

/// The desktop, until this is dropped.
pub struct Desktop {
    watch: Option<(Sender<()>, JoinHandle<()>)>,
    /// `None` under a `lockf` that holds the lock. Closed on exec, so no
    /// process the test starts keeps the lock.
    _lock: Option<File>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // The watch ends before the lock does, so it never stops a process
        // that no longer holds the desktop.
        if let Some((held, watch)) = self.watch.take() {
            drop(held);
            let _ = watch.join();
        }
    }
}

/// Waits until no other native test of this user, in any checkout, uses the
/// desktop. Windows of two tests cover each other, and they share the
/// clipboard, the frontmost app and WebKit's store directory.
///
/// Hold the result for the whole test: the lock ends with it, also when
/// the process is killed. `lockf ~/.cache/clast-native-window.lock <command>`
/// takes the same lock, and a test inside such a command runs under it.
///
/// A test that keeps the desktop longer than [`LIMIT`] is stopped with every
/// process it started, and fails. Under `lockf` each test has the same limit,
/// from this call on; the lock is free once `lockf`'s command ends.
#[must_use]
pub fn acquire() -> Desktop {
    let limit = std::env::var(LIMIT_VAR).map_or(LIMIT, |secs| {
        let secs = secs.parse();
        Duration::from_secs(secs.unwrap_or_else(|e| panic!("{LIMIT_VAR}: {e}")))
    });
    let dir = std::env::home_dir().unwrap().join(".cache");
    std::fs::create_dir_all(&dir).unwrap();
    acquire_at(&dir.join("clast-native-window.lock"), limit)
}

/// [`acquire`] with the lock file `path`.
pub fn acquire_at(path: &Path, limit: Duration) -> Desktop {
    let lock = (!held_by_ancestor(path)).then(|| lock(path));
    let (held, released) = channel();
    let start = Instant::now();
    // A thread of its own: AppKit may never give the main thread back.
    let watch = std::thread::spawn(move || {
        let mut started = BTreeMap::new();
        while start.elapsed() < limit {
            let next = limit.saturating_sub(start.elapsed());
            if released.recv_timeout(next.min(Duration::from_secs(1)))
                != Err(RecvTimeoutError::Timeout)
            {
                return;
            }
            add_started(&mut started, false);
        }
        stop(start.elapsed(), limit, started);
    });
    Desktop {
        watch: Some((held, watch)),
        _lock: lock,
    }
}

fn lock(path: &Path) -> File {
    let start = Instant::now();
    loop {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .unwrap();
        if file.try_lock().is_err() {
            eprintln!("waiting for another native test: {}", path.display());
            file.lock().unwrap();
        }
        // `lockf` without `-k` removes the file when it ends. A lock on the
        // removed file excludes nobody, so take the new one.
        let ours = file.metadata().unwrap().ino();
        if std::fs::metadata(path).is_ok_and(|now| now.ino() == ours) {
            eprintln!("native window lock after {:.1?}", start.elapsed());
            return file;
        }
    }
}

/// Ends this process and the processes it started.
fn stop(held: Duration, limit: Duration, mut started: BTreeMap<u32, String>) -> ! {
    let exe = std::env::current_exe().unwrap_or_default();
    let message = format!(
        "{} kept the desktop for {held:.1?}, over the limit of {limit:?} ({LIMIT_VAR}): \
         stopping it and the processes it started\n",
        exe.file_name().unwrap_or_default().display()
    );
    // Not `eprintln`, which libtest captures. The stuck test may hold stderr,
    // or nobody reads it: then stop without the message.
    let (writing, written) = channel::<()>();
    std::thread::spawn(move || {
        let _ = std::io::stderr().write_all(message.as_bytes());
        drop(writing);
    });
    let _ = written.recv_timeout(Duration::from_secs(5));

    // Suspended first: killing a daemon before its browser is found would
    // lose the browser. The rounds end when no new process appeared.
    let mut suspended = Vec::new();
    for _ in 0..10 {
        add_started(&mut started, true);
        let new: Vec<_> = started
            .keys()
            .filter(|pid| !suspended.contains(*pid))
            .copied()
            .collect();
        if new.is_empty() {
            break;
        }
        signal("-STOP", &new);
        suspended.extend(new);
    }
    signal("-KILL", &suspended);

    unsafe extern "C" {
        fn _exit(status: i32) -> !;
    }
    // SAFETY: _exit(2) takes any status. `std::process::exit` would run exit
    // handlers, which can wait for the stuck main thread.
    unsafe { _exit(1) }
}

fn signal(signal: &str, pids: &[u32]) {
    let _ = Command::new("kill")
        .arg(signal)
        .args(pids.iter().map(u32::to_string))
        .stderr(Stdio::null())
        .status();
}

/// Adds the processes below this one to `started`, by id with their start
/// time, and removes those that ended. An app outlives its daemon and then
/// has no link to this process, so the watch calls this all the time.
///
/// Without `builds` it leaves out what a `cargo` started: a compiler cache's
/// server that outlives the build serves other checkouts too.
fn add_started(started: &mut BTreeMap<u32, String>, builds: bool) {
    let Some(running) = processes() else {
        return;
    };
    started.retain(|pid, at| running.iter().any(|p| p.pid == *pid && p.started == *at));
    loop {
        let before = started.len();
        for p in &running {
            let ours = p.parent == std::process::id() || started.contains_key(&p.parent);
            if ours && (builds || !p.cargo) {
                started.insert(p.pid, p.started.clone());
            }
        }
        if started.len() == before {
            return;
        }
    }
}

struct Process {
    pid: u32,
    parent: u32,
    started: String,
    cargo: bool,
}

/// Every running process but the `ps` that lists them.
fn processes() -> Option<Vec<Process>> {
    let ps = Command::new("ps")
        .args(["-axo", "pid=,ppid=,lstart=,comm="])
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let own = ps.id();
    let output = ps.wait_with_output().ok()?;
    let processes = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            Some(Process {
                pid: fields.first()?.parse().ok()?,
                parent: fields.get(1)?.parse().ok()?,
                // Such as `Tue Dec  8 22:18:00 2026`.
                started: fields.get(2..7)?.join(" "),
                cargo: fields.last()?.rsplit('/').next() == Some("cargo"),
            })
        })
        .filter(|p| p.pid != own)
        .collect();
    Some(processes)
}

/// Whether a `lockf` this process runs under holds `path`: waiting for it
/// would never end.
fn held_by_ancestor(path: &Path) -> bool {
    let mut pid = std::os::unix::process::parent_id();
    while pid > 1 {
        let output = Command::new("ps")
            .args(["-o", "ppid=,command=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let line = String::from_utf8_lossy(&output.stdout);
        let Some((parent, command)) = line.trim().split_once(' ') else {
            return false;
        };
        let program = command.split_whitespace().next().unwrap_or_default();
        if program.ends_with("lockf") && command.contains(&*path.to_string_lossy()) {
            return true;
        }
        pid = parent.parse().unwrap();
    }
    false
}
