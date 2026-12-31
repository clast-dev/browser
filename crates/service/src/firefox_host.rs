//! Firefox workspaces: a hosted workspace whose host is a process the
//! service starts itself. `clast-browser firefox-host` runs the pinned
//! Firefox (`docs/firefox.md`) and serves the workspace's calls over the
//! ordinary host connection ([`clast_browser_sdk::host`]); the service stays
//! the one authority for tab ids, revisions and notes, as for any host.
//!
//! The host's end is [`run`]; the service's is [`Launcher`] and
//! [`HostProcess`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use clast_browser_engine::{
    Area as EngineArea, Capability, Chord, Context, DOWNLOAD_STARTED, Dialog,
    DialogKind as EngineDialogKind, Driven, Engine, EngineError, FileActivity, FileOutcome,
    TabEventKind, TabId, TabInfo,
};
use clast_browser_engine_firefox::{
    CAPABILITIES, Firefox, FirefoxContext, Status, ensure_firefox, remove_profile,
};
use clast_browser_engine_hosted::{HostedContext, holds_its_tab};
use clast_browser_protocol::{
    AppAnswer, Area, Bounds, DialogKind, ErrorBody, ErrorCode, HostDialog, LoadState,
    NetworkRequest, monotonic_now_ms,
};
use clast_browser_sdk::host::{
    Host, HostCall, HostCalls, HostConsoleMessage, HostEvent, HostOp, HostResult, HostSender,
};
use futures_util::StreamExt as _;
use futures_util::future::try_join_all;
use futures_util::stream::FuturesUnordered;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::oneshot;

use crate::firefox_files::{Relay, Sink, Told as FilesTold};
use crate::lock;

/// How long a host gets to start Firefox and attach after installation.
pub(crate) const ATTACH_WITHIN: Duration = Duration::from_secs(60);
/// How long a host gets to exit after SIGTERM before it is killed.
const TERMINATE_WITHIN: Duration = Duration::from_secs(5);

/// How the service starts a Firefox workspace's host.
#[derive(Clone)]
pub(crate) struct Launcher {
    pub exe: PathBuf,
    pub socket: PathBuf,
    pub cache_dir: PathBuf,
    /// How long until a tab nobody uses goes to rest; never without.
    pub freeze_after: Option<Duration>,
}

/// A running host process. Dropping it ends the process: SIGTERM, then
/// SIGKILL, and the process is reaped.
pub(crate) struct HostProcess {
    kill: oneshot::Sender<()>,
    gone: oneshot::Receiver<()>,
    pub(crate) pid: u32,
    pub(crate) browser: Option<u32>,
}

impl HostProcess {
    /// Ends the process and waits until it is reaped.
    pub(crate) async fn end(self) {
        drop(self.kill);
        let _ = self.gone.await;
    }
}

impl Launcher {
    /// Starts the host for the workspace whose host token is `token`.
    /// Returns its process handle and the pipe carrying its install status.
    /// `exited` runs once the process is gone, however it ended; `runs` is
    /// held until its profile is gone too.
    pub(crate) async fn spawn(
        &self,
        token: &str,
        exited: impl FnOnce() + Send + 'static,
        runs: tokio::sync::OwnedRwLockReadGuard<()>,
    ) -> std::io::Result<(HostProcess, ChildStdout)> {
        let tag = format!("-{}", &crate::random_hex()[..16]);
        let freeze_after = self.freeze_after.map(|idle| idle.as_millis().to_string());
        let mut child = Command::new(&self.exe)
            .arg("firefox-host")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--cache-dir")
            .arg(&self.cache_dir)
            .arg("--profile-tag")
            .arg(&tag)
            .args(freeze_after.iter().flat_map(|ms| ["--freeze-after", ms]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // The token goes over stdin, not argv or the environment, so no
        // process list shows it and Firefox does not inherit it.
        let mut stdin = child.stdin.take().expect("piped");
        let sent = stdin.write_all(format!("{token}\n").as_bytes()).await;
        drop(stdin);
        if let Err(e) = sent {
            let _ = child.kill().await;
            return Err(e);
        }
        let output = child.stdout.take().expect("piped");
        let (kill, killed) = oneshot::channel::<()>();
        let (reaped, gone) = oneshot::channel::<()>();
        let pid = child.id().expect("newly spawned host");
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                _ = killed => terminate(&mut child).await,
            }
            exited();
            drop(reaped);
            // A host that was killed could not.
            let removed = tokio::task::spawn_blocking(move || remove_profile(&tag)).await;
            if let Ok(Err(e)) = removed {
                eprintln!("clast-browserd: a Firefox profile stays in the temporary folder: {e}");
            }
            drop(runs);
        });
        Ok((
            HostProcess {
                kill,
                gone,
                pid,
                browser: None,
            },
            output,
        ))
    }
}

pub(crate) async fn wait_for_start(
    output: impl AsyncRead + Unpin,
    hosted: &HostedContext,
    exited: &AtomicBool,
    within: Duration,
) -> Result<Option<u32>, ErrorBody> {
    let mut status = String::new();
    let mut pipe = BufReader::new(output);
    pipe.read_line(&mut status).await.map_err(|e| {
        crate::err(
            ErrorCode::Engine,
            &format!("read Firefox install status: {e}"),
        )
    })?;
    match status.trim_end() {
        "installed" => {}
        "" => {
            return Err(crate::err(
                ErrorCode::Engine,
                "the Firefox host exited during installation; the service log says why",
            ));
        }
        reason => return Err(crate::err(ErrorCode::Engine, reason)),
    }

    tokio::time::timeout(within, async {
        while hosted.engine().is_none() {
            if exited.load(Ordering::SeqCst) {
                let why = "the Firefox host exited before it attached; the service log says why";
                return Err(crate::err(ErrorCode::Engine, why));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The host writes its child's PID before attaching. Missing
        // telemetry must not hold up an otherwise working workspace.
        let mut line = String::new();
        let pid = match tokio::time::timeout(Duration::from_millis(100), pipe.read_line(&mut line))
            .await
        {
            Ok(Ok(_)) => line.trim().parse::<u32>().ok().filter(|pid| *pid > 1),
            _ => None,
        };
        Ok(pid)
    })
    .await
    .map_err(|_| {
        crate::err(
            ErrorCode::Timeout,
            "the Firefox host did not attach in time",
        )
    })?
}

/// SIGTERM, so the host stops Firefox itself; SIGKILL after a grace.
async fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: kill(2) on a process this task has not yet reaped.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
    if tokio::time::timeout(TERMINATE_WITHIN, child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

/// `clast-browser firefox-host`: runs Firefox for the workspace whose host
/// token arrives on stdin, until the service hangs up or Firefox exits.
pub(crate) async fn run(
    socket: &Path,
    cache_dir: PathBuf,
    profile_tag: &str,
    freeze_after: Option<Duration>,
) -> Result<(), String> {
    let mut token = String::new();
    std::io::stdin()
        .read_line(&mut token)
        .map_err(|e| format!("host token: {e}"))?;
    let token = token.trim();
    // This process owns installation. Its stdout is a private startup pipe
    // to the service, and Firefox does not inherit it.
    let installed = ensure_firefox(&cache_dir).map_err(|e| format!("install Firefox: {e}"));
    let status = installed
        .as_ref()
        .map_or_else(String::as_str, |_| "installed");
    {
        let mut output = std::io::stdout().lock();
        writeln!(output, "{status}")
            .and_then(|()| output.flush())
            .map_err(|e| format!("send Firefox install status: {e}"))?;
    }
    let exe = installed?;
    // Handled before there is a profile, which the signal would leave behind.
    let terminated = crate::daemon::terminated().map_err(|e| format!("signal handler: {e}"))?;
    let mut stopped = pin!(async {
        tokio::select! {
            () = terminated => {}
            // A terminal sends it to the service and to its hosts.
            _ = tokio::signal::ctrl_c() => {}
        }
    });
    let start = std::time::Instant::now();
    let firefox = Firefox::launch_unless(&exe, profile_tag, stopped.as_mut())
        .await
        .map_err(|e| format!("start firefox: {e}"))?;
    let ended = {
        let mut hosting = pin!(host(&firefox, socket, token, freeze_after, start));
        let ended = tokio::select! {
            ended = &mut hosting => ended,
            () = exit(&firefox) => Err("firefox exited".to_owned()),
            () = stopped => Ok(()),
        };
        firefox.stop_saves().await;
        ended
    };
    firefox.close().await;
    ended
}

/// Attaches `firefox` as the host of the workspace `token` is for and serves
/// it until the service hangs up.
async fn host(
    firefox: &Firefox,
    socket: &Path,
    token: &str,
    freeze_after: Option<Duration>,
    start: std::time::Instant,
) -> Result<(), String> {
    let context = firefox
        .create_context()
        .await
        .map_err(|e| format!("firefox context: {e}"))?;
    let mut names: Vec<&str> = CAPABILITIES.iter().map(|c| c.name()).collect();
    // [`Lanes`]: the service keeps a change that would wait here.
    names.push("tab_order");
    if freeze_after.is_some() {
        names.push("freeze");
    }
    // The service owns this private pipe. Report only the parent we launched.
    writeln!(
        std::io::stdout().lock(),
        "{}",
        firefox.pid().unwrap_or_default()
    )
    .map_err(|e| format!("send Firefox pid: {e}"))?;
    let (calls, sender) = Host::connect(socket, token, "firefox", &names)
        .await
        .map_err(|e| format!("attach: {e}"))?;
    eprintln!(
        "clast-browser firefox-host: started and attached in {:.2?}",
        start.elapsed()
    );
    let (files, asked) = Relay::new();
    context.set_app_requests(std::sync::Arc::new(Sink(files.clone())));
    let session = Session {
        context,
        files,
        events: tokio::sync::Mutex::new(sender.clone()),
        sender,
        tabs: Default::default(),
        closes: Default::default(),
        driven: Default::default(),
    };
    // Side by side: none of them waits for a page another one reads.
    tokio::select! {
        ended = session.serve(calls) => ended.map_err(|e| e.to_string()),
        ended = session.look_for_tabs() => ended.map_err(|e| e.to_string()),
        ended = session.tell_changes() => ended.map_err(|e| e.to_string()),
        ended = session.tell_files(asked) => ended.map_err(|e| e.to_string()),
        () = session.freeze_idle(freeze_after) => unreachable!("runs until dropped"),
    }
}

async fn exit(firefox: &Firefox) {
    let mut watch = tokio::time::interval(Duration::from_millis(250));
    while !firefox.exited() {
        watch.tick().await;
    }
}

/// How long before a call's deadline the host stops waiting for Firefox, so
/// its reply still reaches the service in time.
const REPLY_MARGIN: Duration = Duration::from_millis(500);

/// How often the host looks for tabs a page opened or closed on its own.
const POPUP_POLL: Duration = Duration::from_millis(500);

/// Polls that re-read a tab discovery found, while it loads.
const REFRESHES: u8 = 20;

/// How long one new tab's title read may take during discovery.
const PUBLISH_WITHIN: Duration = Duration::from_secs(1);
/// The same while a person drives a tab, whose input and frames wait for it.
const PUBLISH_DRIVEN: Duration = Duration::from_millis(50);
/// How long after their last input a person counts as driving.
const DRIVING: Duration = Duration::from_secs(5);

/// How long `call` may run: until the earliest of its deadlines (from
/// receipt, on the shared monotonic clock, on the wall clock), so time it
/// spent unread behind another call counts, less [`REPLY_MARGIN`].
fn budget(call: &HostCall) -> Duration {
    let mut left = Duration::from_millis(call.remaining_ms).saturating_sub(call.received.elapsed());
    if let (Some(deadline), Some(now)) = (call.deadline_mono_ms, monotonic_now_ms()) {
        left = left.min(Duration::from_millis(deadline.saturating_sub(now)));
    }
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    left = left.min(Duration::from_millis(
        call.deadline_unix_ms.saturating_sub(wall),
    ));
    left.saturating_sub(REPLY_MARGIN)
}

/// What the service was last told of a tab.
struct Seen {
    url: String,
    /// `None` until the page answered with it.
    title: Option<String>,
    revision: u64,
}

struct Tab {
    page: TabId,
    seen: Option<Seen>,
    /// How many reads of the page were started, and the last one that
    /// answered with a title: an answer that comes after a newer one is old.
    reads: u64,
    titled: u64,
    /// How many open dialogs the service was told of.
    dialogs: u64,
    /// Reads discovery still owes it while it loads.
    refreshes: u8,
    told: Told,
    /// Its first page has not loaded. An address that is a download leaves no
    /// tab then, so nobody is asked about it.
    opening: bool,
}

/// What the service was last told of a tab beside its document.
#[derive(Clone, Default, PartialEq)]
struct Told {
    /// The number of the open dialog.
    dialog: Option<u64>,
    opening: Option<String>,
    unfinished: bool,
    crashed: bool,
}

impl Told {
    fn of(status: &Status) -> Self {
        Self {
            dialog: status.dialog.as_ref().map(|(id, _)| *id),
            opening: status.opening.clone(),
            unfinished: status.unfinished,
            crashed: status.crashed,
        }
    }
}

/// The tabs with a call that runs, each with the calls that wait for it: a
/// tab's calls run in the order they came, one at a time, and no tab waits for
/// another's. Only a close goes before the calls that wait: they find no tab.
#[derive(Default)]
struct Lanes(HashMap<String, VecDeque<HostCall>>);

impl Lanes {
    /// Returns `call` if it can start now; otherwise it waits.
    fn arrived(&mut self, call: HostCall) -> Option<HostCall> {
        if let Some(waiting) = self.0.get_mut(&call.tab) {
            match call.call {
                HostOp::CloseTab => waiting.push_front(call),
                _ => waiting.push_back(call),
            }
            return None;
        }
        self.0.insert(call.tab.clone(), VecDeque::new());
        Some(call)
    }

    /// The call of `tab` that starts once the one before it is done.
    fn next(&mut self, tab: &str) -> Option<HostCall> {
        let next = self.0.get_mut(tab)?.pop_front();
        if next.is_none() {
            self.0.remove(tab);
        }
        next
    }
}

/// What the host knows of its tabs: host tab id (the service's) to Firefox tab.
#[derive(Default)]
struct Tabs {
    open: HashMap<String, Tab>,
    /// Popups announced so far; names the next one `p<n>`.
    popups: u64,
    /// The tabs a call closes, from its arrival until it is answered.
    closing: HashSet<String>,
}

/// Lists its tab in [`Tabs::closing`].
struct Closing<'a>(&'a Session, &'a str);

impl<'a> Closing<'a> {
    fn new(session: &'a Session, tab: &'a str) -> Self {
        lock(&session.tabs).closing.insert(tab.to_owned());
        Self(session, tab)
    }
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        lock(&self.0.tabs).closing.remove(self.1);
    }
}

struct Session {
    context: FirefoxContext,
    files: std::sync::Arc<Relay>,
    sender: HostSender,
    /// Sends events. Held from reading what the service was told until it has
    /// heard the rest, so that calls that run at once tell nothing twice or in
    /// the wrong order. Never held while a page is read.
    events: tokio::sync::Mutex<HostSender>,
    /// A tab enters and leaves in the same step as in `context`, with no await
    /// between: [`Self::announce_popups`] takes one it finds only there for a
    /// popup.
    tabs: std::sync::Mutex<Tabs>,
    /// Woken when a call that closes a tab comes ([`Tabs::closing`]).
    closes: tokio::sync::Notify,
    /// When the last input for a person came. The popup it opened is announced
    /// once Firefox tells of it, which must not hold up their next one.
    driven: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl Session {
    /// Answers the service's calls until it hangs up.
    async fn serve(&self, mut calls: HostCalls) -> clast_browser_sdk::Result<()> {
        let mut lanes = Lanes::default();
        let mut running = FuturesUnordered::new();
        loop {
            let mut next = tokio::select! {
                call = calls.next_call() => match call? {
                    Some(call) => {
                        // About no tab, so neither waits for one.
                        match call.call {
                            HostOp::AppsAttached { attached } => {
                                self.files.set_attached(attached);
                                self.sender.reply(call.id, 0, Ok(HostResult::Done)).await?;
                                continue;
                            }
                            HostOp::AnswerAppRequest { request, answer } => {
                                self.files.answer(request, answer);
                                self.sender.reply(call.id, 0, Ok(HostResult::Done)).await?;
                                continue;
                            }
                            _ => {}
                        }
                        if matches!(call.call, HostOp::CloseTab) {
                            lock(&self.tabs).closing.insert(call.tab.clone());
                            self.closes.notify_waiters();
                        }
                        lanes.arrived(call)
                    }
                    None => return Ok(()),
                },
                Some(done) = running.next() => {
                    let held: Option<String> = done?;
                    held.and_then(|tab| lanes.next(&tab))
                }
            };
            while let Some(call) = next.take() {
                let holds = holds_its_tab(&call.call);
                if !holds {
                    next = lanes.next(&call.tab);
                }
                running.push(async move {
                    let tab = holds.then(|| call.tab.clone());
                    self.answer(call).await.map(|()| tab)
                });
            }
        }
    }

    async fn look_for_tabs(&self) -> clast_browser_sdk::Result<()> {
        let mut popups = tokio::time::interval(POPUP_POLL);
        loop {
            popups.tick().await;
            self.discover().await?;
            // A new tab is read as it loads, each time within its own bound: a
            // page that does not answer is left alone, and costs the others
            // nothing.
            let loading = self.names(|tab| tab.refreshes > 0);
            try_join_all(loading.iter().map(|name| self.refresh(name))).await?;
        }
    }

    /// Puts the tabs no call has used for `idle` to rest, until dropped. The
    /// service sends a `wake` for each tab that has to stay awake without calls.
    async fn freeze_idle(&self, idle: Option<Duration>) {
        let Some(idle) = idle else {
            return std::future::pending().await;
        };
        let mut tick = tokio::time::interval(crate::check_period(idle));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let _ = self.context.freeze_idle(idle).await;
        }
    }

    /// A page loads and opens dialogs and popups on its own, between calls.
    async fn tell_changes(&self) -> clast_browser_sdk::Result<()> {
        loop {
            self.context.changed().await;
            let events = self.events.lock().await;
            self.announce_popups(&events).await?;
            drop(events);
            self.publish_changes().await?;
        }
    }

    /// Tells what the pages ask of files, each question after the commit of the
    /// document that asks: the next commit ends it.
    async fn tell_files(&self, mut asked: FilesTold) -> clast_browser_sdk::Result<()> {
        while let Some((page, event)) = asked.recv().await {
            let question = match event {
                HostEvent::AppRequested { request, .. } => Some(request),
                _ => None,
            };
            if question.is_some_and(|request| !self.files.is_open(request)) {
                continue;
            }
            self.announce_popups(&*self.events.lock().await).await?;
            let name = self.names(|tab| tab.page == page).pop();
            // The open that began the download tells of it.
            let opens = name.as_ref().is_some_and(|name| {
                self.tab(name, |tab| tab.opening) == Some(true)
                    && self.status(name).is_some_and(|status| status.revision == 1)
            });
            let Some(request) = question else {
                if !opens {
                    // The number names the download of a tab that closed.
                    let name = name.unwrap_or_default();
                    self.events.lock().await.event(&name, event).await?;
                }
                continue;
            };
            let Some(name) = name.filter(|_| !opens) else {
                self.files.answer(request, AppAnswer::Refuse);
                continue;
            };
            let within = tokio::time::Instant::now() + self.publish_within();
            self.publish(&name, within).await?;
            let events = self.events.lock().await;
            if self.files.sends(request) {
                events.event(&name, event).await?;
            }
        }
        std::future::pending().await
    }

    /// The Firefox tab behind `tab`, while it is open.
    fn page(&self, tab: &str) -> Option<TabId> {
        Some(lock(&self.tabs).open.get(tab)?.page.clone())
    }

    /// What `read` finds of `tab`, while it is open.
    fn tab<T>(&self, tab: &str, read: impl FnOnce(&mut Tab) -> T) -> Option<T> {
        lock(&self.tabs).open.get_mut(tab).map(read)
    }

    async fn answer(&self, call: HostCall) -> clast_browser_sdk::Result<()> {
        // Answered within the call's own deadline, even when Firefox takes
        // longer (a page still loading): a host that stays silent past it
        // is dropped, and the workspace with it.
        // The call and the state it publishes share one budget.
        let deadline = tokio::time::Instant::now() + budget(&call);
        let closes = matches!(call.call, HostOp::CloseTab);
        let _closing = closes.then(|| Closing::new(self, &call.tab));
        let dialogs = self.tab(&call.tab, |tab| tab.dialogs).unwrap_or_default();
        let run = async {
            match call.call {
                HostOp::OpenTab { .. } => tokio::select! {
                    opened = self.run(&call) => opened,
                    () = self.closes(&call.tab) => Err(EngineError::UnknownTab(call.tab.clone())),
                },
                _ => self.run(&call).await,
            }
        };
        let mut result = match tokio::time::timeout_at(deadline, run).await {
            Ok(result) => result,
            Err(_) => Err(EngineError::Timeout(format!(
                "Firefox did not finish within the call's {} ms",
                call.remaining_ms
            ))),
        };
        if matches!(call.call, HostOp::Click { .. } | HostOp::Press { .. }) {
            // A popup the input opened is announced before the reply. The next
            // poll reads its title.
            self.discover().await?;
        }
        // What the call changed reaches the service before its reply; when
        // the budget is spent, the next call publishes it.
        let publish_by = match call.call {
            // Done soon on a busy page too, whose title cannot be read.
            HostOp::PickCancel | HostOp::Wake => {
                deadline.min(tokio::time::Instant::now() + self.publish_within())
            }
            _ => deadline,
        };
        let revision = self.publish(&call.tab, publish_by).await?;
        self.publish_picks(&call.tab).await?;
        // A page that opened a dialog as it loaded is an open tab.
        let failed = matches!(&result, Err(e) if !matches!(e, EngineError::DialogOpened(_)));
        // The service reads the answer from the dialogs it was told of, so it
        // hears of one that is gone already too.
        if let Err(EngineError::DialogOpened(dialog)) = &result {
            let events = self.events.lock().await;
            let untold = |tab: &mut Tab| tab.told.dialog.is_none() && tab.dialogs == dialogs;
            if self.tab(&call.tab, untold) == Some(true) {
                // It is gone, so its number is none that a dialog can have: an
                // answer to it reaches no other.
                let dialog = host_dialog(dialog.clone(), 0);
                for event in [HostEvent::DialogOpened { dialog }, HostEvent::DialogClosed] {
                    events.event(&call.tab, event).await?;
                }
            }
        }
        // A screenshot can run beside the tab's close, and fails before the
        // close is answered. The service takes why the tab closed from the
        // first answer it gets, which has to be the close's.
        if !holds_its_tab(&call.call) && matches!(result, Err(EngineError::UnknownTab(_))) {
            while lock(&self.tabs).closing.contains(&call.tab) {
                if tokio::time::Instant::now() >= deadline {
                    result = Err(EngineError::Timeout("the tab is still closing".into()));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let (revision, outcome) = match result {
            Ok((result, captured)) => (captured.or(revision).unwrap_or(0), Ok(result)),
            Err(e @ EngineError::DialogOpen(_)) => {
                let refused = crate::error(e);
                return self.sender.refuse(call.id, 0, refused).await;
            }
            Err(e) => (0, Err(crate::error(e))),
        };
        self.sender.reply(call.id, revision, outcome).await?;
        // A failed open leaves no tab: the service forgot it with the error.
        if failed && matches!(call.call, HostOp::OpenTab { .. }) {
            let closing = self.close_page(&call.tab);
            let _ = tokio::time::timeout(Duration::from_secs(5), closing).await;
        }
        Ok(())
    }

    /// Returns once a call that closes `tab` has come.
    async fn closes(&self, tab: &str) {
        loop {
            let more = self.closes.notified();
            if lock(&self.tabs).closing.contains(tab) {
                return;
            }
            more.await;
        }
    }

    /// Closes the Firefox tab behind `tab`, if it is open.
    async fn close_page(&self, tab: &str) -> Result<(), EngineError> {
        let closed = lock(&self.tabs).open.remove(tab);
        match closed {
            Some(tab) => {
                self.files.closed(&tab.page);
                self.context.close_tab(&tab.page).await
            }
            None => Ok(()),
        }
    }

    /// Runs `call`; the revision is that of the page a read captured.
    async fn run(&self, call: &HostCall) -> Result<(HostResult, Option<u64>), EngineError> {
        if call.expired() {
            return Err(EngineError::HostUnavailable(
                "the call expired before it ran".into(),
            ));
        }
        match &call.call {
            HostOp::OpenTab { url } => {
                // Registered blank before it loads, so an open cut short by
                // the deadline still leaves a tab `answer` can close.
                let page = self.context.open_tab(None).await?;
                let tab = Tab {
                    page: page.clone(),
                    seen: None,
                    reads: 0,
                    titled: 0,
                    dialogs: 0,
                    refreshes: 0,
                    told: Told::default(),
                    opening: url.is_some(),
                };
                let old = lock(&self.tabs).open.insert(call.tab.clone(), tab);
                if let Some(old) = old {
                    let _ = self.context.close_tab(&old.page).await;
                }
                if let Some(url) = url {
                    let loaded = self.context.navigate(&page, url).await;
                    if matches!(loaded, Ok(()) | Err(EngineError::DialogOpened(_))) {
                        self.tab(&call.tab, |tab| tab.opening = false);
                    }
                    if let Err(EngineError::NavigationFailed(why)) = &loaded
                        && why == DOWNLOAD_STARTED
                    {
                        let refused = HostEvent::FileActivity {
                            activity: FileActivity::Download,
                            outcome: FileOutcome::Refused,
                            request: None,
                        };
                        let _ = self.events.lock().await.event(&call.tab, refused).await;
                    }
                    loaded?;
                }
                return Ok((HostResult::Done, None));
            }
            HostOp::CloseTab => {
                self.close_page(&call.tab).await?;
                return Ok((HostResult::Done, None));
            }
            _ => {}
        }
        let Some(page) = self.page(&call.tab) else {
            return Err(EngineError::UnknownTab(call.tab.clone()));
        };
        match call.call {
            HostOp::Drive { .. } => self.files.acts(&page, true),
            HostOp::Navigate { .. }
            | HostOp::Click { .. }
            | HostOp::Type { .. }
            | HostOp::Press { .. }
            | HostOp::Fill { .. }
            | HostOp::SelectOption { .. } => self.files.acts(&page, false),
            _ => {}
        }
        if let Some(expected) = call.revision
            && self.context.status(&page)?.revision != expected
        {
            return Err(EngineError::StaleRevision("the page changed".into()));
        }
        let ctx = &self.context;
        let mut captured = None;
        let result = match &call.call {
            HostOp::Navigate { url } => {
                ctx.navigate(&page, url).await.map(|()| HostResult::Done)?
            }
            HostOp::SetViewport { viewport } => {
                ctx.set_viewport(&page, *viewport).await?;
                HostResult::Done
            }
            HostOp::Snapshot {
                root,
                show_revealed_passwords,
            } => {
                let snapshot = match (show_revealed_passwords.unwrap_or_default(), root.as_deref())
                {
                    (true, root) => ctx.snapshot_with_revealed_passwords(&page, root).await?,
                    (false, Some(r)) => ctx.snapshot_root(&page, r).await?,
                    (false, None) => ctx.snapshot(&page).await?,
                };
                captured = Some(snapshot.revision);
                HostResult::Snapshot {
                    held: None,
                    url: snapshot.url,
                    content: snapshot.text,
                }
            }
            HostOp::Click { r#ref } => ctx.click(&page, r#ref).await.map(|()| HostResult::Done)?,
            HostOp::Type { r#ref, text } => {
                ctx.type_text(&page, r#ref, text).await?;
                HostResult::Done
            }
            HostOp::Press { r#ref, key } => {
                let key: Chord = key.parse().map_err(EngineError::Engine)?;
                ctx.press(&page, r#ref.as_deref(), &key).await?;
                HostResult::Done
            }
            HostOp::AnswerDialog {
                accept,
                text,
                dialog: Some(id),
            } => {
                ctx.answer_identified_dialog(&page, *id, *accept, text.as_deref())
                    .await?;
                HostResult::Done
            }
            HostOp::AnswerDialog { accept, text, .. } => {
                // The answer is for the dialog the service was told of, not
                // for one that replaced it since. It can answer before the
                // report that it was told is noted here.
                let telling = self.events.lock().await;
                let open = ctx.identified_dialog(&page).await?.map(|(id, _)| id);
                drop(telling);
                if self.tab(&call.tab, |tab| tab.told.dialog != open) != Some(false) {
                    return Err(EngineError::NoDialog(call.tab.clone()));
                }
                ctx.answer_dialog(&page, *accept, text.as_deref()).await?;
                HostResult::Done
            }
            HostOp::Drive {
                input,
                popups,
                undo,
                press,
            } => {
                *lock(&self.driven) = Some(tokio::time::Instant::now());
                let input =
                    crate::drive_input(input).map_err(|e| EngineError::Engine(e.message))?;
                let press = crate::engine_press(*press);
                let driven = match undo {
                    true => ctx.undo(&page, &input).await?,
                    false => ctx.drive_press(&page, &input, press, *popups).await?,
                };
                match driven {
                    Driven::Done => HostResult::Done,
                    Driven::Text(text) => HostResult::Text { text },
                    Driven::Popup(popup) => HostResult::Popup {
                        popup: crate::client_popup(popup),
                    },
                }
            }
            HostOp::Wake => ctx.wake(&page).await.map(|()| HostResult::Done)?,
            HostOp::PickStart { .. } => ctx.pick_start(&page).await.map(|()| HostResult::Done)?,
            HostOp::PickCancel => ctx.pick_cancel(&page).await.map(|()| HostResult::Done)?,
            // The ref is stale, not one of the next page, if that comes
            // before the answer is sent.
            HostOp::FindAnchor { anchor } => {
                captured = Some(ctx.status(&page)?.revision);
                HostResult::Found {
                    r#ref: ctx.find_anchor(&page, anchor).await?,
                    more: false,
                }
            }
            HostOp::LookupAnchor { anchor } => {
                captured = Some(ctx.status(&page)?.revision);
                HostResult::AnchorMatch {
                    outcome: ctx.lookup_anchor(&page, anchor).await?,
                }
            }
            HostOp::Viewport => {
                let [width, height] = ctx.viewport(&page).await?;
                HostResult::Viewport { width, height }
            }
            HostOp::Fill { r#ref, text } => HostResult::Filled {
                value: ctx.fill(&page, r#ref, text).await?,
            },
            HostOp::SelectOption { r#ref, option } => {
                let selected = ctx.select_option(&page, r#ref, option).await?;
                HostResult::Selected {
                    value: selected.value,
                    label: selected.label,
                }
            }
            HostOp::Screenshot { area } => {
                let area = match area {
                    Area::Viewport => EngineArea::Viewport,
                    Area::FullPage => EngineArea::FullPage,
                    Area::Element(r) => EngineArea::Element(r.clone()),
                    Area::Recording(r) => EngineArea::Recording(r.clone()),
                };
                let shot = ctx.screenshot(&page, &area).await?;
                captured = Some(shot.revision);
                HostResult::Screenshot {
                    png_base64: base64::engine::general_purpose::STANDARD.encode(shot.png),
                    element: None,
                    geometry: None,
                }
            }
            HostOp::Console => {
                let log = ctx.console(&page).await?;
                HostResult::Console {
                    messages: log
                        .entries
                        .into_iter()
                        .map(|m| HostConsoleMessage {
                            level: crate::level(m.level),
                            text: m.text,
                            url: m.url,
                        })
                        .collect(),
                    missed_events: log.missed_events,
                }
            }
            HostOp::Network => {
                let log = ctx.network(&page).await?;
                HostResult::Network {
                    requests: log
                        .entries
                        .into_iter()
                        .map(|r| NetworkRequest {
                            id: r.id,
                            method: r.method,
                            url: r.url,
                            resource_type: r.resource_type,
                            status: r.status,
                            mime_type: r.mime_type,
                            failure: r.failure,
                            script: None,
                            messages: None,
                        })
                        .collect(),
                    missed_events: log.missed_events,
                }
            }
            other => return Err(EngineError::Unsupported(missing(other))),
        };
        Ok((result, captured))
    }

    /// Tells the service about tabs a page opened on its own (a popup, as a
    /// tab named `p<n>`) and tabs that closed without a call.
    async fn discover(&self) -> clast_browser_sdk::Result<()> {
        // Membership comes from the engine's tracked tabs, with no page
        // script: a page that never answers cannot hide another's close or
        // popup, or hold up the call that looks.
        let listed = self.context.tab_ids();
        let gone = self.names(|tab| !listed.contains(&tab.page));
        let events = self.events.lock().await;
        for name in gone {
            self.close(&events, &name).await?;
        }
        self.announce_popups(&events).await
    }

    /// The names of the tabs `wanted` accepts.
    fn names(&self, wanted: impl Fn(&Tab) -> bool) -> Vec<String> {
        lock(&self.tabs)
            .open
            .iter()
            .filter(|(_, tab)| wanted(tab))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Tells the service a tab is gone. Popups not yet announced are
    /// announced first, while the closing tab still has its name: a page
    /// that opens a tab and closes at once is that tab's opener.
    async fn close(&self, events: &HostSender, name: &str) -> clast_browser_sdk::Result<()> {
        self.announce_popups(events).await?;
        let closed = lock(&self.tabs).open.remove(name);
        if let Some(tab) = closed {
            self.files.closed(&tab.page);
            events.event(name, HostEvent::Closed).await?;
        }
        Ok(())
    }

    /// Announces each tab a page opened that the service has not been told
    /// of, as `p<n>`, naming its opener when that tab is still known.
    async fn announce_popups(&self, events: &HostSender) -> clast_browser_sdk::Result<()> {
        while let Some((name, opener)) = self.name_popup() {
            events.event(&name, HostEvent::Opened { opener }).await?;
        }
        Ok(())
    }

    /// Names the first tab that has no name yet; its name and its opener's.
    fn name_popup(&self) -> Option<(String, Option<String>)> {
        let mut tabs = lock(&self.tabs);
        let named = |page: &TabId| {
            let mut open = tabs.open.iter();
            open.find(|(_, tab)| tab.page == *page)
                .map(|(name, _)| name.clone())
        };
        // Listed in the order they opened, so an opener that is a popup
        // itself already has its name.
        let listed = self.context.tab_ids();
        let page = listed.into_iter().find(|page| named(page).is_none())?;
        let opener = self.context.opener(&page).and_then(|page| named(&page));
        tabs.popups += 1;
        let name = format!("p{}", tabs.popups);
        let tab = Tab {
            page,
            seen: None,
            reads: 0,
            titled: 0,
            dialogs: 0,
            refreshes: REFRESHES,
            told: Told::default(),
            opening: false,
        };
        tabs.open.insert(name.clone(), tab);
        Some((name, opener))
    }

    /// One more read of a tab discovery found, until it has loaded.
    async fn refresh(&self, name: &str) -> clast_browser_sdk::Result<()> {
        let within = tokio::time::Instant::now() + self.publish_within();
        // Another reader can have ended them since the poll listed the tab.
        self.tab(name, |tab| tab.refreshes = tab.refreshes.saturating_sub(1));
        // `publish` bounds its own read by `within`. A read that was not
        // ready, too slow, or still on about:blank leaves the retries for
        // the next poll; done only once the service has heard the loaded page.
        self.publish(name, within).await?;
        self.tab(name, |tab| {
            let loaded = |s: &Seen| s.url != "about:blank" && s.title.is_some();
            if tab.seen.as_ref().is_some_and(loaded) {
                tab.refreshes = 0;
            }
        });
        Ok(())
    }

    /// Tells the service about each tab that changed without a call.
    async fn publish_changes(&self) -> clast_browser_sdk::Result<()> {
        let names = self.names(|_| true);
        try_join_all(names.iter().map(|name| self.publish_change(name))).await?;
        Ok(())
    }

    async fn publish_change(&self, name: &str) -> clast_browser_sdk::Result<()> {
        let Some(status) = self.status(name) else {
            return Ok(());
        };
        let news = self.tab(name, |tab| {
            tab.told != Told::of(&status)
                || tab.seen.as_ref().map(|s| s.revision) != Some(status.revision)
        });
        if news == Some(true) {
            let within = tokio::time::Instant::now() + self.publish_within();
            self.publish(name, within).await?;
        }
        self.publish_picks(name).await
    }

    /// Tells the service how the tab's picks ended.
    async fn publish_picks(&self, name: &str) -> clast_browser_sdk::Result<()> {
        let events = self.events.lock().await;
        let Some(page) = self.page(name) else {
            return Ok(());
        };
        for end in self.context.pick_ends(&page).unwrap_or_default() {
            let event = match end {
                TabEventKind::Picked {
                    r#ref,
                    bounds: b,
                    revision,
                    anchor,
                    extend,
                    in_row,
                } => HostEvent::Picked {
                    r#ref,
                    bounds: Bounds {
                        x: b.x,
                        y: b.y,
                        width: b.width,
                        height: b.height,
                    },
                    revision,
                    anchor,
                    extend,
                    in_row,
                },
                _ => HostEvent::PickCancelled,
            };
            events.event(name, event).await?;
        }
        Ok(())
    }

    fn status(&self, tab: &str) -> Option<Status> {
        self.context.status(&self.page(tab)?).ok()
    }

    /// Tells the service what changed in `tab` since it last heard: a new
    /// document, a URL or title, its dialog, what it loads, or that Firefox
    /// closed it. Returns the tab's revision, or `None` when it is gone.
    async fn publish(
        &self,
        tab: &str,
        deadline: tokio::time::Instant,
    ) -> clast_browser_sdk::Result<Option<u64>> {
        let events = self.events.lock().await;
        self.publish_closed_dialog(&events, tab).await?;
        drop(events);
        let Some((page, turn)) = self.tab(tab, |open| {
            open.reads += 1;
            (open.page.clone(), open.reads)
        }) else {
            return Ok(None);
        };
        // Only the read is bounded: an event cut off mid-write would break
        // the host's line protocol. A close waits for no page that hangs.
        let read = async {
            tokio::select! {
                read = self.context.tab_info(&page) => read,
                () = self.closes(tab) => Err(EngineError::Timeout("the tab is closing".into())),
            }
        };
        let read = tokio::time::timeout_at(deadline, read).await;
        let events = self.events.lock().await;
        self.publish_closed_dialog(&events, tab).await?;
        let read = read.unwrap_or_else(|_| Err(EngineError::Timeout("the title".into())));
        let revision = self.publish_page(&events, tab, turn, read).await?;
        let Some(status) = self.status(tab) else {
            return Ok(revision);
        };
        // The rest is about a document the service has not heard of yet.
        if revision != Some(status.revision) {
            return Ok(revision);
        }
        let Some(told) = self.tab(tab, |open| open.told.clone()) else {
            return Ok(revision);
        };
        let now = Told::of(&status);
        if told.opening != now.opening {
            let event = match (&now.opening, told.opening) {
                (Some(url), _) => HostEvent::NavigationStarted { url: url.clone() },
                (None, url) => HostEvent::NavigationFailed {
                    url: url.unwrap_or_default(),
                },
            };
            events.event(tab, event).await?;
            self.tab(tab, |open| open.told.opening = now.opening);
        }
        if told.unfinished && !now.unfinished {
            let state = LoadState::Complete;
            events.event(tab, HostEvent::LoadState { state }).await?;
            self.tab(tab, |open| open.told.unfinished = false);
        }
        if now.crashed && !told.crashed {
            events.event(tab, HostEvent::Crashed).await?;
            self.tab(tab, |open| open.told.crashed = true);
        }
        if told.dialog.is_none()
            && let Some((id, dialog)) = status.dialog
        {
            let dialog = host_dialog(dialog, id);
            events
                .event(tab, HostEvent::DialogOpened { dialog })
                .await?;
            self.tab(tab, |open| {
                open.told.dialog = Some(id);
                open.dialogs += 1;
            });
        }
        Ok(revision)
    }

    /// Tells the service that the dialog it knows of is gone. A new document
    /// ends the dialog of the one before, so it is told between the two
    /// dialogs.
    async fn publish_closed_dialog(
        &self,
        events: &HostSender,
        tab: &str,
    ) -> clast_browser_sdk::Result<()> {
        if let Some(Some(told)) = self.tab(tab, |open| open.told.dialog)
            && let Some(status) = self.status(tab)
            && Told::of(&status).dialog != Some(told)
        {
            events.event(tab, HostEvent::DialogClosed).await?;
            self.tab(tab, |open| open.told.dialog = None);
        }
        Ok(())
    }

    /// How long a read of a tab may take that no call waits for.
    fn publish_within(&self) -> Duration {
        match *lock(&self.driven) {
            Some(at) if at.elapsed() < DRIVING => PUBLISH_DRIVEN,
            _ => PUBLISH_WITHIN,
        }
    }

    /// [`Self::publish`] for the tab's document, address and title.
    async fn publish_page(
        &self,
        events: &HostSender,
        tab: &str,
        turn: u64,
        read: Result<TabInfo, EngineError>,
    ) -> clast_browser_sdk::Result<Option<u64>> {
        let Some(page) = self.page(tab) else {
            return Ok(None);
        };
        let gone = matches!(read, Err(EngineError::UnknownTab(_)));
        let Some(status) = self.context.status(&page).ok().filter(|_| !gone) else {
            self.close(events, tab).await?;
            return Ok(None);
        };
        let told = self.tab(tab, |open| open.seen.as_ref().map(|s| s.revision));
        let told = told.flatten();
        // Without an answer, or with one of the document before, the title
        // waits for a later read; a new document is told all the same.
        let title = read
            .ok()
            .filter(|info| info.revision == status.revision && !status.crashed)
            .filter(|_| {
                let newest = |open: &mut Tab| {
                    let newer = turn > open.titled;
                    open.titled = open.titled.max(turn);
                    newer
                };
                self.tab(tab, newest) == Some(true)
            })
            .map(|info| info.title);
        if title.is_none() {
            // The address a page took before it crashed is told all the same.
            if told == Some(status.revision) && !status.crashed {
                return Ok(told);
            }
            if !status.crashed {
                self.tab(tab, |open| open.refreshes = REFRESHES);
            }
        }
        let now = Seen {
            url: status.url,
            title,
            revision: status.revision,
        };
        let unfinished = status.unfinished;
        let revision = now.revision;
        let previous = self.tab(tab, |open| open.seen.take()).flatten();
        if previous.as_ref().is_none_or(|p| p.revision != now.revision) {
            let committed = HostEvent::Committed {
                url: now.url.clone(),
                revision_hint: now.revision,
                can_go_back: false,
                can_go_forward: false,
                initiator: None,
            };
            events.event(tab, committed).await?;
            let state = match unfinished {
                true => LoadState::Loading,
                false => LoadState::Complete,
            };
            events.event(tab, HostEvent::LoadState { state }).await?;
            self.tab(tab, |open| {
                open.told.opening = None;
                open.told.unfinished = unfinished;
                open.told.crashed = false;
            });
        } else if previous.as_ref().is_some_and(|p| p.url != now.url) {
            let moved = HostEvent::UrlChanged {
                url: now.url.clone(),
                can_go_back: None,
                can_go_forward: None,
            };
            events.event(tab, moved).await?;
        }
        if let Some(title) = &now.title
            && previous.as_ref().is_none_or(|p| p.title != now.title)
        {
            let title = HostEvent::Title {
                url: now.url.clone(),
                title: title.clone(),
            };
            events.event(tab, title).await?;
        }
        // Recorded once every event is out; a send that failed leaves the
        // tab unrecorded, so the next call sends them all again.
        self.tab(tab, |open| open.seen = Some(now));
        Ok(Some(revision))
    }
}

fn host_dialog(dialog: Dialog, id: u64) -> HostDialog {
    HostDialog {
        id: Some(id),
        kind: match dialog.kind {
            EngineDialogKind::Alert => DialogKind::Alert,
            EngineDialogKind::Confirm => DialogKind::Confirm,
            EngineDialogKind::Prompt => DialogKind::Prompt,
            EngineDialogKind::BeforeUnload => DialogKind::BeforeUnload,
        },
        message: dialog.message,
        default_prompt: dialog.default_prompt,
        url: Some(dialog.url),
    }
}

/// The capability an operation this host does not run belongs to.
fn missing(op: &HostOp) -> Capability {
    match op {
        HostOp::Back | HostOp::Forward | HostOp::Reload | HostOp::Stop => Capability::History,
        HostOp::Paste { .. } => Capability::Paste,
        HostOp::UploadChunk { .. } | HostOp::Upload { .. } | HostOp::UploadDiscard { .. } => {
            Capability::Upload
        }
        HostOp::SetMarkers { .. } => Capability::Markers,
        HostOp::SetOverlay { .. } | HostOp::ClearOverlay { .. } => Capability::Overlay,
        HostOp::Locate { .. } | HostOp::IsVisible { .. } => Capability::Locate,
        HostOp::Describe { .. } => Capability::Describe,
        HostOp::Inspect { .. } => Capability::Inspect,
        HostOp::SelectTab => Capability::SelectTab,
        HostOp::KeyDown { .. } | HostOp::KeyUp { .. } | HostOp::ReleaseKeys => Capability::KeyHold,
        _ => Capability::Pointer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tabs_calls_start_in_order_and_wait_for_no_other_tab() {
        let call = |id, tab: &str| HostCall {
            id,
            tab: tab.into(),
            revision: None,
            deadline_unix_ms: u64::MAX,
            remaining_ms: 30_000,
            received: std::time::Instant::now(),
            deadline_mono_ms: None,
            grant: None,
            call: HostOp::PickCancel,
        };
        let id = |call: Option<HostCall>| call.map(|call| call.id);
        let mut lanes = Lanes::default();
        assert_eq!(id(lanes.arrived(call(1, "a"))), Some(1));
        assert_eq!(id(lanes.arrived(call(2, "a"))), None);
        assert_eq!(id(lanes.arrived(call(3, "a"))), None);
        assert_eq!(id(lanes.arrived(call(4, "b"))), Some(4));

        assert_eq!(id(lanes.next("a")), Some(2));
        assert_eq!(id(lanes.arrived(call(5, "a"))), None);
        assert_eq!(id(lanes.next("a")), Some(3));
        assert_eq!(id(lanes.next("a")), Some(5));
        assert_eq!(id(lanes.next("a")), None);
        assert_eq!(id(lanes.arrived(call(6, "a"))), Some(6));

        // The service sends one early when the open under way was cut off.
        let close = HostCall {
            call: HostOp::CloseTab,
            ..call(8, "a")
        };
        assert_eq!(id(lanes.arrived(call(7, "a"))), None);
        assert_eq!(id(lanes.arrived(close)), None);
        assert_eq!(id(lanes.next("a")), Some(8));
        assert_eq!(id(lanes.next("a")), Some(7));
    }

    #[tokio::test]
    async fn a_workspace_opens_after_an_install_longer_than_its_attach_budget() {
        let (output, mut host) = tokio::io::duplex(128);
        let hosted = HostedContext::new(Default::default());
        let exited = AtomicBool::new(false);
        let within = Duration::from_millis(250);
        let mut opening = std::pin::pin!(wait_for_start(output, &hosted, &exited, within));
        tokio::select! {
            biased;
            result = &mut opening => panic!("workspace replied during installation: {result:?}"),
            () = tokio::time::sleep(within * 2) => {}
        }
        host.write_all(b"installed\n1234\n").await.unwrap();
        let _session = hosted.attach("firefox", &[]).unwrap();
        assert_eq!(opening.await.unwrap(), Some(1234));
    }

    #[tokio::test]
    async fn an_installed_host_still_has_a_deadline_to_attach() {
        let hosted = HostedContext::new(Default::default());
        let error = wait_for_start(
            &b"installed\n"[..],
            &hosted,
            &AtomicBool::new(false),
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Timeout);
    }

    #[tokio::test]
    async fn the_install_failure_reaches_the_workspace_caller() {
        let (output, mut host) = tokio::io::duplex(128);
        let reason = "Firefox download: connection refused";
        host.write_all(format!("{reason}\n").as_bytes())
            .await
            .unwrap();
        let hosted = HostedContext::new(Default::default());
        let error = wait_for_start(
            output,
            &hosted,
            &AtomicBool::new(false),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Engine);
        assert_eq!(error.message, reason);
    }
}
