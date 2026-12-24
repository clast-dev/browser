//! A minimal CDP client over `--remote-debugging-pipe`: Chromium reads
//! NUL-terminated JSON commands on fd 3 and writes replies and events on fd 4.
//! On Windows `--remote-debugging-io-pipes` names the two handles instead.
//! The service holds the only connection; no debugging port is opened.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc as std_mpsc};
use std::time::Duration;

use clast_browser_engine::passwords::{self, Passwords};
use clast_browser_engine::{Dialog, DialogKind, replace_lone_surrogates};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::evidence::Log;
use crate::test_setup;

#[derive(Debug, Clone)]
pub struct Event {
    pub session: Option<String>,
    pub method: String,
    pub params: Value,
}

/// A CDP error reply, the browser having gone away, or no reply in time.
#[derive(Debug, Clone)]
pub struct CdpError {
    pub message: String,
    pub timed_out: bool,
    /// The browser is gone: its pipe closed before the reply.
    pub exited: bool,
    /// The call's session detached before the reply: its page closed, or
    /// another client took the session over. Chromium may drop the reply
    /// then, so the call fails at once instead of at its deadline (#705).
    pub detached: bool,
    /// The renderer behind the call's session died and no load has started
    /// another, so nothing answers for the page (#660).
    pub crashed: bool,
}

impl CdpError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            timed_out: false,
            exited: false,
            detached: false,
            crashed: false,
        }
    }

    fn crashed() -> Self {
        Self {
            crashed: true,
            ..Self::new("the page crashed")
        }
    }

    fn exited(message: &str) -> Self {
        Self {
            exited: true,
            ..Self::new(message)
        }
    }
}

type Reply = Result<Value, CdpError>;

/// Runs on a reply that arrives after its caller gave up, so a resource the
/// browser created anyway (a target) can still be released.
pub type Late = Box<dyn FnOnce(Value) + Send>;

enum Waiter {
    Caller(oneshot::Sender<Reply>),
    Abandoned(Late),
}

/// A call waiting for its reply, with the session it was sent on.
struct Entry {
    session: Option<String>,
    /// Only the page's renderer can answer it ([`needs_renderer`]).
    in_renderer: bool,
    waiter: Waiter,
}

#[derive(Default)]
struct Calls {
    waiting: HashMap<u64, Entry>,
    /// The sessions whose renderer died and is not replaced yet.
    crashed: HashSet<String>,
}

impl Calls {
    /// Ends the calls `ended` picks with `error`.
    fn fail(&mut self, error: &CdpError, ended: impl Fn(&Entry) -> bool) {
        for (_, entry) in self.waiting.extract_if(|_, e| ended(e)) {
            if let Waiter::Caller(tx) = entry.waiter {
                let _ = tx.send(Err(error.clone()));
            }
        }
    }
}

/// Whether only a page's renderer can answer `method`. Once that died,
/// Chromium holds such a call until the tab loads a page again and then fails
/// it, and claims that a key press worked. The rest is what the browser
/// process answers without one, checked on Chromium 157.
fn needs_renderer(method: &str) -> bool {
    let (domain, command) = method.split_once('.').unwrap_or((method, ""));
    match domain {
        "Browser" | "IO" | "Security" | "Storage" | "Target" | "Tracing" => false,
        "Page" => !matches!(
            command,
            "getNavigationHistory"
                | "handleJavaScriptDialog"
                | "navigate"
                | "navigateToHistoryEntry"
                | "reload"
                | "resetNavigationHistory"
                | "screencastFrameAck"
                | "setWebLifecycleState"
                | "startScreencast"
                | "stopLoading"
                | "stopScreencast"
        ),
        "Emulation" => !matches!(
            command,
            "clearDeviceMetricsOverride" | "setDeviceMetricsOverride"
        ),
        _ => true,
    }
}

/// In-flight calls by id; `None` once the browser is gone, so a late call
/// fails at once instead of waiting for a reply that never comes. The reader
/// delivers a reply while holding this lock, so a caller that times out can
/// tell "no reply yet" from "reply already delivered".
type Pending = Arc<Mutex<Option<Calls>>>;

/// Events of one method in one session that go to their own receiver
/// instead of the broadcast (see [`Cdp::route`]).
type Routes = Arc<Mutex<HashMap<(String, String), mpsc::UnboundedSender<Value>>>>;
/// What the pipe reader keeps per page session, before any subscriber
/// could lag past it: the document count, the open dialog and whether
/// another document is on its way.
type Revisions = Arc<Mutex<HashMap<String, Tracked>>>;

/// The loader of the document the main frame waits for, if it waits.
type Opening = Arc<watch::Sender<Option<String>>>;

struct Tracked {
    /// The main frame's id: the target's.
    main: String,
    revision: Arc<AtomicU64>,
    opening: Opening,
    /// The main frame loads: a document on its way, or the one it shows.
    loading: Arc<AtomicBool>,
    dialog: watch::Sender<Option<Shown>>,
    log: Arc<Mutex<Log>>,
    passwords: Arc<Mutex<Passwords>>,
    /// The page's frames that have a renderer of their own, by frame id: the
    /// session the browser attached to each.
    frames: HashMap<String, String>,
    setup: Arc<Mutex<test_setup::Active>>,
}

/// The page that `session` belongs to: its own session, or that of one of
/// its frames.
fn page_of<'a>(
    revisions: &'a mut HashMap<String, Tracked>,
    session: &str,
) -> Option<&'a mut Tracked> {
    let owns = |t: &Tracked| t.frames.values().any(|frame| frame == session);
    let page = match revisions.contains_key(session) {
        true => session.to_owned(),
        false => revisions.iter().find(|(_, t)| owns(t))?.0.clone(),
    };
    revisions.get_mut(&page)
}

/// A dialog a page has open. `id` tells it from the next one, even an
/// identical one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub id: u64,
    pub dialog: Dialog,
    /// The prompt's default text as the page gave it, for answering with:
    /// `dialog.default_prompt` is cut for display.
    pub default_answer: Option<String>,
}

/// The writing end of the pipe.
struct Commands {
    next_id: AtomicU64,
    out: mpsc::UnboundedSender<Vec<u8>>,
}

impl Commands {
    fn send_and_forget(&self, session: Option<&str>, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&msg).expect("serializable");
        bytes.push(0);
        let _ = self.out.send(bytes);
    }
}

pub struct Cdp {
    commands: Arc<Commands>,
    /// Why the browser exited while it started; unset once it has started.
    launch_failure: Arc<OnceLock<String>>,
    /// Longest wait for one reply. A page stuck in script never answers
    /// session calls; without a deadline its client would wait forever.
    timeout: Duration,
    pending: Pending,
    /// Only the reader holds the strong sender, so the channel closes when
    /// the browser's pipe does and every event waiter sees it.
    events: broadcast::WeakSender<Event>,
    routes: Routes,
    revisions: Revisions,
}

impl Cdp {
    pub async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Reply {
        self.call_inner(session, method, params, None, self.timeout)
            .await
    }

    /// Like [`Cdp::call`], with its own deadline instead of the configured
    /// one.
    pub async fn call_within(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Reply {
        self.call_inner(session, method, params, None, timeout)
            .await
    }

    /// Like [`Cdp::call`], for a command that creates something: when the
    /// reply comes after the deadline, or after the call was dropped,
    /// `on_late` gets a successful one instead of nobody.
    pub async fn call_creating(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Late,
    ) -> Reply {
        self.call_creating_within(session, method, params, on_late, self.timeout)
            .await
    }

    /// Like [`Cdp::call_creating`], with its own deadline.
    pub async fn call_creating_within(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Late,
        timeout: Duration,
    ) -> Reply {
        self.call_inner(session, method, params, Some(on_late), timeout)
            .await
    }

    async fn call_inner(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        on_late: Option<Late>,
        timeout: Duration,
    ) -> Reply {
        let id = self.commands.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&msg).expect("serializable");
        bytes.push(0);
        let (tx, rx) = oneshot::channel();
        match lock(&self.pending).as_mut() {
            Some(calls) => {
                let in_renderer = session.is_some() && needs_renderer(method);
                if in_renderer && session.is_some_and(|s| calls.crashed.contains(s)) {
                    return Err(CdpError::crashed());
                }
                let entry = Entry {
                    session: session.map(str::to_owned),
                    in_renderer,
                    waiter: Waiter::Caller(tx),
                };
                calls.waiting.insert(id, entry);
            }
            None => {
                let why = self.launch_failure.get();
                return Err(CdpError::exited(
                    why.map_or("browser exited", String::as_str),
                ));
            }
        };
        let mut waiting = Waiting {
            pending: &self.pending,
            id,
            rx,
            on_late,
            settled: false,
        };
        if self.commands.out.send(bytes).is_err() {
            return Err(CdpError::exited("browser pipe closed"));
        }
        if let Ok(reply) = tokio::time::timeout(timeout, &mut waiting.rx).await {
            return reply
                .unwrap_or_else(|_| Err(CdpError::exited("browser pipe closed")))
                .map_err(|mut e| {
                    if e.detached {
                        e.message = format!("{method}: {}", e.message);
                    }
                    e
                });
        }
        waiting.settle().unwrap_or_else(|| {
            Err(CdpError {
                timed_out: true,
                ..CdpError::new(format!("{method}: no reply within {timeout:?}"))
            })
        })
    }

    /// Sends a command whose reply nobody waits for (cleanup from a late
    /// handler, which cannot await).
    pub fn send_and_forget(&self, session: Option<&str>, method: &str, params: Value) {
        self.commands.send_and_forget(session, method, params);
    }

    /// The browser's pipe has closed: no call can succeed any more.
    pub fn exited(&self) -> bool {
        lock(&self.pending).is_none()
    }

    /// The renderer behind `session` died, and no load has started another.
    pub fn crashed(&self, session: &str) -> bool {
        lock(&self.pending)
            .as_ref()
            .is_some_and(|calls| calls.crashed.contains(session))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        match self.events.upgrade() {
            Some(sender) => sender.subscribe(),
            // The browser is gone: a receiver that is closed already.
            None => broadcast::channel(1).1,
        }
    }

    /// Count commits in the pipe reader before later replies are delivered.
    /// A lagging broadcast subscriber must never miss a revision.
    /// Follows the session's open dialog the same way: [`Revision::dialog`].
    /// Records the session's events into `log` the same way, so a call that
    /// waited for a load finds its document's response (#575). Values typed
    /// into password fields go to the log's `passwords`, and only there.
    pub fn track_revision(
        &self,
        session: &str,
        main: &str,
        initial: u64,
        log: Arc<Mutex<Log>>,
    ) -> Revision {
        let passwords = lock(&log).passwords.clone();
        let value = Arc::new(AtomicU64::new(initial));
        let (dialog, shown) = watch::channel(None);
        let opening = Opening::new(watch::channel(None).0);
        let loading = Arc::<AtomicBool>::default();
        let setup = Arc::<Mutex<test_setup::Active>>::default();
        let tracked = Tracked {
            main: main.to_owned(),
            revision: value.clone(),
            opening: opening.clone(),
            loading: loading.clone(),
            dialog,
            log,
            passwords,
            frames: HashMap::new(),
            setup: setup.clone(),
        };
        lock(&self.revisions).insert(session.to_owned(), tracked);
        Revision {
            value,
            opening,
            loading,
            shown,
            setup,
            session: session.to_owned(),
            revisions: self.revisions.clone(),
        }
    }

    /// Takes `method` events of `session` off the broadcast and hands their
    /// params to the returned receiver until it is dropped. For large,
    /// frequent events (screencast frames): in the broadcast every
    /// subscriber would keep them, and they would push out the events other
    /// tabs record. A newer route for the same pair replaces this one.
    pub fn route(&self, session: &str, method: &str) -> Routed {
        let (tx, rx) = mpsc::unbounded_channel();
        let key = (session.to_owned(), method.to_owned());
        lock(&self.routes).insert(key.clone(), tx.clone());
        Routed {
            rx,
            routes: self.routes.clone(),
            key,
            tx,
        }
    }
}

pub struct Revision {
    value: Arc<AtomicU64>,
    opening: Opening,
    loading: Arc<AtomicBool>,
    shown: watch::Receiver<Option<Shown>>,
    setup: Arc<Mutex<test_setup::Active>>,
    session: String,
    revisions: Revisions,
}

impl Revision {
    pub fn get(&self) -> u64 {
        self.value.load(Ordering::Relaxed)
    }

    /// Has the page take what waits in an unloaded tab, in place of its own.
    pub fn share_setup(&mut self, setup: Arc<Mutex<test_setup::Active>>) {
        if let Some(tracked) = lock(&self.revisions).get_mut(&self.session) {
            tracked.setup = setup.clone();
        }
        self.setup = setup;
    }

    pub fn shared_setup(&self) -> Arc<Mutex<test_setup::Active>> {
        self.setup.clone()
    }

    /// What waits for the tab's next documents. The reader takes out each
    /// storage item as the page reports it written.
    pub fn setup(&self) -> std::sync::MutexGuard<'_, test_setup::Active> {
        lock(&self.setup)
    }

    /// The session of the page's frame `frame`, when that has a renderer of
    /// its own.
    pub fn frame_session(&self, frame: &str) -> Option<String> {
        let revisions = lock(&self.revisions);
        revisions.get(&self.session)?.frames.get(frame).cloned()
    }

    /// Whether the main frame is loading another document that has not
    /// replaced this one yet.
    pub fn opening(&self) -> bool {
        self.opening.borrow().is_some()
    }

    /// Whether the main frame loads: another document, or the one it shows
    /// until that has finished, as a browser shows its stop button.
    pub fn loading(&self) -> bool {
        self.loading.load(Ordering::Relaxed) || self.opening()
    }

    /// Resolves once the main frame starts loading another document, at
    /// once if it already does.
    pub fn opened(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut opening = self.opening.subscribe();
        async move {
            // The sender lives as long as the tab: a tab that goes away
            // takes its input with it.
            let _ = opening.wait_for(Option::is_some).await;
        }
    }

    /// The session's open dialog now, and every change of it. Set when
    /// Chromium reports it opening, cleared when it reports it closed or
    /// the main frame commits another document.
    pub fn dialog(&self) -> watch::Receiver<Option<Shown>> {
        self.shown.clone()
    }

    /// Forgets dialog `id` if it is still the open one, for a dialog the
    /// browser no longer has (a close event that never came).
    pub fn forget_dialog(&self, id: u64) {
        if let Some(tracked) = lock(&self.revisions).get(&self.session) {
            tracked.dialog.send_if_modified(|open| {
                let same = open.as_ref().is_some_and(|d| d.id == id);
                if same {
                    *open = None;
                }
                same
            });
        }
    }
}

impl Drop for Revision {
    fn drop(&mut self) {
        lock(&self.revisions).remove(&self.session);
    }
}

/// Receives routed events; dropping it removes its route.
pub struct Routed {
    pub rx: mpsc::UnboundedReceiver<Value>,
    routes: Routes,
    key: (String, String),
    /// Identifies this route, so dropping it never removes a newer one.
    tx: mpsc::UnboundedSender<Value>,
}

impl Drop for Routed {
    fn drop(&mut self) {
        let mut routes = lock(&self.routes);
        if routes
            .get(&self.key)
            .is_some_and(|t| t.same_channel(&self.tx))
        {
            routes.remove(&self.key);
        }
    }
}

/// A call waiting for its reply. Settled on the deadline, or when dropped
/// with the call: the late handler then takes over the reply.
struct Waiting<'a> {
    pending: &'a Pending,
    id: u64,
    rx: oneshot::Receiver<Reply>,
    on_late: Option<Late>,
    settled: bool,
}

impl Waiting<'_> {
    /// Hands a reply still to come to the late handler (or drops it) and
    /// returns `None`; returns the reply when it came just now.
    fn settle(&mut self) -> Option<Reply> {
        self.settled = true;
        let mut guard = lock(self.pending);
        match guard.as_mut().map(|calls| calls.waiting.remove(&self.id)) {
            Some(Some(entry)) => {
                if let (Some(calls), Some(on_late)) = (guard.as_mut(), self.on_late.take()) {
                    let waiter = Waiter::Abandoned(on_late);
                    calls.waiting.insert(self.id, Entry { waiter, ..entry });
                }
                None
            }
            _ => Some(
                self.rx
                    .try_recv()
                    .unwrap_or_else(|_| Err(CdpError::exited("browser exited"))),
            ),
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // Dropped with the call. A reply delivered meanwhile was never
        // read: the late handler gets it now.
        if let Some(Ok(value)) = self.settle()
            && let Some(on_late) = self.on_late.take()
        {
            on_late(value);
        }
    }
}

/// How much of the browser's stderr is kept: what it says while it starts.
const MAX_STDERR: u64 = 8 << 10;

/// How long a browser that exited gets to close its stderr, which a process
/// it started can still hold.
const STDERR_WITHIN: Duration = Duration::from_secs(1);

/// Starts the browser reading commands from `commands` and writing to
/// `replies`. This process keeps neither end.
#[cfg(unix)]
fn spawn_with_pipes(
    mut cmd: Command,
    commands: io::PipeReader,
    replies: io::PipeWriter,
) -> io::Result<Child> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    let (r, w) = (commands.as_raw_fd(), replies.as_raw_fd());
    // SAFETY: only async-signal-safe calls (fcntl, dup2) between fork and
    // exec. Duplicating above 10 first keeps dup2 correct even when a
    // source fd is already 3 or 4; dup2 clears close-on-exec on 3 and 4.
    unsafe {
        cmd.pre_exec(move || {
            let r2 = libc::fcntl(r, libc::F_DUPFD_CLOEXEC, 10);
            let w2 = libc::fcntl(w, libc::F_DUPFD_CLOEXEC, 10);
            if r2 < 0 || w2 < 0 || libc::dup2(r2, 3) < 0 || libc::dup2(w2, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

#[cfg(windows)]
fn spawn_with_pipes(
    mut cmd: Command,
    commands: io::PipeReader,
    replies: io::PipeWriter,
) -> io::Result<Child> {
    use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
    let (r, w) = (commands.as_raw_handle(), replies.as_raw_handle());
    cmd.arg(format!(
        "--remote-debugging-io-pipes={},{}",
        r as usize, w as usize
    ));
    let handles = [commands.as_handle(), replies.as_handle()];
    clast_browser_os::process::spawn_with(&mut cmd, &handles)
}

/// The browser process and the one CDP connection to it. Dropping it kills
/// the process.
pub struct Browser {
    child: Mutex<Child>,
    pub cdp: Arc<Cdp>,
    /// The profile when the caller gave none ([`crate::LaunchOptions::profile`]).
    _profile: Option<tempfile::TempDir>,
}

impl Browser {
    pub fn launch(executable: &Path, opts: &crate::LaunchOptions) -> io::Result<Self> {
        let temporary = match opts.profile {
            Some(_) => None,
            None => Some(
                tempfile::Builder::new()
                    .prefix("clast-browser-profile-")
                    .tempdir()?,
            ),
        };
        let profile = opts.profile.as_deref().unwrap_or_else(|| {
            let made = temporary.as_ref();
            made.expect("made when none is given").path()
        });
        let (to_chrome_r, to_chrome_w) = io::pipe()?;
        let (from_chrome_r, from_chrome_w) = io::pipe()?;

        let mut cmd = Command::new(executable);
        cmd.arg("--remote-debugging-pipe")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--disable-dev-shm-usage",
                "--mute-audio",
                "--hide-scrollbars",
            ]);
        if opts.no_sandbox {
            cmd.arg("--no-sandbox");
        }
        if let Some((w, h)) = opts.window_size {
            cmd.arg(format!("--window-size={w},{h}"));
        }
        if let Some(scale) = opts.scale {
            cmd.arg(format!("--force-device-scale-factor={scale}"));
        }
        if opts.isolate_sites {
            cmd.arg("--site-per-process");
        }
        cmd.arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = spawn_with_pipes(cmd, to_chrome_r, from_chrome_w)?;

        let pending: Pending = Arc::new(Mutex::new(Some(Calls::default())));
        let (events, _) = broadcast::channel(1024);
        let routes: Routes = Arc::default();
        let revisions: Revisions = Arc::default();
        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let mut from_stderr = child.stderr.take().expect("piped");
        let (stderr_closed, stderr) = std_mpsc::channel();
        std::thread::Builder::new()
            .name("chromium-stderr".into())
            .spawn(move || {
                let mut kept = Vec::new();
                let _ = (&mut from_stderr).take(MAX_STDERR).read_to_end(&mut kept);
                // Keep reading so a full pipe never blocks the browser.
                let _ = io::copy(&mut from_stderr, &mut io::sink());
                let _ = stderr_closed.send(String::from_utf8_lossy(&kept).into_owned());
            })?;

        let mut writer = to_chrome_w;
        std::thread::Builder::new()
            .name("cdp-writer".into())
            .spawn(move || {
                while let Some(bytes) = out_rx.blocking_recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                }
            })?;

        let reader_pending = pending.clone();
        let weak_events = events.downgrade();
        let reader_events = events;
        let reader_routes = routes.clone();
        let reader_revisions = revisions.clone();
        let commands = Arc::new(Commands {
            next_id: AtomicU64::new(1),
            out,
        });
        // Weak: the writer ends with the last sender.
        let reader_commands = Arc::downgrade(&commands);
        let failure = Arc::new(OnceLock::new());
        let reader_failure = failure.clone();
        std::thread::Builder::new()
            .name("cdp-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(from_chrome_r);
                if reader.fill_buf().is_ok_and(<[u8]>::is_empty) {
                    let stderr = stderr.recv_timeout(STDERR_WITHIN).unwrap_or_default();
                    let why = reader_failure.get_or_init(|| launch_failure(&stderr));
                    fail_pending(&reader_pending, why);
                }
                read_loop(
                    reader,
                    reader_pending,
                    reader_events,
                    reader_routes,
                    reader_revisions,
                    reader_commands,
                )
            })?;

        Ok(Self {
            child: Mutex::new(child),
            cdp: Arc::new(Cdp {
                commands,
                launch_failure: failure,
                timeout: opts.call_timeout,
                pending,
                events: weak_events,
                routes,
                revisions,
            }),
            _profile: temporary,
        })
    }

    pub fn pid(&self) -> u32 {
        lock(&self.child).id()
    }

    /// Asks the browser to quit, so it writes its profile out, and kills it
    /// if it is still running after `within`. Returns once it is gone.
    pub async fn close(&self, within: Duration) {
        let deadline = tokio::time::Instant::now() + within;
        let quit = self.cdp.call(None, "Browser.close", json!({}));
        let _ = tokio::time::timeout_at(deadline, quit).await;
        while matches!(lock(&self.child).try_wait(), Ok(None))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What a browser that exited while it started needs, from its `stderr`.
fn launch_failure(stderr: &str) -> String {
    const HELP: &str =
        "https://github.com/clast-dev/browser/blob/main/docs/releases.md#linux-prerequisites";
    if let Some((_, rest)) = stderr.split_once("error while loading shared libraries: ") {
        let library = rest.split(':').next().unwrap_or(rest);
        return format!(
            "Chromium cannot start without the system library {library}. \
             Install the packages listed at {HELP}"
        );
    }
    if stderr.contains("No usable sandbox") {
        return format!(
            "Chromium cannot start because this system blocks its sandbox. \
             Allow the sandbox as described at {HELP}"
        );
    }
    let mut lines = stderr.lines().filter(|l| !l.trim().is_empty());
    let reason = lines
        .clone()
        .find(|l| l.contains(":FATAL:"))
        .or_else(|| lines.next_back());
    match reason {
        Some(line) => {
            let line: String = line.trim().chars().take(300).collect();
            format!("browser exited while starting: {line}")
        }
        None => "browser exited while starting".into(),
    }
}

/// The id of a reply Chromium wrote, read from its leading `{"id":N` when
/// the message as a whole does not parse. Events start with `"method"`.
fn reply_id(json: &[u8]) -> Option<u64> {
    let digits = json.strip_prefix(b"{\"id\":")?;
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    std::str::from_utf8(&digits[..end]).ok()?.parse().ok()
}

/// Hands reply `id`'s result to its waiter. Delivers under the lock (see
/// `Pending`); runs a late handler outside it, since it may send another
/// command.
fn deliver(pending: &Pending, id: u64, result: Reply) {
    let late = {
        let mut guard = lock(pending);
        let entry = guard.as_mut().and_then(|calls| calls.waiting.remove(&id));
        match entry.map(|e| e.waiter) {
            Some(Waiter::Caller(tx)) => {
                let _ = tx.send(result);
                None
            }
            Some(Waiter::Abandoned(on_late)) => result.ok().map(|v| (on_late, v)),
            None => None,
        }
    };
    if let Some((on_late, value)) = late {
        on_late(value);
    }
}

fn read_loop(
    mut reader: impl BufRead,
    pending: Pending,
    events: broadcast::Sender<Event>,
    routes: Routes,
    revisions: Revisions,
    commands: Weak<Commands>,
) {
    let mut buf = Vec::new();
    let mut next_dialog = 0;
    loop {
        buf.clear();
        match reader.read_until(0, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() == Some(&0) {
            buf.pop();
        }
        let parsed = serde_json::from_slice::<Value>(&buf).or_else(|e| {
            if replace_lone_surrogates(&mut buf) {
                serde_json::from_slice(&buf)
            } else {
                Err(e)
            }
        });
        let mut msg = match parsed {
            Ok(msg) => msg,
            Err(e) => {
                // A reply that still does not parse fails its caller now
                // rather than at its deadline.
                if let Some(id) = reply_id(&buf) {
                    let err = CdpError::new(format!("unreadable browser reply: {e}"));
                    deliver(&pending, id, Err(err));
                }
                continue;
            }
        };
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let result = match msg.get_mut("error") {
                Some(err) => Err(CdpError::new(
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown CDP error")
                        .to_owned(),
                )),
                None => Ok(msg
                    .get_mut("result")
                    .map(Value::take)
                    .unwrap_or(Value::Null)),
            };
            deliver(&pending, id, result);
        } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let method = method.to_owned();
            let session = msg
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let params = msg
                .get_mut("params")
                .map(Value::take)
                .unwrap_or(Value::Null);
            // Recorded before any state below changes, so a caller that saw
            // the change finds the event in the tab's log.
            if let Some(session) = &session
                && let Some(tracked) = lock(&revisions).get(session)
            {
                lock(&tracked.log).record(&method, &params);
            }
            if method == "Target.detachedFromTarget"
                && session.is_none()
                && let Some(gone) = params.get("sessionId").and_then(Value::as_str)
            {
                fail_session(&pending, gone);
            }
            if let Some(session) = &session {
                match method.as_str() {
                    "Inspector.targetCrashed" => fail_crashed(&pending, session),
                    "Inspector.targetReloadedAfterCrash" => {
                        if let Some(calls) = lock(&pending).as_mut() {
                            calls.crashed.remove(session);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(page) = &session
                && frame_event(&revisions, &commands, page, &method, &params)
            {
                if let ("Target.detachedFromTarget", Some(gone)) =
                    (method.as_str(), params["sessionId"].as_str())
                {
                    fail_session(&pending, gone);
                }
                continue;
            }
            if method == "Page.frameNavigated"
                && let Some(frame) = params.get("frame")
                && frame.get("parentId").is_none()
                && let Some(session) = &session
                && let Some(tracked) = lock(&revisions).get(session)
            {
                tracked.revision.fetch_add(1, Ordering::Relaxed);
                // An earlier load that commits now ends no later one.
                let loader = frame.get("loaderId").and_then(Value::as_str);
                tracked.opening.send_if_modified(|opening| {
                    let ends =
                        opening.is_some() && (loader.is_none() || opening.as_deref() == loader);
                    if ends {
                        *opening = None;
                    }
                    ends
                });
                // A dialog cannot outlive its document.
                tracked.dialog.send_replace(None);
            }
            // The session whose page is gone has no dialog either.
            let ended = match (method.as_str(), &session) {
                ("Target.detachedFromTarget", None) => {
                    params.get("sessionId").and_then(Value::as_str)
                }
                ("Inspector.detached" | "Inspector.targetCrashed", Some(s)) => Some(s.as_str()),
                _ => None,
            };
            if let Some(ended) = ended
                && let Some(tracked) = lock(&revisions).get(ended)
            {
                tracked.dialog.send_replace(None);
                tracked.opening.send_replace(None);
                tracked.loading.store(false, Ordering::Relaxed);
            }
            if let Some(session) = &session
                && let Some(tracked) = lock(&revisions).get(session)
            {
                let in_main = params["frameId"] == tracked.main.as_str();
                match method.as_str() {
                    "Page.frameStartedNavigating" if in_main => {
                        let kind = params["navigationType"].as_str();
                        if !matches!(kind, Some("sameDocument" | "historySameDocument")) {
                            let loader = params["loaderId"].as_str().unwrap_or_default();
                            tracked.opening.send_replace(Some(loader.to_owned()));
                        }
                    }
                    "Page.frameStartedLoading" if in_main => {
                        tracked.loading.store(true, Ordering::Relaxed);
                    }
                    // Stopped, or the answer was no page.
                    "Page.frameStoppedLoading" if in_main => {
                        tracked.opening.send_replace(None);
                        tracked.loading.store(false, Ordering::Relaxed);
                    }
                    // The awaited document's request ended without one: a
                    // 204, a download, a block. The frame stops loading only
                    // once the page before has, which may still stream.
                    "Network.loadingFailed" => {
                        let request = params["requestId"].as_str();
                        tracked.opening.send_if_modified(|opening| {
                            let ends = opening.is_some() && opening.as_deref() == request;
                            if ends {
                                *opening = None;
                            }
                            ends
                        });
                    }
                    "Page.javascriptDialogOpening" => {
                        next_dialog += 1;
                        let id = next_dialog;
                        tracked.dialog.send_replace(shown_of(id, &params));
                    }
                    "Page.javascriptDialogClosed" => {
                        tracked.dialog.send_replace(None);
                    }
                    _ => {}
                }
            }
            let params = match &session {
                Some(s) => deliver_routed(&routes, s, &method, params),
                None => Some(params),
            };
            if let Some(params) = params {
                let _ = events.send(Event {
                    session,
                    method,
                    params,
                });
            }
        }
    }
    fail_pending(&pending, "browser exited");
}

/// Has the browser attach to every frame of a session's page that has a
/// renderer of its own, now and later.
pub(crate) fn follow_frames() -> (&'static str, Value) {
    let params = json!({
        "autoAttach": true,
        // The page never waits for this process.
        "waitForDebuggerOnStart": false,
        "flatten": true,
        "filter": [{ "type": "iframe" }],
    });
    ("Target.setAutoAttach", params)
}

/// Takes an event about a frame with a renderer of its own; true when nobody
/// else wants it. Such a frame gets the scripts that tell password fields as
/// soon as it is attached, as the page's session gives them to the others.
fn frame_event(
    revisions: &Revisions,
    commands: &Weak<Commands>,
    session: &str,
    method: &str,
    params: &Value,
) -> bool {
    let mut revisions = lock(revisions);
    let own = revisions.contains_key(session);
    let Some(page) = page_of(&mut revisions, session) else {
        return false;
    };
    match method {
        "Target.attachedToTarget" => {
            let (Some(frame), Some(attached), Some(commands)) = (
                params["targetInfo"]["targetId"].as_str(),
                params["sessionId"].as_str(),
                commands.upgrade(),
            ) else {
                return true;
            };
            page.frames.insert(frame.to_owned(), attached.to_owned());
            // The scripts reach later documents only with `Page` enabled, and
            // bindings report only with `Runtime`.
            let enable = ["Page.enable", "Runtime.enable"].map(|method| (method, json!({})));
            let setup = crate::password_setup(true);
            for (method, params) in enable.into_iter().chain(setup).chain([follow_frames()]) {
                commands.send_and_forget(Some(attached), method, params);
            }
            true
        }
        "Target.detachedFromTarget" => {
            let gone = params["sessionId"].as_str();
            page.frames.retain(|_, frame| Some(frame.as_str()) != gone);
            true
        }
        "Runtime.bindingCalled" if params["name"] == passwords::BINDING => {
            let report = params["payload"].as_str().unwrap_or_default();
            lock(&page.passwords).record(report);
            true
        }
        // Here, in the reader, so that a written item's script goes before
        // the page can ask for its next document.
        "Runtime.bindingCalled" if own && params["name"] == test_setup::BINDING => {
            let report = params["payload"].as_str().unwrap_or_default();
            let done = lock(&page.setup).hear(report);
            if let Some(commands) = commands.upgrade() {
                for script in done {
                    let script = json!({ "identifier": script });
                    commands.send_and_forget(Some(session), test_setup::REMOVE, script);
                }
            }
            true
        }
        // Nobody listens to a frame's own session.
        _ => !own,
    }
}

/// Browser gone: fail every in-flight call instead of hanging it.
fn fail_pending(pending: &Pending, why: &str) {
    let gone = lock(pending).take().unwrap_or_default();
    for (_, entry) in gone.waiting {
        if let Waiter::Caller(tx) = entry.waiter {
            let _ = tx.send(Err(CdpError::exited(why)));
        }
    }
}

/// The dialog a `Page.javascriptDialogOpening` event reports.
pub(crate) fn dialog_of(params: &Value) -> Option<Dialog> {
    let kind = match params.get("type").and_then(Value::as_str)? {
        "alert" => DialogKind::Alert,
        "confirm" => DialogKind::Confirm,
        "prompt" => DialogKind::Prompt,
        "beforeunload" => DialogKind::BeforeUnload,
        _ => return None,
    };
    let text = |key: &str| params.get(key).and_then(Value::as_str);
    Some(Dialog {
        kind,
        url: crate::evidence::bounded(text("url").unwrap_or_default()),
        message: crate::evidence::bounded(text("message").unwrap_or_default()),
        default_prompt: text("defaultPrompt")
            .filter(|p| !p.is_empty())
            .map(crate::evidence::bounded),
    })
}

/// The dialog a `Page.javascriptDialogOpening` event reports, numbered.
fn shown_of(id: u64, params: &Value) -> Option<Shown> {
    let default_answer = params
        .get("defaultPrompt")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    Some(Shown {
        id,
        dialog: dialog_of(params)?,
        default_answer,
    })
}

/// Fails every call still waiting on `session`, which has detached: no
/// reply to it can come any more. A late handler is dropped with its call.
fn fail_session(pending: &Pending, session: &str) {
    if let Some(calls) = lock(pending).as_mut() {
        calls.crashed.remove(session);
        let error = CdpError {
            detached: true,
            ..CdpError::new("session detached before the reply")
        };
        calls.fail(&error, |e| e.session.as_deref() == Some(session));
    }
}

/// Fails every call on `session` that waits for its renderer, which died, and
/// those sent before a load starts another. A load goes on: it can have
/// started that one already.
fn fail_crashed(pending: &Pending, session: &str) {
    if let Some(calls) = lock(pending).as_mut() {
        calls.crashed.insert(session.to_owned());
        calls.fail(&CdpError::crashed(), |e| {
            e.in_renderer && e.session.as_deref() == Some(session)
        });
    }
}

/// Hands `params` to the route for (`session`, `method`), if one is live;
/// returns them when nobody routes them.
fn deliver_routed(routes: &Routes, session: &str, method: &str, params: Value) -> Option<Value> {
    match lock(routes).get(&(session.to_owned(), method.to_owned())) {
        Some(tx) => {
            let _ = tx.send(params);
            None
        }
        None => Some(params),
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Cdp` with no browser behind it, and the event sender its reader
    /// would hold.
    fn detached_cdp(
        timeout: Duration,
    ) -> (
        Cdp,
        mpsc::UnboundedReceiver<Vec<u8>>,
        broadcast::Sender<Event>,
    ) {
        let (out, sent) = mpsc::unbounded_channel();
        let events = broadcast::channel(8).0;
        let cdp = Cdp {
            commands: Arc::new(Commands {
                next_id: AtomicU64::new(1),
                out,
            }),
            launch_failure: Arc::default(),
            timeout,
            pending: Arc::new(Mutex::new(Some(Calls::default()))),
            events: events.downgrade(),
            routes: Arc::default(),
            revisions: Arc::default(),
        };
        (cdp, sent, events)
    }

    #[test]
    fn a_failed_launch_names_what_chromium_needs() {
        let library = launch_failure(
            "/c/chrome-headless-shell: error while loading shared libraries: \
             libatk-1.0.so.0: cannot open shared object file: No such file or directory\n",
        );
        assert!(library.contains("library libatk-1.0.so.0."), "{library}");
        let sandbox = launch_failure(
            "[1:FATAL:zygote_host_impl_linux.cc:144] No usable sandbox! If you are running on\n",
        );
        assert!(sandbox.contains("blocks its sandbox"), "{sandbox}");
        let other = launch_failure("noise\n[1:FATAL:main.cc:1] Check failed\n#0 0x55\n\n");
        assert!(
            other.ends_with("[1:FATAL:main.cc:1] Check failed"),
            "{other}"
        );
        assert_eq!(launch_failure(""), "browser exited while starting");
    }

    /// `sh`, and on Windows this test program, rejects Chromium's arguments
    /// on stderr and exits.
    #[tokio::test]
    async fn a_browser_that_exits_while_starting_says_why() {
        let opts = crate::LaunchOptions::default();
        let program = if cfg!(windows) {
            std::env::current_exe().unwrap()
        } else {
            "/bin/sh".into()
        };
        let launched = crate::Chromium::launch(&program, &opts).await;
        let Err(clast_browser_engine::EngineError::Crashed(why)) = launched else {
            panic!("{} is no browser", program.display());
        };
        assert!(why.contains("option"), "{why}");
    }

    /// An event waiter learns of a closed pipe at once, not at its own
    /// deadline (Codex finding on #637).
    #[tokio::test]
    async fn a_closed_pipe_ends_every_event_wait() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
        let mut waiting = cdp.subscribe();
        read_loop(
            std::io::Cursor::new(Vec::new()),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert!(matches!(
            waiting.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(matches!(
            cdp.subscribe().recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(cdp.exited());
    }

    #[tokio::test]
    async fn a_reply_after_the_deadline_reaches_the_late_handler() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_millis(20));
        let (got_tx, got_rx) = std::sync::mpsc::channel();
        let err = cdp
            .call_creating(
                None,
                "Target.createTarget",
                json!({}),
                Box::new(move |v| got_tx.send(v).unwrap()),
            )
            .await
            .unwrap_err();
        assert!(err.timed_out);

        // The browser answers late: id 1 with a target id.
        let late = b"{\"id\":1,\"result\":{\"targetId\":\"T1\"}}\0".to_vec();
        read_loop(
            std::io::Cursor::new(late),
            cdp.pending.clone(),
            events.clone(),
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert_eq!(got_rx.try_recv().unwrap()["targetId"], "T1");
    }

    /// A dropped call (its client disconnected) still hands a reply to the
    /// late handler, whether the reply comes after the drop or came just
    /// before it unread (Codex finding on #639).
    #[tokio::test]
    async fn a_dropped_call_hands_its_reply_to_the_late_handler() {
        for reply_first in [false, true] {
            let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
            let (got_tx, got_rx) = std::sync::mpsc::channel();
            let call = cdp.call_creating(
                None,
                "Target.createTarget",
                json!({}),
                Box::new(move |v| got_tx.send(v).unwrap()),
            );
            let mut call = Box::pin(call);
            // Sent, then dropped while waiting.
            assert!(futures_poll(&mut call).is_none());
            let reply = || {
                read_loop(
                    std::io::Cursor::new(b"{\"id\":1,\"result\":{\"targetId\":\"T1\"}}\0".to_vec()),
                    cdp.pending.clone(),
                    events.clone(),
                    cdp.routes.clone(),
                    cdp.revisions.clone(),
                    Weak::new(),
                );
            };
            if reply_first {
                reply();
                drop(call);
            } else {
                drop(call);
                reply();
            }
            assert_eq!(
                got_rx.try_recv().unwrap()["targetId"],
                "T1",
                "{reply_first}"
            );
        }
    }

    /// A reply that does not parse, here nested past `serde_json`'s depth
    /// limit, fails its call at once instead of at the deadline.
    #[tokio::test]
    async fn an_unreadable_reply_fails_its_call_at_once() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
        let mut call = Box::pin(cdp.call(None, "Page.getFrameTree", json!({})));
        assert!(futures_poll(&mut call).is_none());
        let deep = format!(
            "{{\"id\":1,\"result\":{}{}}}\0",
            "[".repeat(200),
            "]".repeat(200)
        );
        read_loop(
            std::io::Cursor::new(deep.into_bytes()),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        let err = futures_poll(&mut call).unwrap().unwrap_err();
        assert!(
            err.message.starts_with("unreadable browser reply"),
            "{err:?}"
        );
        assert!(!err.timed_out);
        assert_eq!(reply_id(b"{\"method\":\"Page.loadEventFired\"}"), None);
    }

    /// Polls once with a no-op waker.
    fn futures_poll<F: std::future::Future + Unpin>(f: &mut F) -> Option<F::Output> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::Pin::new(f).poll(&mut cx) {
            std::task::Poll::Ready(v) => Some(v),
            std::task::Poll::Pending => None,
        }
    }

    /// #705: a page that closes itself can take its reply with it; its
    /// calls fail when its session detaches, other sessions' calls wait on.
    #[tokio::test]
    async fn a_detached_session_fails_its_calls_at_once() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(30));
        let mut closing = Box::pin(cdp.call(Some("S1"), "Input.dispatchMouseEvent", json!({})));
        let mut other = Box::pin(cdp.call(Some("S2"), "Runtime.evaluate", json!({})));
        assert!(futures_poll(&mut closing).is_none());
        assert!(futures_poll(&mut other).is_none());
        let detach = json!({
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "S1", "targetId": "T1" },
        });
        let mut wire = detach.to_string().into_bytes();
        wire.push(0);
        read_loop(
            std::io::Cursor::new(wire),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        let err = closing.await.unwrap_err();
        assert!(err.detached && !err.timed_out && !err.exited, "{err:?}");
        assert!(err.message.starts_with("Input.dispatchMouseEvent: "));
        // S2 waited past the detach: only the reader's end failed it.
        let err = other.await.unwrap_err();
        assert!(err.exited && !err.detached, "{err:?}");
    }

    /// #660: a call that waits for the page's renderer fails when that dies,
    /// and so does the next one, unsent. A load goes on, and other sessions'
    /// calls wait on.
    #[tokio::test]
    async fn a_crash_fails_the_calls_only_the_page_can_answer() {
        let (cdp, mut sent, _events) = detached_cdp(Duration::from_secs(30));
        let mut click = Box::pin(cdp.call(Some("S1"), "Input.dispatchMouseEvent", json!({})));
        let mut load = Box::pin(cdp.call(Some("S1"), "Page.navigate", json!({})));
        let mut other = Box::pin(cdp.call(Some("S2"), "Runtime.evaluate", json!({})));
        assert!(futures_poll(&mut click).is_none());
        assert!(futures_poll(&mut load).is_none());
        assert!(futures_poll(&mut other).is_none());
        fail_crashed(&cdp.pending, "S1");
        assert!(cdp.crashed("S1") && !cdp.crashed("S2"));
        assert!(click.await.unwrap_err().crashed);
        assert!(futures_poll(&mut load).is_none());
        assert!(futures_poll(&mut other).is_none());
        while sent.try_recv().is_ok() {}
        let next = cdp.call(Some("S1"), "Runtime.evaluate", json!({}));
        assert!(next.await.unwrap_err().crashed);
        assert!(sent.try_recv().is_err(), "sent to a page that is gone");
    }

    #[tokio::test]
    async fn a_dropped_plain_call_leaves_no_pending_entry() {
        let (cdp, _sent, _events) = detached_cdp(Duration::from_secs(30));
        let mut call = Box::pin(cdp.call(None, "X", json!({})));
        assert!(futures_poll(&mut call).is_none());
        drop(call);
        assert!(lock(&cdp.pending).as_ref().unwrap().waiting.is_empty());
    }

    #[tokio::test]
    async fn a_plain_call_drops_a_late_reply() {
        let (cdp, _sent, _events) = detached_cdp(Duration::from_millis(20));
        assert!(cdp.call(None, "X", json!({})).await.unwrap_err().timed_out);
        assert!(lock(&cdp.pending).as_ref().unwrap().waiting.is_empty());
    }

    #[test]
    fn routed_events_skip_the_broadcast_until_the_route_is_dropped() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let mut all = cdp.subscribe();
        let frame = |session: &str| {
            format!(
                "{{\"method\":\"Page.screencastFrame\",\"sessionId\":\"{session}\",\"params\":{{\"n\":1}}}}\0"
            )
        };
        let older = cdp.route("S1", "Page.screencastFrame");
        let mut routed = cdp.route("S1", "Page.screencastFrame");
        // Replaced: dropping the older route leaves the newer one in place.
        drop(older);
        let read = |input: String| {
            read_loop(
                std::io::Cursor::new(input.into_bytes()),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Weak::new(),
            );
            // `read_loop` ends by failing pending calls; reopen for the next.
            *lock(&cdp.pending) = Some(Calls::default());
        };
        read(frame("S1") + &frame("S2"));
        assert_eq!(routed.rx.try_recv().unwrap()["n"], 1);
        // Another session's frame is broadcast as usual.
        let other = all.try_recv().unwrap();
        assert_eq!(other.session.as_deref(), Some("S2"));
        assert!(
            all.try_recv().is_err(),
            "the routed frame was not broadcast"
        );

        drop(routed);
        read(frame("S1"));
        assert_eq!(all.try_recv().unwrap().session.as_deref(), Some("S1"));
    }

    #[test]
    fn revisions_follow_main_frame_commits_even_when_a_loader_repeats() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "T1", 1, Arc::default());
        let other = cdp.track_revision("S2", "T2", 1, Arc::default());
        let events_from_browser = [
            ("Page.frameNavigated", json!({"frame": {"loaderId": "A"}})),
            (
                "Page.navigatedWithinDocument",
                json!({"url": "http://a/#x"}),
            ),
            (
                "Page.frameNavigated",
                json!({"frame": {"parentId": "main"}}),
            ),
            ("Page.frameNavigated", json!({"frame": {"loaderId": "B"}})),
            (
                "Page.frameNavigated",
                json!({"frame": {"loaderId": "A"}, "type": "BackForwardCacheRestore"}),
            ),
        ];
        let mut wire = Vec::new();
        for (method, params) in events_from_browser {
            wire.extend(
                json!({"sessionId": "S1", "method": method, "params": params})
                    .to_string()
                    .bytes(),
            );
            wire.push(0);
        }
        read_loop(
            std::io::Cursor::new(wire),
            cdp.pending.clone(),
            events,
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert_eq!(tab.get(), 4);
        assert_eq!(other.get(), 1);
    }

    #[test]
    fn a_tab_opens_a_document_until_it_commits_or_stops() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "T", 1, Arc::default());
        let after = |method: &str, params: Value| {
            let msg = json!({"sessionId": "S1", "method": method, "params": params});
            let mut wire = msg.to_string().into_bytes();
            wire.push(0);
            read_loop(
                std::io::Cursor::new(wire),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Weak::new(),
            );
            tab.opening()
        };
        let start = |frame: &str, kind: &str| {
            after(
                "Page.frameStartedNavigating",
                json!({"frameId": frame, "navigationType": kind, "loaderId": "L2"}),
            )
        };
        let stop = |frame: &str| after("Page.frameStoppedLoading", json!({"frameId": frame}));
        assert!(!start("T", "sameDocument"));
        assert!(!start("T", "historySameDocument"));
        assert!(!start("child", "differentDocument"));
        for kind in ["differentDocument", "reload", "historyDifferentDocument"] {
            assert!(start("T", kind), "{kind}");
            assert!(stop("child"), "a subframe's stop says nothing");
            assert!(!stop("T"));
        }
        start("T", "differentDocument");
        let child = json!({"frame": {"parentId": "T"}});
        assert!(after("Page.frameNavigated", child));
        // A reload sent just before commits after this load started.
        let earlier = json!({"frame": {"id": "T", "loaderId": "L1"}});
        assert!(after("Page.frameNavigated", earlier));
        let this = json!({"frame": {"id": "T", "loaderId": "L2"}});
        assert!(!after("Page.frameNavigated", this));
        start("T", "reload");
        assert!(!after("Inspector.targetCrashed", json!({})));

        // #496: a request for the awaited document that ends without one
        // (a 204) ends the wait while the page before still loads; another
        // request's end does not.
        let loading = |method: &str| {
            after(method, json!({"frameId": "T"}));
            tab.loading()
        };
        assert!(loading("Page.frameStartedLoading"));
        start("T", "differentDocument");
        assert!(after(
            "Network.loadingFailed",
            json!({"requestId": "other"})
        ));
        assert!(!after("Network.loadingFailed", json!({"requestId": "L2"})));
        assert!(tab.loading(), "the page before still loads");
        assert!(!loading("Page.frameStoppedLoading"));
    }

    /// #575: the reader records a response before it delivers the load
    /// that ends a wait, so the caller that waited lists its status.
    #[test]
    fn a_response_is_in_the_log_before_the_load_that_follows_it_is_delivered() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let log = Arc::<Mutex<Log>>::default();
        let _tab = cdp.track_revision("S1", "T", 1, log.clone());
        let mut delivered = events.subscribe();
        let url = "http://a/";
        let mut wire = Vec::new();
        for (session, method, params) in [
            (
                "S1",
                "Network.requestWillBeSent",
                json!({"requestId": "R", "type": "Document", "request": {"url": url}}),
            ),
            (
                "S1",
                "Network.responseReceived",
                json!({"requestId": "R", "response": {"status": 200}}),
            ),
            (
                "S2",
                "Network.responseReceived",
                json!({"requestId": "R", "response": {"status": 500}}),
            ),
            ("S1", "Page.frameStoppedLoading", json!({"frameId": "T"})),
        ] {
            let msg = json!({"sessionId": session, "method": method, "params": params});
            wire.extend(msg.to_string().into_bytes());
            wire.push(0);
        }
        let reader = {
            let (pending, routes, revisions) = (
                cdp.pending.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
            );
            // The reader holds the only sender: if it ends early, the
            // receive below fails instead of waiting forever.
            std::thread::spawn(move || {
                read_loop(
                    std::io::Cursor::new(wire),
                    pending,
                    events,
                    routes,
                    revisions,
                    Weak::new(),
                )
            })
        };
        loop {
            let event = delivered.blocking_recv().unwrap();
            if event.method == "Page.frameStoppedLoading" {
                break;
            }
        }
        let status = lock(&log).latest_to(url).and_then(|r| r.status);
        assert_eq!(
            status,
            Some(200),
            "another session's response is not this tab's"
        );
        reader.join().unwrap();
    }

    /// The reader keeps each session's open dialog, so a subscriber that
    /// lags never loses it, and a new document ends it.
    #[test]
    fn a_dialog_is_open_from_its_opening_to_its_close_or_the_next_document() {
        let (cdp, _sent, events) = detached_cdp(Duration::from_secs(1));
        let tab = cdp.track_revision("S1", "T1", 1, Arc::default());
        let other = cdp.track_revision("S2", "T2", 1, Arc::default());
        let (shown, elsewhere) = (tab.dialog(), other.dialog());
        let read = |incoming: &[(&str, Value)]| {
            let mut wire = Vec::new();
            for (method, params) in incoming {
                let msg = json!({"sessionId": "S1", "method": method, "params": params});
                wire.extend(msg.to_string().bytes());
                wire.push(0);
            }
            read_loop(
                std::io::Cursor::new(wire),
                cdp.pending.clone(),
                events.clone(),
                cdp.routes.clone(),
                cdp.revisions.clone(),
                Weak::new(),
            );
        };
        let prompt = json!({"type": "prompt", "message": "Name?", "defaultPrompt": "anon"});
        read(&[("Page.javascriptDialogOpening", prompt)]);
        let open = shown.borrow().clone().expect("open");
        assert_eq!(open.dialog.kind, DialogKind::Prompt);
        assert_eq!(open.dialog.message, "Name?");
        assert_eq!(open.dialog.default_prompt.as_deref(), Some("anon"));
        assert!(elsewhere.borrow().is_none(), "another session's page");

        read(&[("Page.javascriptDialogClosed", json!({"result": true}))]);
        assert!(shown.borrow().is_none());
        // The same text again is another dialog: its number tells.
        let alert = json!({"type": "alert", "message": "Hi"});
        read(&[("Page.javascriptDialogOpening", alert)]);
        assert!(
            shown
                .borrow()
                .as_ref()
                .is_some_and(|d| d.dialog.default_prompt.is_none())
        );
        // A document the main frame commits ends it.
        let commit = json!({"frame": {"loaderId": "B"}});
        read(&[("Page.frameNavigated", commit)]);
        assert!(shown.borrow().is_none());
        // A kind Chromium may add is no dialog we can answer.
        read(&[("Page.javascriptDialogOpening", json!({"type": "other"}))]);
        assert!(shown.borrow().is_none());

        // A session that detaches or crashes has no dialog, and a close
        // event that never came is dropped by `forget_dialog`, but only for
        // the dialog it names.
        let alert = json!({"type": "alert", "message": "Hi", "url": "http://a/"});
        for ending in [
            ("Inspector.detached", json!({})),
            ("Inspector.targetCrashed", json!({})),
        ] {
            read(&[("Page.javascriptDialogOpening", alert.clone()), ending]);
            assert!(shown.borrow().is_none());
        }
        read(&[("Page.javascriptDialogOpening", alert.clone())]);
        let open = shown.borrow().clone().expect("open");
        assert_eq!(open.dialog.url, "http://a/");
        tab.forget_dialog(open.id + 1);
        assert!(shown.borrow().is_some(), "another dialog's number");
        tab.forget_dialog(open.id);
        assert!(shown.borrow().is_none());
        read(&[("Page.javascriptDialogOpening", alert)]);
        let detached = json!({"sessionId": "S1"});
        let mut wire = json!({"method": "Target.detachedFromTarget", "params": detached})
            .to_string()
            .into_bytes();
        wire.push(0);
        read_loop(
            std::io::Cursor::new(wire),
            cdp.pending.clone(),
            events.clone(),
            cdp.routes.clone(),
            cdp.revisions.clone(),
            Weak::new(),
        );
        assert!(shown.borrow().is_none());
    }
}
