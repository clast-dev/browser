use std::ffi::c_void;
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Builder;
use std::time::{Duration, Instant};

/// Overrides [`LIMIT`], in whole seconds.
const LIMIT_VAR: &str = "CLAST_NATIVE_WINDOW_LIMIT_SECS";
/// How long one test may keep the desktop. The slowest healthy one took 80 s
/// on a busy Mac; a test may also build the daemon in this time.
const LIMIT: Duration = Duration::from_secs(600);
/// After the limit, the time to end the test's processes and say why. Then
/// the test ends, whatever is still going on.
const GRACE: Duration = Duration::from_secs(10);
/// Sockets in directories that only this test uses.
static ENDPOINTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Makes what listens on `socket` a process of this test: the app a daemon
/// starts is no child of the test and outlives the daemon. `socket` is in a
/// directory of the test's own, where no other app or checkout listens.
#[allow(dead_code, reason = "only some tests' daemons start the app")]
pub fn owns(socket: &Path) {
    ENDPOINTS.lock().unwrap().push(socket.into());
}

/// The desktop, until this is dropped.
pub struct Desktop {
    /// Whether the limit came before the drop. Set once, by the first of the
    /// two: after a drop, the limit does nothing.
    over_limit: Arc<OnceLock<bool>>,
    /// `None` under a `lockf` that holds the lock. Closed on exec, so no
    /// process the test starts keeps the lock.
    _lock: Option<File>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = self.over_limit.set(false);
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
/// A test that keeps the desktop longer than [`LIMIT`] fails: it is stopped
/// within [`GRACE`], with the processes that are its own ([`end_started`]).
/// Under `lockf` each test has the same limit, from this call on; the lock is
/// free once `lockf`'s command ends.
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
    let start = Instant::now();
    let _lock = (!held_by_ancestor(path)).then(|| lock(path));
    let held = Instant::now();
    let over_limit = Arc::new(OnceLock::new());
    // A thread of its own: AppKit may never give the main one back.
    let at_limit = |then: fn(Duration, Duration)| {
        let over_limit = over_limit.clone();
        Builder::new().spawn(move || {
            std::thread::sleep(limit);
            if *over_limit.get_or_init(|| true) {
                then(held.elapsed(), limit);
                // SAFETY: _exit(2) takes any status. `std::process::exit`
                // would run exit handlers, which can wait for a stuck thread.
                unsafe { _exit(1) }
            }
        })
    };
    // Started before anything that can block, such as a line to a full
    // stderr, and it only sleeps and exits: nothing keeps this thread from
    // ending a stuck test. Without it, the panic drops the lock.
    at_limit(|_, _| std::thread::sleep(GRACE)).expect("a thread for the native window limit");
    // This one may block or not start: then the test ends without it.
    let _ = at_limit(|held, limit| {
        end_started();
        say(held, limit);
    });
    eprintln!("native window lock after {:.1?}", start.elapsed());
    Desktop { over_limit, _lock }
}

fn lock(path: &Path) -> File {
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
            return file;
        }
    }
}

unsafe extern "C" {
    fn _exit(status: i32) -> !;
    fn kill(pid: i32, signal: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn write(fd: i32, bytes: *const c_void, len: usize) -> isize;
    fn proc_listchildpids(parent: i32, pids: *mut c_void, size: i32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
}

fn say(held: Duration, limit: Duration) {
    let exe = std::env::current_exe().unwrap_or_default();
    let message = format!(
        "{} stopped with the processes it started: it kept the desktop for {held:.1?}, \
         over the limit of {limit:?} ({LIMIT_VAR})\n",
        exe.file_name().unwrap_or_default().display()
    );
    // Not `eprintln`, which libtest captures and the stuck test may hold.
    // SAFETY: the bytes of `message`, which lives until write(2) returns.
    unsafe { write(2, message.as_ptr().cast(), message.len()) };
}

/// Ends this test's children and what listens on a socket it [`owns`], and
/// no other process: a compiler cache's server that its build started serves
/// other checkouts too. A browser ends with its daemon.
///
/// A child keeps its process id until this process waits for it, and a
/// listener's is read from its socket before each signal. In the milliseconds
/// until the signal another process can get the id: that much is accepted.
fn end_started() {
    let me = std::process::id().cast_signed();
    let mut pids = [0i32; 1024];
    // SAFETY: proc_listchildpids writes at most the given 4096 bytes.
    let count = unsafe { proc_listchildpids(me, pids.as_mut_ptr().cast(), 4096) };
    let mut children = pids[..count.clamp(0, 1024) as usize].to_vec();
    // Without this process, which may listen itself.
    let listeners = || -> Vec<i32> {
        let sockets = ENDPOINTS.lock().map(|s| s.clone()).unwrap_or_default();
        let pids = sockets.iter().filter_map(listener);
        pids.filter(|pid| *pid != me).collect()
    };
    let signal = |children: &[i32], signal| {
        // Zero and below would be whole groups of processes.
        for pid in children.iter().chain(&listeners()).filter(|p| **p > 1) {
            // SAFETY: kill(2) takes any process id and signal.
            unsafe { kill(*pid, signal) };
        }
    };
    // Asked first (`SIGTERM`): a daemon then closes its browser.
    signal(&children, 15);
    let asked = Instant::now();
    while !(children.is_empty() && listeners().is_empty()) && asked.elapsed() < GRACE / 2 {
        std::thread::sleep(Duration::from_millis(50));
        // Zero is a child that still runs; 1 is `WNOHANG`.
        // SAFETY: waitpid(2) takes any process id and no status pointer.
        children.retain(|pid| unsafe { waitpid(*pid, std::ptr::null_mut(), 1) } == 0);
    }
    signal(&children, 9);
}

/// The process that listens on `socket`, if one does.
fn listener(socket: &PathBuf) -> Option<i32> {
    let stream = UnixStream::connect(socket).ok()?;
    let (mut pid, mut len) = (0i32, 4u32);
    // SAFETY: getsockopt writes at most `len` bytes to `pid`. The level is
    // `SOL_LOCAL` and the option `LOCAL_PEERPID`.
    let found = unsafe { getsockopt(stream.as_raw_fd(), 0, 2, (&raw mut pid).cast(), &mut len) };
    (found == 0).then_some(pid)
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
