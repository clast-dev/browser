//! Firefox workspaces: a hosted workspace whose host is a process the
//! service starts itself. `clast-browser firefox-host` runs the pinned
//! Firefox (`docs/firefox.md`) and serves the workspace's calls over the
//! ordinary host connection ([`clast_browser_sdk::host`]); the service stays
//! the one authority for tab ids, revisions and notes, as for any host.
//!
//! The host's end is [`run`]; the service's is [`Launcher`] and
//! [`HostProcess`].

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use clast_browser_engine::{
    Area as EngineArea, Capability, Chord, Context, Dialog, DialogKind as EngineDialogKind, Driven,
    Engine, EngineError, TabEventKind, TabId,
};
use clast_browser_engine_firefox::{CAPABILITIES, Firefox, FirefoxContext, Status, ensure_firefox};
use clast_browser_engine_hosted::HostedContext;
use clast_browser_protocol::{
    Area, Bounds, DialogKind, ErrorBody, ErrorCode, HostDialog, LoadState, NetworkRequest,
    monotonic_now_ms,
};
use clast_browser_sdk::host::{
    Host, HostCall, HostConsoleMessage, HostEvent, HostOp, HostResult, HostSender,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::oneshot;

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
    /// `exited` runs once the process is gone, however it ended.
    pub(crate) async fn spawn(
        &self,
        token: &str,
        exited: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<(HostProcess, ChildStdout)> {
        let mut child = Command::new(&self.exe)
            .arg("firefox-host")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--cache-dir")
            .arg(&self.cache_dir)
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
pub(crate) async fn run(socket: &Path, cache_dir: PathBuf) -> Result<(), String> {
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
    let start = std::time::Instant::now();
    let firefox = Firefox::launch(&exe)
        .await
        .map_err(|e| format!("start firefox: {e}"))?;
    let context = firefox
        .create_context()
        .await
        .map_err(|e| format!("firefox context: {e}"))?;
    let names: Vec<&str> = CAPABILITIES.iter().map(|c| c.name()).collect();
    // The service owns this private pipe. Report only the parent we launched.
    writeln!(
        std::io::stdout().lock(),
        "{}",
        firefox.pid().unwrap_or_default()
    )
    .map_err(|e| format!("send Firefox pid: {e}"))?;
    let (mut calls, sender) = Host::connect(socket, token, "firefox", &names)
        .await
        .map_err(|e| format!("attach: {e}"))?;
    eprintln!(
        "clast-browser firefox-host: started and attached in {:.2?}",
        start.elapsed()
    );
    let mut session = Session {
        context,
        sender,
        tabs: HashMap::new(),
        popups: 0,
        driven: None,
    };
    let terminated = crate::daemon::terminated().map_err(|e| format!("signal handler: {e}"))?;
    let mut terminated = std::pin::pin!(terminated);
    let mut watch = tokio::time::interval(Duration::from_millis(250));
    let mut popups = tokio::time::interval(POPUP_POLL);
    let ended = loop {
        tokio::select! {
            call = calls.next_call() => match call.map_err(|e| e.to_string())? {
                Some(call) => session.answer(call).await.map_err(|e| e.to_string())?,
                None => break Ok(()),
            },
            _ = watch.tick() => if firefox.exited() {
                break Err("firefox exited".to_owned());
            },
            _ = popups.tick() => {
                let within = tokio::time::Instant::now() + DISCOVER_WITHIN;
                session.discover(within).await.map_err(|e| e.to_string())?;
            }
            // A page loads and opens dialogs on its own, between calls.
            () = session.context.changed() => {
                session.publish_changes().await.map_err(|e| e.to_string())?;
            }
            () = &mut terminated => break Ok(()),
        }
    };
    // Stops Firefox: its process ends with the engine, whose kill task needs
    // the runtime a moment longer.
    drop(session);
    drop(firefox);
    tokio::time::sleep(Duration::from_millis(300)).await;
    ended
}

/// How long before a call's deadline the host stops waiting for Firefox, so
/// its reply still reaches the service in time.
const REPLY_MARGIN: Duration = Duration::from_millis(500);

/// How often the host looks for tabs a page opened or closed on its own.
const POPUP_POLL: Duration = Duration::from_millis(500);
/// How long one such look may take; a hung page must not stall the host.
const DISCOVER_WITHIN: Duration = Duration::from_secs(2);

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
    /// Reads discovery still owes it while it loads.
    refreshes: u8,
    told: Told,
}

/// What the service was last told of a tab beside its document.
#[derive(Clone, Default, PartialEq)]
struct Told {
    /// The number of the open dialog.
    dialog: Option<u64>,
    opening: Option<String>,
    unfinished: bool,
}

impl Told {
    fn of(status: &Status) -> Self {
        Self {
            dialog: status.dialog.as_ref().map(|(id, _)| *id),
            opening: status.opening.clone(),
            unfinished: status.unfinished,
        }
    }
}

/// The workspace's tabs: host tab id (the service's) to Firefox tab.
struct Session {
    context: FirefoxContext,
    sender: HostSender,
    tabs: HashMap<String, Tab>,
    /// When a person last sent input. The popup it opened is announced by
    /// the next poll, which must not hold up their next one.
    driven: Option<tokio::time::Instant>,
    /// Popups announced so far; names the next one `p<n>`.
    popups: u64,
}

impl Session {
    async fn answer(&mut self, call: HostCall) -> clast_browser_sdk::Result<()> {
        // Answered within the call's own deadline, even when Firefox takes
        // longer (a page still loading): a host that stays silent past it
        // is dropped, and the workspace with it.
        // The call and the state it publishes share one budget.
        let deadline = tokio::time::Instant::now() + budget(&call);
        let result = match tokio::time::timeout_at(deadline, self.run(&call)).await {
            Ok(result) => result,
            Err(_) => Err(EngineError::Timeout(format!(
                "Firefox did not finish within the call's {} ms",
                call.remaining_ms
            ))),
        };
        if matches!(call.call, HostOp::Click { .. } | HostOp::Press { .. }) {
            // A popup the input opened is announced before the reply; when
            // the budget is spent, the next poll announces it.
            self.discover(deadline).await?;
        }
        // What the call changed reaches the service before its reply; when
        // the budget is spent, the next call publishes it.
        let publish_by = match call.call {
            // Ends a pick on a busy page too, whose title cannot be read.
            HostOp::PickCancel => deadline.min(tokio::time::Instant::now() + self.publish_within()),
            _ => deadline,
        };
        let revision = self.publish(&call.tab, publish_by).await?;
        self.publish_picks(&call.tab).await?;
        // A page that opened a dialog as it loaded is an open tab.
        let failed = matches!(&result, Err(e) if !matches!(e, EngineError::DialogOpened(_)));
        // The service reads the answer from the dialogs it was told of, so it
        // hears of one that is gone already too.
        if let Err(EngineError::DialogOpened(dialog)) = &result
            && self
                .tabs
                .get(&call.tab)
                .is_some_and(|tab| tab.told.dialog.is_none())
        {
            let dialog = host_dialog(dialog.clone());
            for event in [HostEvent::DialogOpened { dialog }, HostEvent::DialogClosed] {
                self.sender.event(&call.tab, event).await?;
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
        if failed
            && matches!(call.call, HostOp::OpenTab { .. })
            && let Some(tab) = self.tabs.remove(&call.tab)
        {
            let closing = self.context.close_tab(&tab.page);
            let _ = tokio::time::timeout(Duration::from_secs(5), closing).await;
        }
        Ok(())
    }

    /// Runs `call`; the revision is that of the page a read captured.
    async fn run(&mut self, call: &HostCall) -> Result<(HostResult, Option<u64>), EngineError> {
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
                    refreshes: 0,
                    told: Told::default(),
                };
                if let Some(old) = self.tabs.insert(call.tab.clone(), tab) {
                    let _ = self.context.close_tab(&old.page).await;
                }
                if let Some(url) = url {
                    self.context.navigate(&page, url).await?;
                }
                return Ok((HostResult::Done, None));
            }
            HostOp::CloseTab => {
                if let Some(tab) = self.tabs.remove(&call.tab) {
                    self.context.close_tab(&tab.page).await?;
                }
                return Ok((HostResult::Done, None));
            }
            HostOp::Wake => return Ok((HostResult::Done, None)),
            _ => {}
        }
        let page = match self.tabs.get(&call.tab) {
            Some(tab) => tab.page.clone(),
            None => return Err(EngineError::UnknownTab(call.tab.clone())),
        };
        if let Some(expected) = call.revision
            && self.context.tab_info(&page).await?.revision != expected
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
            HostOp::AnswerDialog { accept, text } => {
                // The answer is for the dialog the service was told of, not
                // for one that replaced it since.
                let open = ctx.identified_dialog(&page).await?.map(|(id, _)| id);
                if open != self.tabs[&call.tab].told.dialog {
                    return Err(EngineError::NoDialog(call.tab.clone()));
                }
                ctx.answer_dialog(&page, *accept, text.as_deref()).await?;
                HostResult::Done
            }
            HostOp::Drive { input, popups } => {
                self.driven = Some(tokio::time::Instant::now());
                let input =
                    crate::drive_input(input).map_err(|e| EngineError::Engine(e.message))?;
                let driven = match popups {
                    true => ctx.drive_popups(&page, &input).await?,
                    false => ctx.drive(&page, &input).await?,
                };
                match driven {
                    Driven::Done => HostResult::Done,
                    Driven::Text(text) => HostResult::Text { text },
                    Driven::Popup(popup) => HostResult::Popup {
                        popup: crate::client_popup(popup),
                    },
                }
            }
            HostOp::PickStart => ctx.pick_start(&page).await.map(|()| HostResult::Done)?,
            HostOp::PickCancel => ctx.pick_cancel(&page).await.map(|()| HostResult::Done)?,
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
    /// Only Firefox reads are bounded (by `deadline`, at most
    /// [`DISCOVER_WITHIN`] away); event sends are never cut off.
    async fn discover(&mut self, deadline: tokio::time::Instant) -> clast_browser_sdk::Result<()> {
        let deadline = deadline.min(tokio::time::Instant::now() + DISCOVER_WITHIN);
        // Membership comes from the engine's tracked tabs, with no page
        // script: a page that never answers cannot hide another's close or
        // popup.
        let listed = self.context.tab_ids();
        let gone: Vec<String> = self
            .tabs
            .iter()
            .filter(|(_, tab)| !listed.contains(&tab.page))
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            self.close(&name).await?;
        }
        self.announce_popups().await?;
        // A new tab is read as it loads, each time within its own bound: a
        // page that does not answer is left alone, and costs the others
        // nothing.
        let loading: Vec<String> = self
            .tabs
            .iter()
            .filter(|(_, tab)| tab.refreshes > 0)
            .map(|(name, _)| name.clone())
            .collect();
        for name in loading {
            self.refresh(&name, deadline).await?;
        }
        Ok(())
    }

    /// Tells the service a tab is gone. Popups not yet announced are
    /// announced first, while the closing tab still has its name: a page
    /// that opens a tab and closes at once is that tab's opener.
    async fn close(&mut self, name: &str) -> clast_browser_sdk::Result<()> {
        self.announce_popups().await?;
        if self.tabs.remove(name).is_some() {
            self.sender.event(name, HostEvent::Closed).await?;
        }
        Ok(())
    }

    /// Announces each tab a page opened that the service has not been told
    /// of, as `p<n>`, naming its opener when that tab is still known.
    async fn announce_popups(&mut self) -> clast_browser_sdk::Result<()> {
        for page in self.context.tab_ids() {
            if self.tabs.values().any(|tab| tab.page == page) {
                continue;
            }
            // Listed in the order they opened, so an opener that is a popup
            // itself already has its name.
            let opener = self.context.opener(&page).and_then(|opener| {
                self.tabs
                    .iter()
                    .find(|(_, tab)| tab.page == opener)
                    .map(|(name, _)| name.clone())
            });
            self.popups += 1;
            let name = format!("p{}", self.popups);
            let tab = Tab {
                page,
                seen: None,
                refreshes: REFRESHES,
                told: Told::default(),
            };
            self.tabs.insert(name.clone(), tab);
            self.sender
                .event(&name, HostEvent::Opened { opener })
                .await?;
        }
        Ok(())
    }

    /// One more read of a tab discovery found, until it has loaded.
    async fn refresh(
        &mut self,
        name: &str,
        deadline: tokio::time::Instant,
    ) -> clast_browser_sdk::Result<()> {
        let read = self.publish_within();
        let Some(tab) = self.tabs.get_mut(name) else {
            return Ok(());
        };
        let within = deadline.min(tokio::time::Instant::now() + read);
        // No time left to read: a later poll tries, at no cost to its retries.
        if within <= tokio::time::Instant::now() {
            return Ok(());
        }
        tab.refreshes -= 1;
        // `publish` bounds its own read by `within`. A read that was not
        // ready, too slow, or still on about:blank leaves the retries for
        // the next poll; done only once the service has heard the loaded page.
        self.publish(name, within).await?;
        if let Some(tab) = self.tabs.get_mut(name)
            && tab
                .seen
                .as_ref()
                .is_some_and(|s| s.url != "about:blank" && s.title.is_some())
        {
            tab.refreshes = 0;
        }
        Ok(())
    }

    /// Tells the service about each tab that changed without a call.
    async fn publish_changes(&mut self) -> clast_browser_sdk::Result<()> {
        let names: Vec<String> = self.tabs.keys().cloned().collect();
        for name in names {
            let Some(status) = self.status(&name) else {
                continue;
            };
            let tab = &self.tabs[&name];
            if tab.told != Told::of(&status)
                || tab.seen.as_ref().map(|s| s.revision) != Some(status.revision)
            {
                let within = tokio::time::Instant::now() + self.publish_within();
                self.publish(&name, within).await?;
            }
            self.publish_picks(&name).await?;
        }
        Ok(())
    }

    /// Tells the service how the tab's picks ended.
    async fn publish_picks(&mut self, name: &str) -> clast_browser_sdk::Result<()> {
        let Some(tab) = self.tabs.get(name) else {
            return Ok(());
        };
        for end in self.context.pick_ends(&tab.page).unwrap_or_default() {
            let event = match end {
                TabEventKind::Picked {
                    r#ref,
                    bounds: b,
                    revision,
                    anchor,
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
                },
                _ => HostEvent::PickCancelled,
            };
            self.sender.event(name, event).await?;
        }
        Ok(())
    }

    fn status(&self, tab: &str) -> Option<Status> {
        self.context.status(&self.tabs.get(tab)?.page).ok()
    }

    /// Tells the service what changed in `tab` since it last heard: a new
    /// document, a URL or title, its dialog, what it loads, or that Firefox
    /// closed it. Returns the tab's revision, or `None` when it is gone.
    async fn publish(
        &mut self,
        tab: &str,
        deadline: tokio::time::Instant,
    ) -> clast_browser_sdk::Result<Option<u64>> {
        // A new document ends the dialog of the one before, so it is told
        // between the two dialogs.
        if let Some(open) = self.tabs.get(tab)
            && open.told.dialog.is_some()
            && let Some(status) = self.status(tab)
            && open.told.dialog != Told::of(&status).dialog
        {
            self.sender.event(tab, HostEvent::DialogClosed).await?;
            self.tell(tab, |told| told.dialog = None);
        }
        let revision = self.publish_page(tab, deadline).await?;
        let (Some(open), Some(status)) = (self.tabs.get(tab), self.status(tab)) else {
            return Ok(revision);
        };
        // The rest is about a document the service has not heard of yet.
        if revision != Some(status.revision) {
            return Ok(revision);
        }
        let (told, now) = (open.told.clone(), Told::of(&status));
        if told.opening != now.opening {
            let event = match (&now.opening, told.opening) {
                (Some(url), _) => HostEvent::NavigationStarted { url: url.clone() },
                (None, url) => HostEvent::NavigationFailed {
                    url: url.unwrap_or_default(),
                },
            };
            self.sender.event(tab, event).await?;
            self.tell(tab, |told| told.opening = now.opening);
        }
        if told.unfinished && !now.unfinished {
            let state = LoadState::Complete;
            self.sender
                .event(tab, HostEvent::LoadState { state })
                .await?;
            self.tell(tab, |told| told.unfinished = false);
        }
        if told.dialog.is_none()
            && let Some((id, dialog)) = status.dialog
        {
            let dialog = host_dialog(dialog);
            self.sender
                .event(tab, HostEvent::DialogOpened { dialog })
                .await?;
            self.tell(tab, |told| told.dialog = Some(id));
        }
        Ok(revision)
    }

    fn tell(&mut self, tab: &str, told: impl FnOnce(&mut Told)) {
        if let Some(open) = self.tabs.get_mut(tab) {
            told(&mut open.told);
        }
    }

    /// How long a read of a tab may take that no call waits for.
    fn publish_within(&self) -> Duration {
        match self.driven {
            Some(at) if at.elapsed() < DRIVING => PUBLISH_DRIVEN,
            _ => PUBLISH_WITHIN,
        }
    }

    /// [`Self::publish`] for the tab's document, address and title.
    async fn publish_page(
        &mut self,
        tab: &str,
        deadline: tokio::time::Instant,
    ) -> clast_browser_sdk::Result<Option<u64>> {
        let Some(open) = self.tabs.get_mut(tab) else {
            return Ok(None);
        };
        // Only the read is bounded: an event cut off mid-write would break
        // the host's line protocol.
        let read = tokio::time::timeout_at(deadline, self.context.tab_info(&open.page)).await;
        let now = match read {
            Ok(Ok(info)) => Seen {
                url: info.url,
                title: Some(info.title),
                revision: info.revision,
            },
            Ok(Err(EngineError::UnknownTab(_))) => {
                self.close(tab).await?;
                return Ok(None);
            }
            // Without an answer the title waits for a later read; a new
            // document is told all the same.
            Ok(Err(_)) | Err(_) => {
                let told = open.seen.as_ref().map(|s| s.revision);
                match self.context.status(&open.page) {
                    Ok(status) if told != Some(status.revision) => {
                        open.refreshes = REFRESHES;
                        Seen {
                            url: status.url,
                            title: None,
                            revision: status.revision,
                        }
                    }
                    _ => return Ok(told),
                }
            }
        };
        let unfinished = self
            .context
            .status(&open.page)
            .is_ok_and(|status| status.unfinished);
        let revision = now.revision;
        let previous = open.seen.take();
        if previous.as_ref().is_none_or(|p| p.revision != now.revision) {
            let committed = HostEvent::Committed {
                url: now.url.clone(),
                revision_hint: now.revision,
                can_go_back: false,
                can_go_forward: false,
                initiator: None,
            };
            self.sender.event(tab, committed).await?;
            let state = match unfinished {
                true => LoadState::Loading,
                false => LoadState::Complete,
            };
            self.sender
                .event(tab, HostEvent::LoadState { state })
                .await?;
            self.tell(tab, |told| {
                told.opening = None;
                told.unfinished = unfinished;
            });
        } else if previous.as_ref().is_some_and(|p| p.url != now.url) {
            let moved = HostEvent::UrlChanged {
                url: now.url.clone(),
                can_go_back: None,
                can_go_forward: None,
            };
            self.sender.event(tab, moved).await?;
        }
        if let Some(title) = &now.title
            && previous.as_ref().is_none_or(|p| p.title != now.title)
        {
            let title = HostEvent::Title {
                url: now.url.clone(),
                title: title.clone(),
            };
            self.sender.event(tab, title).await?;
        }
        // Recorded once every event is out; a send that failed leaves the
        // tab unrecorded, so the next call sends them all again.
        if let Some(open) = self.tabs.get_mut(tab) {
            open.seen = Some(now);
        }
        Ok(Some(revision))
    }
}

fn host_dialog(dialog: Dialog) -> HostDialog {
    HostDialog {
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
        HostOp::FindAnchor { .. } => Capability::Anchor,
        HostOp::LookupAnchor { .. } => Capability::AnchorLookup,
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
