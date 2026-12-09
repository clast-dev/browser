use std::ffi::c_void;
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread::sleep;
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
/// Whether the limit came for a held lock: this process can only fail.
static FAILED: AtomicBool = AtomicBool::new(false);
/// After the limit: the next of its threads to finish ends the test.
static LAST: AtomicBool = AtomicBool::new(false);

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
    /// Never returns after the limit: the cleanup can free a stuck test,
    /// which must neither pass nor take the lock again before it is stopped.
    fn drop(&mut self) {
        while *self.over_limit.get_or_init(|| false) {
            std::thread::park();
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
/// A test that keeps the desktop longer than [`LIMIT`] fails: it is stopped
/// within [`GRACE`], with the processes that are its own ([`end_children`]).
/// Under `lockf` each test has the same limit, from this call on; the lock is
/// free once `lockf`'s command ends.
///
/// Accepted: a holder suspended with `SIGSTOP` keeps the lock, and a symlink in
/// a test's own directory is followed.
#[must_use]
pub fn acquire() -> Desktop {
    let limit = std::env::var(LIMIT_VAR).map_or(LIMIT, |secs| {
        let secs = secs.parse();
        Duration::from_secs(secs.unwrap_or_else(|e| panic!("{LIMIT_VAR}: {e}")))
    });
    let dir = std::env::home_dir().unwrap().join(".cache");
    std::fs::create_dir_all(&dir).unwrap();
    acquire_at(&dir.join("clast-native-window.lock"), limit, sleep)
}

/// [`acquire`] with the lock file `path`, whose limit comes when `wait`, called
/// with the time left once the lock is taken, returns.
pub fn acquire_at<W>(path: &Path, limit: Duration, wait: W) -> Desktop
where
    W: Fn(Duration) + Clone + Send + 'static,
{
    static AT_EXIT: Once = Once::new();
    AT_EXIT.call_once(|| {
        // SAFETY: atexit(3) takes any function that does not unwind.
        assert_eq!(unsafe { atexit(fail_after_limit) }, 0, "atexit");
    });
    let start = Instant::now();
    let (taken, over_limit) = (Arc::new(OnceLock::new()), Arc::new(OnceLock::new()));
    // Threads of their own: AppKit may never give the main one back. Started
    // before the lock is taken, so a failure here cannot keep it.
    let at_limit = |then: fn(Duration, Duration)| {
        let (taken, over_limit, wait) = (taken.clone(), over_limit.clone(), wait.clone());
        std::thread::spawn(move || {
            let held: Instant = *taken.wait();
            wait(limit.saturating_sub(held.elapsed()));
            let expire = || {
                FAILED.store(true, Relaxed);
                true
            };
            if *over_limit.get_or_init(expire) {
                then(held.elapsed(), limit);
                if LAST.swap(true, Relaxed) {
                    // SAFETY: _exit(2) takes any status. `process::exit` would
                    // run exit handlers, which can wait for a stuck thread.
                    unsafe { _exit(1) }
                }
            }
        });
    };
    // Ends the test also when one or both of the other two block.
    at_limit(|_, _| {
        sleep(GRACE);
        LAST.store(true, Relaxed);
    });
    at_limit(|held, limit| {
        end_children();
        say(held, limit);
    });
    // Until its daemon has ended, an app can still appear.
    at_limit(|_, _| end(listeners, || !LAST.load(Relaxed)));
    let _lock = (!held_by_ancestor(path)).then(|| lock(path));
    let _ = taken.set(Instant::now());
    let desktop = Desktop { over_limit, _lock };
    // Last: stderr can be full or closed.
    eprintln!("native window lock after {:.1?}", start.elapsed());
    desktop
}

/// Runs when the process exits, also as AppKit ends it: without a drop. A test
/// that the cleanup freed must not pass.
extern "C" fn fail_after_limit() {
    if FAILED.load(Relaxed) {
        // The cleanup ends the process when it is done, at the latest after
        // this time.
        sleep(GRACE);
        // SAFETY: _exit(2) takes any status.
        unsafe { _exit(1) }
    }
}

fn lock(path: &Path) -> File {
    loop {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .unwrap();
        // Read before the lock is taken: from then on, nothing may panic.
        let ours = file.metadata().unwrap().ino();
        if file.try_lock().is_err() {
            eprintln!("waiting for another native test: {}", path.display());
            file.lock().unwrap();
        }
        // `lockf` without `-k` removes the file when it ends. A lock on the
        // removed file excludes nobody, so take the new one.
        if std::fs::metadata(path).is_ok_and(|now| now.ino() == ours) {
            return file;
        }
    }
}

unsafe extern "C" {
    fn _exit(status: i32) -> !;
    fn atexit(handler: extern "C" fn()) -> i32;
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

/// Ends this test's children. With what listens on a socket it [`owns`], they
/// are all that the limit ends: a compiler cache's server that its build
/// started serves other checkouts too. A browser ends with its daemon.
fn end_children() {
    let me = std::process::id().cast_signed();
    // Listed each time: a test that waited for a child can start the next one.
    let running = || {
        let mut children = vec![0i32; 1024];
        // SAFETY: proc_listchildpids writes at most the given 4096 bytes.
        let count = unsafe { proc_listchildpids(me, children.as_mut_ptr().cast(), 4096) };
        children.truncate(count.max(0) as usize);
        // Zero is a child that still runs; 1 is `WNOHANG`.
        // SAFETY: waitpid(2) takes any process id and no status pointer.
        children.retain(|pid| *pid > 1 && unsafe { waitpid(*pid, std::ptr::null_mut(), 1) } == 0);
        children
    };
    end(running, || false);
}

/// Asks what is `running` to end (`SIGTERM`), as a daemon then closes its
/// browser. Kills what is left or came since, after a while; waits that long
/// only while something runs or there can be `more`.
///
/// A child keeps its process id until this process waits for it, and a
/// listener's is read from its socket before each signal. In the milliseconds
/// until the signal another process can get the id: that much is accepted.
fn end(mut running: impl FnMut() -> Vec<i32>, more: impl Fn() -> bool) {
    for (signal, time) in [(15, GRACE / 2), (9, Duration::ZERO)] {
        for pid in running() {
            // SAFETY: kill(2) takes any process id and signal.
            unsafe { kill(pid, signal) };
        }
        let (sent, mut wait) = (Instant::now(), true);
        while wait && sent.elapsed() < time {
            wait = more() || !running().is_empty();
            // Also after the last one ended: the test may be replacing it.
            sleep(Duration::from_millis(50));
        }
    }
}

/// What listens on the sockets this test [`owns`], without this process.
fn listeners() -> Vec<i32> {
    let sockets = ENDPOINTS.lock().map(|s| s.clone()).unwrap_or_default();
    let pids = sockets.iter().filter_map(|socket| {
        let stream = UnixStream::connect(socket).ok()?;
        let (mut pid, mut len) = (0i32, 4u32);
        // SAFETY: getsockopt writes at most `len` bytes to `pid`. The level is
        // `SOL_LOCAL` and the option `LOCAL_PEERPID`.
        unsafe { getsockopt(stream.as_raw_fd(), 0, 2, (&raw mut pid).cast(), &mut len) };
        // Zero and below would be whole groups of processes.
        (pid > 1 && pid.cast_unsigned() != std::process::id()).then_some(pid)
    });
    pids.collect()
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
