//! The Firefox engine: a pinned, unmodified Firefox release (`download.rs`,
//! `docs/firefox.md`) driven headless over WebDriver BiDi. One browser
//! process per [`Firefox`]; each [`Context`] is a BiDi user context with its
//! own cookies and storage.
//!
//! Snapshots and ref actions run the same DOM projection as hosted WebKit
//! (`crates/engine-webkit/src/page_dom.js`) in a BiDi sandbox, so the page
//! never sees its state. Clicks and typing are DOM-dispatched from that
//! sandbox, as on hosted WebKit; key presses and a person's input to a
//! watched tab (`drive.rs`) are BiDi input actions.
//! Page dialogs are reported and answered (`dialogs.rs`), and a person can
//! pick an element (`pick.rs`). Downloads and file pickers ask an app
//! (`files.rs`).
//! Everything else answers [`EngineError::Unsupported`].

use std::collections::{HashMap, VecDeque};
use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use clast_browser_engine::passwords::{self, Passwords};
use clast_browser_engine::{
    ALT, AnchorMatch, AppRequests, Area, CONTROL, Capability, Chord, ConsoleMessage, Context,
    DOWNLOAD_STARTED, Dialog, DriveInput, Driven, Engine, EngineError, Level, META, NetworkRequest,
    PageSnapshot, Press, Recorded, Result, SHIFT, Screenshot, SelectedOption, TabEventKind, TabId,
    TabInfo, Viewport, from_page_json,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Notify, oneshot, watch};

mod bidi;
mod dialogs;
mod download;
mod drive;
mod files;
mod pick;
mod rest;

use bidi::{Bidi, CRASHED, engine};
use dialogs::{Shown, shown_of};
pub use download::{FIREFOX_VERSION, ensure_firefox};
use files::FileEvent;

/// The DOM projection hosted WebKit uses. It is plain DOM script; only its
/// marker operation, which this engine never calls, needs WebKit.
const DOM: &str = include_str!("../../engine-webkit/src/page_dom.js");
/// [`DOM`] as an expression: the file is one, which Prettier ends with `;`.
fn dom_function() -> &'static str {
    DOM.trim_end().trim_end_matches(';')
}

/// Keep in sync with `maxNewRefs` in the DOM projection.
const REF_BATCH: u64 = 512;
const MAX_JS_INTEGER: u64 = (1 << 53) - 1;
/// Ref ranges remembered per tab, to tell a stale ref from one never issued.
const ISSUED_HISTORY: usize = 128;
/// Entries kept per log and tab, and the longest string kept, in bytes.
const MAX_ENTRIES: usize = 1000;
const MAX_TEXT: usize = 8 << 10;
/// The BiDi sandbox every page script runs in.
const SANDBOX: &str = "clast";
/// How the error of a script that ran and threw begins.
const SCRIPT_FAILED: &str = "page script failed";

const CALL: Duration = Duration::from_secs(30);
const LOAD: Duration = Duration::from_secs(60);
/// How long Firefox gets from its start to its open session. It listens
/// early and answers `session.new` only once its own startup is done, which
/// is most of the time on a loaded machine.
const START: Duration = Duration::from_secs(60);

pub const CAPABILITIES: &[Capability] = &[
    Capability::Open,
    Capability::Navigate,
    Capability::SetViewport,
    Capability::Snapshot,
    Capability::SnapshotRoot,
    Capability::Input,
    Capability::Press,
    Capability::Fill,
    Capability::SelectOption,
    Capability::Screenshot,
    Capability::Console,
    Capability::Network,
    Capability::Drive,
    Capability::DrivePress,
    Capability::Dialogs,
    Capability::Downloads,
    Capability::FilePicker,
    Capability::Pick,
    Capability::PickExtend,
    Capability::Anchor,
    Capability::AnchorLookup,
];

/// What BiDi events change: per browsing context, the tab's page and logs.
#[derive(Default)]
/// The second map holds each frame, by its context.
/// The third lists popups a page opened that no [`FirefoxContext`] has
/// taken yet: (user context, top-level context). The fourth lists new popups,
/// whose windows are about to come to the front: (window, context, opener). The
/// fifth lists the tabs the engine asked Firefox for and has no answer about, by
/// user context. The last holds the pages without an opener that appeared there
/// meanwhile: each is such a tab or a popup.
struct Tabs(
    HashMap<String, Page>,
    HashMap<String, Frame>,
    Vec<(String, String)>,
    Vec<(String, String, Option<String>)>,
    Vec<String>,
    Vec<Popup>,
);

/// A top-level context that a page may have opened.
struct Popup {
    user_context: String,
    context: String,
    window: Option<String>,
    opener: Option<String>,
}

impl Tabs {
    /// The tab a browsing context belongs to: itself, or the tab its frame
    /// is in.
    fn top(&self, context: &str) -> Option<String> {
        if self.0.contains_key(context) {
            Some(context.to_owned())
        } else {
            self.1.get(context).map(|frame| frame.top.clone())
        }
    }

    fn list(&mut self, popup: Popup) {
        if let Some(window) = popup.window {
            self.3.push((window, popup.context.clone(), popup.opener));
        }
        self.2.push((popup.user_context, popup.context));
    }

    /// Notes Firefox's answer to an open in `user_context`: the new tab's
    /// `context`, unless it failed. Whether another page turned out to be a popup.
    fn answered(&mut self, user_context: &str, context: Option<&str>) -> bool {
        if let Some(open) = self.4.iter().position(|of| of == user_context) {
            self.4.swap_remove(open);
        }
        if let Some(context) = context {
            self.5.retain(|popup| popup.context != context);
            let page = Page {
                url: "about:blank".into(),
                revision: 1,
                ..Page::default()
            };
            self.0.insert(context.to_owned(), page);
        }
        if self.4.iter().any(|of| of == user_context) {
            return false;
        }
        let popups = self
            .5
            .extract_if(.., |popup| popup.user_context == user_context);
        let popups: Vec<Popup> = popups.collect();
        let any = !popups.is_empty();
        for popup in popups {
            self.list(popup);
        }
        any
    }
}

struct Frame {
    /// The tab's top-level context.
    top: String,
    url: String,
}

#[derive(Default)]
struct Page {
    url: String,
    sizing: Arc<tokio::sync::Mutex<ViewportSizing>>,
    revision: u64,
    issued: VecDeque<Range<u64>>,
    console: VecDeque<ConsoleMessage>,
    requests: VecDeque<NetworkRequest>,
    /// Held for an agent's keys until they are up again.
    keys: Arc<tokio::sync::Mutex<()>>,
    used: rest::Use,
    /// Where the person's button went down, while it is.
    pressed: Option<drive::Pressed>,
    /// What the person scrolled that made no whole pixel yet.
    scrolled: [f64; 2],
    /// The browsing contexts armed for the input being sent.
    armed: Vec<String>,
    /// The browsing context that shows the text the person composes.
    composing: Option<String>,
    /// Where the person's popup is open: its browsing context.
    popup_in: Option<String>,
    /// How many of the person's mouse inputs were sent.
    sent: u64,
    dialog: watch::Sender<Option<Shown>>,
    /// The document that is to replace this one.
    opening: Option<Opening>,
    /// How many loads the engine asked for and Firefox did not answer yet.
    asked: usize,
    /// The last navigation that was a download, by its BiDi id.
    downloaded: Option<String>,
    /// What the tab's password fields held, for a context with an app to ask.
    passwords: Passwords,
    /// The document has not finished loading.
    unfinished: bool,
    /// The document whose click is swallowed, as a release outside the page
    /// needs.
    swallowing: Option<String>,
    /// The browsing context whose page opened this tab, for a popup.
    opener: Option<String>,
    picking: Option<pick::Picking>,
    /// The id of the pick whose overlay is being installed.
    starting_pick: Option<u64>,
    /// The pick the left button went down for: its release is no page's.
    pick_pressed: Option<u64>,
    /// How the tab's picks ended, each with its id, until
    /// [`FirefoxContext::pick_ends`].
    pick_ends: Vec<(u64, TabEventKind)>,
}

#[derive(Default)]
struct ViewportSizing {
    explicit: Option<Viewport>,
    automatic_scale: Option<f64>,
    /// A call was sent but its answer never came (dropped at a deadline, or
    /// failed): Firefox may hold another size than `explicit`, so the next
    /// call is sent even when it asks for the same.
    unsure: bool,
}

struct Opening {
    /// Its BiDi navigation id.
    navigation: String,
    url: String,
}

/// What a tab shows and does, as Firefox last reported it.
pub struct Status {
    pub url: String,
    pub revision: u64,
    /// The open dialog, with a number no other dialog has.
    pub dialog: Option<(u64, Dialog)>,
    /// The address of the document that is to replace the page.
    pub opening: Option<String>,
    /// The page crashed, and the tab has loaded none since.
    pub crashed: bool,
    /// The page has not finished loading.
    pub unfinished: bool,
}

impl Page {
    /// The navigation `event` names ended without a new document; whether
    /// that is the one the tab waits for.
    fn keeps(&mut self, event: &Value) -> bool {
        let ended = event["navigation"].as_str();
        let waited = self
            .opening
            .take_if(|opening| ended == Some(&opening.navigation))
            .is_some();
        // Its start stopped the load of the page that stays.
        self.unfinished &= !waited;
        waited
    }

    /// Tells whoever reads the console of a link that opened nothing. Only its
    /// scheme: a sign-in can end at an app's address with a secret in it.
    fn log_unopened(&mut self, scheme: &str) {
        let message = ConsoleMessage {
            level: Level::Warning,
            text: bounded(&format!(
                "Not opened: a {scheme}: link. Links to other apps are off."
            )),
            url: None,
        };
        push(&mut self.console, message);
    }

    fn issue(&mut self, numbers: Range<u64>) {
        if self.issued.len() == ISSUED_HISTORY {
            self.issued.pop_front();
        }
        self.issued.push_back(numbers);
    }

    fn was_issued(&self, number: u64) -> bool {
        self.issued.iter().any(|range| range.contains(&number))
    }
}

/// One running Firefox. Dropping it ends the process.
pub struct Firefox {
    bidi: Arc<Bidi>,
    tabs: Arc<Mutex<Tabs>>,
    next_ref: Arc<AtomicU64>,
    changes: Arc<Notify>,
    mouse: Arc<drive::Mouse>,
    downloads: Arc<files::Downloads>,
    feeds: files::Feeds,
    exited: Arc<AtomicBool>,
    pid: Option<u32>,
    /// The BiDi server's loopback port.
    ports: [u16; 1],
    kill: oneshot::Sender<()>,
    /// Closes once the process and its profile are gone.
    gone: watch::Receiver<()>,
}

impl Firefox {
    /// The browser's process id, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.pid.filter(|_| !self.exited())
    }

    /// Refuses new saves of downloads and waits until those under way removed
    /// what they wrote of a file. For a process that is about to exit.
    pub async fn stop_saves(&self) {
        self.downloads.saves.stop().await;
    }

    /// Ends the process and waits until it and its profile are gone.
    pub async fn close(mut self) {
        drop(self.kill);
        let _ = self.gone.changed().await;
    }

    /// Starts `exe` headless with a fresh profile and opens a BiDi session.
    pub async fn launch(exe: &Path) -> Result<Self> {
        Self::launch_unless(exe, "", std::future::pending()).await
    }

    /// [`Firefox::launch`], given up once `stopped` resolves. A start that
    /// fails or is given up returns once the process and its profile are gone.
    /// The profile's name ends with `tag`, for [`remove_profile`].
    pub async fn launch_unless(
        exe: &Path,
        tag: &str,
        stopped: impl Future<Output = ()>,
    ) -> Result<Self> {
        let (removed, mut gone) = watch::channel(());
        let started = tokio::select! {
            // First, so that a signal `stopped` waits for is handled before
            // there is a profile.
            biased;
            () = stopped => Err(engine("stopped while Firefox started")),
            started = Self::start(exe, tag, removed, gone.clone()) => started,
        };
        if started.is_err() {
            let _ = gone.changed().await;
        }
        started
    }

    /// `removed` is dropped once the process and its profile are gone.
    async fn start(
        exe: &Path,
        tag: &str,
        removed: watch::Sender<()>,
        gone: watch::Receiver<()>,
    ) -> Result<Self> {
        let profile = new_profile(&std::env::temp_dir(), tag)?;
        // Firefox leaves files in its temporary folder, such as an add-on it
        // downloaded. This one goes with the profile.
        let temp = profile.dir.path().join("tmp");
        std::fs::create_dir(&temp).map_err(|e| engine(format!("profile: {e}")))?;
        let downloads = files::Downloads::new(profile.dir.path())
            .map_err(|e| engine(format!("download directory: {e}")))?;
        let prefs = format!("{PREFS}{}", downloads.preferences());
        std::fs::write(profile.dir.path().join("user.js"), prefs)
            .map_err(|e| engine(format!("profile: {e}")))?;
        std::fs::write(profile.dir.path().join("xulstore.json"), window_store())
            .map_err(|e| engine(format!("profile: {e}")))?;
        let mut command = Command::new(exe);
        command
            .args(["--headless", "--no-remote", "--remote-debugging-port=0"])
            .arg("--profile")
            .arg(profile.dir.path())
            .arg("about:blank")
            .env("MOZ_CRASHREPORTER_DISABLE", "1")
            .env("TMPDIR", &temp)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: only prctl, which is async-signal-safe, runs between fork
        // and exec. A parent that dies without dropping this engine (SIGKILL)
        // takes Firefox with it instead of leaving it running. The signal
        // follows the forking thread, so launch from a runtime worker, which
        // lives as long as the runtime.
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let started = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|e| EngineError::Engine(format!("start {}: {e}", exe.display())))?;

        let mut stderr = BufReader::new(child.stderr.take().expect("piped")).lines();
        let pid = child.id();
        let exited = Arc::new(AtomicBool::new(false));
        // Dropping `kill` (also on a failed launch) ends the browser; the
        // profile goes only once the process is gone and no longer writes.
        let (kill, killed) = oneshot::channel::<()>();
        let child_exited = exited.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                _ = killed => {
                    let _ = child.kill().await;
                }
            }
            child_exited.store(true, Ordering::SeqCst);
            drop(profile);
            drop(removed);
        });

        let ws = tokio::time::timeout(START, async {
            while let Ok(Some(line)) = stderr.next_line().await {
                if let Some(ws) = line.strip_prefix("WebDriver BiDi listening on ") {
                    return Some(ws.trim().to_owned());
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| engine("Firefox exited or stalled before its BiDi server listened"))?;
        // Keep reading so a full pipe never blocks the browser.
        tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });
        let port = ws
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| engine(format!("unexpected BiDi address {ws}")))?;

        let tabs = Arc::new(Mutex::new(Tabs::default()));
        let events = tabs.clone();
        let changes = Arc::new(Notify::new());
        let changed = changes.clone();
        let feeds = files::Feeds::default();
        let told = feeds.clone();
        let loads = Mutex::new(files::Loads::default());
        let bidi = Bidi::connect(
            &ws,
            Box::new(move |method, params| {
                let mut tabs = lock(&events);
                let mut loads = lock(&loads);
                loads.note(method, params);
                if let Some(event) = FileEvent::of(&tabs, &mut loads, method, params) {
                    lock(&told).retain(|feed| feed.send(event.clone()).is_ok());
                }
                if record(&mut tabs, method, params) {
                    changed.notify_one();
                }
                if let Some(ended) = data_load(method, params) {
                    let (tabs, changed) = (events.clone(), changed.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep(DATA_SHOWN_WITHIN).await;
                        while !settles(&tabs, &changed, &ended) {
                            tokio::time::sleep(DATA_SHOWN_WITHIN).await;
                        }
                    });
                }
            }),
        )
        .await?;
        bidi.call(
            "session.new",
            json!({ "capabilities": { "alwaysMatch": {
                "acceptInsecureCerts": false,
                "unhandledPromptBehavior": {
                    "alert": "ignore",
                    "beforeUnload": "ignore",
                    "confirm": "ignore",
                    "file": "dismiss",
                    "prompt": "ignore",
                },
            } } }),
            START.saturating_sub(started.elapsed()),
        )
        .await?;
        bidi.call("session.subscribe", json!({ "events": EVENTS }), CALL)
            .await?;
        Ok(Self {
            bidi: Arc::new(bidi),
            tabs,
            next_ref: Arc::new(AtomicU64::new(1)),
            changes,
            mouse: Arc::default(),
            downloads: Arc::new(downloads),
            feeds,
            exited,
            pid,
            ports: [port],
            kill,
            gone,
        })
    }
}

/// Profile directories start with this. What follows is [`LOCKED`], or in a
/// version that took no lock the owning process's id and a `-`.
const PROFILE_PREFIX: &str = "clast-firefox-";

/// Follows [`PROFILE_PREFIX`] in the name of a profile whose owner holds a
/// lock on it. Not a process id, so a version that knows no lock leaves the
/// profile alone.
const LOCKED: &str = "profile-";

/// A profile directory of this process, removed when dropped.
struct Profile {
    dir: tempfile::TempDir,
    /// Held until `dir` is gone. The system drops it with the process, however
    /// that ends, and shows it to processes in other PID namespaces.
    _lock: File,
}

/// A fresh profile in `dir`. The profile goes when its [`Firefox`] ends, but a
/// process that exits first (an early return, a SIGKILL) cannot remove it, so
/// this first removes the profiles in `dir` whose process is gone.
fn new_profile(dir: &Path, tag: &str) -> Result<Profile> {
    sweep_profiles(dir);
    let prefix = format!("{PROFILE_PREFIX}{LOCKED}");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(tag);
    // Another user who can open the profile could lock it.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    loop {
        let dir = builder
            .tempdir_in(dir)
            .map_err(|e| engine(format!("profile: {e}")))?;
        match lock_profile(dir.path()) {
            Ok(lock) => return Ok(Profile { dir, _lock: lock }),
            Err(TryLockError::Error(e)) if e.kind() != ErrorKind::NotFound => {
                return Err(engine(format!("lock the profile: {e}")));
            }
            // Another process's sweep came between the two steps.
            Err(_) => {}
        }
    }
}

/// Locks the profile `path`, unless it is in use or gone.
fn lock_profile(path: &Path) -> std::result::Result<File, TryLockError> {
    let mut options = File::options();
    options.read(true);
    // In a folder that others write to, the name can be a link, or a pipe,
    // which would block.
    #[cfg(target_os = "linux")]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_DIRECTORY | libc::O_NOFOLLOW,
    );
    let lock = options.open(path).map_err(TryLockError::Error)?;
    lock.try_lock()?;
    // Who held the lock until now may have removed the profile.
    std::fs::metadata(path).map_err(TryLockError::Error)?;
    Ok(lock)
}

/// Removes the profiles in `dir` that no process uses.
fn sweep_profiles(dir: &Path) {
    for (owner, profile) in profiles(dir) {
        let Ok(_lock) = lock_profile(&profile) else {
            continue;
        };
        if !owner.is_some_and(clast_browser_os::process::exists) {
            // Another user's profile stays an error nobody needs to see.
            let _ = std::fs::remove_dir_all(profile);
        }
    }
}

/// The profiles in `dir`, each with the process that owns it if its name
/// tells.
fn profiles(dir: &Path) -> Vec<(Option<u32>, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let profiles = entries.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?.strip_prefix(PROFILE_PREFIX)?;
        let owner = if name.starts_with(LOCKED) {
            None
        } else {
            let (pid, _) = name.split_once('-')?;
            let pid = pid.parse::<i32>().ok().filter(|pid| *pid > 0)?;
            Some(pid.unsigned_abs())
        };
        Some((owner, entry.path()))
    });
    profiles.collect()
}

/// How long the Firefox of a process that is gone gets to stop writing to its
/// profile.
const WRITERS_GONE: Duration = Duration::from_secs(2);

/// Removes the profile named with `tag`, if its process, now gone, left it
/// behind. Blocks.
pub fn remove_profile(tag: &str) -> std::io::Result<()> {
    let deadline = Instant::now() + WRITERS_GONE;
    loop {
        let mut removed = Ok(());
        for (_, profile) in profiles(&std::env::temp_dir()) {
            if profile
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(tag.as_bytes())
            {
                removed = removed.and(std::fs::remove_dir_all(profile));
            }
        }
        if removed.is_ok() || Instant::now() >= deadline {
            return removed;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// No first-run pages, update checks or telemetry. Firefox's remote agent
/// applies its recommended automation preferences on top.
///
/// When the machine's network changes (a VPN or a container starts), Firefox
/// aborts every request without traffic for `network-changed.timeout`, by
/// default 5 seconds. A slow page would then fail instead of getting the
/// call's whole deadline, so this limit (in seconds) is longer than `LOAD`.
///
/// Firefox reports no commit for a page it takes from its back/forward cache,
/// so the tab would keep the address it left and refuse every snapshot. With
/// no page kept, going back loads it.
///
/// By default Firefox gives a person's press and scroll to the page's own
/// process, where they end at the frame of another site they are over. Sent
/// from the parent process they reach what is in the frame.
///
/// The remote agent turns the popup blocker off; a user value masks that, so
/// a page opens a tab only from a click or key press, one per input
/// (`dom.block_multiple_popups`, on by default). Every popup has a window of its
/// own, as every tab has ([`FirefoxContext::settle_popups`]). The bar that tells
/// of a refused one, which nobody sees, would take its height from the page.
///
/// By default Firefox shows a downloaded file that it can, such as a PDF, in a
/// window of its own.
///
/// A link to another app (`mailto:`, `tel:`) opens none. By default Firefox asks
/// which app to use in a dialog of its window, which nobody sees and which takes
/// every later input. The schemes it does not "expose" would start no
/// navigation, and [`record`] could not tell of the link.
const PREFS: &str = r#"user_pref("app.update.disabledForTesting", true);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("network.http.network-changed.timeout", 600);
user_pref("browser.sessionhistory.max_total_viewers", 0);
user_pref("remote.events.async.mouse.enabled", true);
user_pref("remote.events.async.wheel.enabled", true);
user_pref("dom.disable_open_during_load", true);
user_pref("privacy.popups.showBrowserMessage", false);
user_pref("browser.link.open_newwindow", 2);
user_pref("browser.download.force_save_internally_handled_attachments", true);
user_pref("network.protocol-handler.external-default", false);
user_pref("network.protocol-handler.external.mailto", false);
user_pref("network.protocol-handler.expose.mailto", true);
user_pref("network.protocol-handler.expose.news", true);
user_pref("network.protocol-handler.expose.nntp", true);
user_pref("network.protocol-handler.expose.snews", true);
"#;

/// The size of every window: that of the screen headless Firefox has.
const WINDOW: [u32; 2] = [1366, 768];

/// Where Firefox keeps the size of its windows. They fill the screen without
/// being maximized: minimizing a maximized one gives its page another size.
fn window_store() -> String {
    let [width, height] = WINDOW.map(|side| side.to_string());
    json!({ "chrome://browser/content/browser.xhtml": { "main-window": {
        "screenX": "0",
        "screenY": "0",
        "width": width,
        "height": height,
        "sizemode": "normal",
    } } })
    .to_string()
}

const EVENTS: &[&str] = &[
    "browsingContext.navigationStarted",
    "browsingContext.navigationCommitted",
    "browsingContext.navigationFailed",
    "browsingContext.downloadWillBegin",
    "browsingContext.downloadEnd",
    "browsingContext.load",
    "browsingContext.historyUpdated",
    "browsingContext.fragmentNavigated",
    "browsingContext.contextCreated",
    "browsingContext.contextDestroyed",
    "browsingContext.userPromptOpened",
    "browsingContext.userPromptClosed",
    "input.fileDialogOpened",
    "log.entryAdded",
    // What a script reports through a channel it was given.
    "script.message",
    "network.beforeRequestSent",
    // Headers arrive here, so a stream that never completes still has
    // its status.
    "network.responseStarted",
    "network.responseCompleted",
    "network.fetchError",
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The scheme of a `url` for another app, one Firefox loads no page of itself.
fn other_app(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let own = matches!(
        url.scheme(),
        "about"
            | "blob"
            | "chrome"
            | "data"
            | "file"
            | "http"
            | "https"
            | "jar"
            | "javascript"
            | "moz-extension"
            | "resource"
            | "view-source"
    );
    (!own).then(|| url.scheme().to_owned())
}

/// The scheme when `response` redirects to another app.
fn redirect_to_other_app(response: &Value) -> Option<String> {
    if !matches!(response["status"].as_u64(), Some(301..=303 | 307 | 308)) {
        return None;
    }
    let headers = response["headers"].as_array()?;
    let location = headers.iter().find(|header| {
        let name = header["name"].as_str();
        name.is_some_and(|name| name.eq_ignore_ascii_case("location"))
    })?;
    let value = location["value"]["value"].as_str()?;
    // BiDi encodes a header that is not UTF-8.
    if location["value"]["type"] == "base64" {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value)
            .ok()?;
        return other_app(&String::from_utf8_lossy(&bytes));
    }
    other_app(value)
}

/// How long after its response a page at a `data:` address that a page asked for
/// gets to show. It takes less than 0.1 seconds. A later one still shows, but
/// until then the tab does not say that it loads.
const DATA_SHOWN_WITHIN: Duration = Duration::from_secs(1);

/// The context and navigation of a load of a `data:` address that has its
/// response. When a page's link asked for it, Firefox may show nothing, and
/// reports no end then.
fn data_load(method: &str, p: &Value) -> Option<Value> {
    let url = p["request"]["url"].as_str()?;
    let loaded = method == "network.responseCompleted" && url.starts_with("data:");
    (loaded && p["navigation"].is_string())
        .then(|| json!({ "context": p["context"], "navigation": p["navigation"] }))
}

/// Ends the wait for the page of `loaded`, from [`data_load`], if it did not show.
/// Not while Firefox owes the engine an answer: it shows every page the engine
/// asks for. Whether nobody waits for the page any more.
fn settles(tabs: &Mutex<Tabs>, changes: &Notify, loaded: &Value) -> bool {
    let context = loaded["context"].as_str().unwrap_or_default();
    let mut tabs = lock(tabs);
    let Some(page) = tabs.0.get_mut(context) else {
        return true;
    };
    let waits = |opening: &Opening| loaded["navigation"] == opening.navigation;
    if page.asked > 0 && page.opening.as_ref().is_some_and(waits) {
        return false;
    }
    if page.keeps(loaded) {
        changes.notify_one();
    }
    true
}

/// Counts a load in [`Page::asked`] until it is dropped.
struct Asked(Arc<Mutex<Tabs>>, String);

impl Asked {
    fn new(tabs: &Arc<Mutex<Tabs>>, context: &str) -> Self {
        if let Some(page) = lock(tabs).0.get_mut(context) {
            page.asked += 1;
        }
        Self(tabs.clone(), context.to_owned())
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        if let Some(page) = lock(&self.0).0.get_mut(&self.1) {
            page.asked -= 1;
        }
    }
}

/// Applies one BiDi event to the tab it names; whether that changed its
/// document, its dialog or what it loads, ended its pick, or opened a popup.
/// Only top-level browsing contexts are tabs; a frame's console and network
/// entries and its dialogs go to its tab, and its navigations change nothing
/// there.
fn record(tabs: &mut Tabs, method: &str, p: &Value) -> bool {
    let context = p["context"]
        .as_str()
        .or_else(|| p["source"]["context"].as_str())
        .unwrap_or_default();
    match method {
        "browsingContext.contextCreated" => {
            if let Some(top) = p["parent"].as_str().and_then(|parent| tabs.top(parent)) {
                let url = p["url"].as_str().unwrap_or_default().to_owned();
                tabs.1.insert(context.to_owned(), Frame { top, url });
            } else if p["parent"].is_null()
                && let Some(user_context) = p["userContext"].as_str()
                && !tabs.0.contains_key(context)
                && (p["originalOpener"].is_string() || user_context != "default")
            {
                // A top-level context a page opened (`window.open`, a
                // `_blank` link). One the engine opens has no opener, and
                // neither has a link that Firefox itself opens for a click
                // with Shift: the answers to the engine's opens tell them
                // apart. A frame's popup is opened by the frame's tab.
                let opener = p["originalOpener"].as_str().and_then(|o| tabs.top(o));
                let popup = Popup {
                    user_context: user_context.to_owned(),
                    context: context.to_owned(),
                    window: p["clientWindow"].as_str().map(str::to_owned),
                    opener: opener.clone(),
                };
                tabs.0.insert(
                    context.to_owned(),
                    Page {
                        url: p["url"].as_str().unwrap_or("about:blank").to_owned(),
                        revision: 1,
                        opener,
                        ..Page::default()
                    },
                );
                let opening = tabs.4.iter().any(|of| of == user_context);
                if opening && !p["originalOpener"].is_string() {
                    tabs.5.push(popup);
                    return false;
                }
                tabs.list(popup);
                return true;
            }
            return false;
        }
        "browsingContext.contextDestroyed" => {
            tabs.0.remove(context);
            tabs.2.retain(|(_, c)| c != context);
            tabs.5.retain(|popup| popup.context != context);
            // A dialog goes with the frame that opened it.
            if let Some(frame) = tabs.1.remove(context)
                && let Some(page) = tabs.0.get(&frame.top)
            {
                close_dialog(page, context);
            }
            tabs.1.retain(|_, frame| frame.top != context);
            return false;
        }
        _ => {}
    }
    if method == "browsingContext.navigationCommitted"
        && let Some(frame) = tabs.1.get_mut(context)
    {
        frame.url = p["url"].as_str().unwrap_or_default().to_owned();
    }
    let top_level = tabs.0.contains_key(context);
    let frame_url = tabs.1.get(context).map(|frame| frame.url.clone());
    let Some(page) = tabs.top(context).and_then(|top| tabs.0.get_mut(&top)) else {
        return false;
    };
    match method {
        "browsingContext.navigationCommitted"
            if top_level
                && p["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with(CRASHED)) =>
        {
            // The tab keeps the page's address, which a reload loads again.
            page.opening = None;
            page.unfinished = false;
            page.pressed = None;
            page.composing = None;
            page.popup_in = None;
            page.dialog.send_replace(None);
            page.leave_pick();
            return true;
        }
        // The tab's URL stays whole: a snapshot compares it with the
        // document's, and a long data: URL is still that document.
        "browsingContext.navigationCommitted" if top_level => {
            page.revision += 1;
            page.url = p["url"].as_str().unwrap_or_default().to_owned();
            // Firefox's own pages, such as its error page, may never report
            // that they loaded.
            page.unfinished = !page.url.starts_with("about:");
            page.opening = None;
            // Neither can outlive its document.
            page.dialog.send_replace(None);
            page.leave_pick();
            return true;
        }
        "browsingContext.navigationStarted" => {
            // No page comes and Firefox reports no end, so the tab does not wait.
            if let Some(scheme) = p["url"].as_str().and_then(other_app) {
                page.log_unopened(&scheme);
                return false;
            }
            if !top_level {
                return false;
            }
            page.opening = Some(Opening {
                navigation: text(&p["navigation"]),
                url: text(&p["url"]),
            });
            return true;
        }
        "browsingContext.navigationFailed" | "browsingContext.downloadWillBegin" if top_level => {
            if method == "browsingContext.downloadWillBegin" {
                page.downloaded = p["navigation"].as_str().map(str::to_owned);
            }
            return page.keeps(p);
        }
        "browsingContext.load" if top_level => {
            return std::mem::take(&mut page.unfinished);
        }
        "browsingContext.userPromptOpened" => {
            let url = frame_url.as_deref().unwrap_or(&page.url);
            page.dialog.send_replace(shown_of(context, url, p));
            return true;
        }
        "browsingContext.userPromptClosed" => {
            close_dialog(page, context);
            return true;
        }
        "browsingContext.historyUpdated" | "browsingContext.fragmentNavigated" if top_level => {
            page.url = p["url"].as_str().unwrap_or_default().to_owned();
        }
        "script.message" if top_level && p["channel"] == pick::CHANNEL => {
            return page.picked(&p["data"]);
        }
        "script.message" if p["channel"] == passwords::BINDING => {
            let report = p["data"]["value"].as_str().unwrap_or_default();
            page.passwords.record(report);
        }
        "log.entryAdded" => {
            let level = match p["level"].as_str() {
                Some("debug") => Level::Debug,
                Some("warn") => Level::Warning,
                Some("error") => Level::Error,
                _ => Level::Info,
            };
            let url = p["stackTrace"]["callFrames"][0]["url"]
                .as_str()
                .map(bounded);
            push(
                &mut page.console,
                ConsoleMessage {
                    level,
                    text: text(&p["text"]),
                    url,
                },
            );
        }
        "network.beforeRequestSent" => {
            let request = &p["request"];
            push(
                &mut page.requests,
                NetworkRequest {
                    id: text(&request["request"]),
                    method: text(&request["method"]),
                    url: text(&request["url"]),
                    resource_type: request["destination"]
                        .as_str()
                        .filter(|d| !d.is_empty())
                        .map_or_else(|| "other".to_owned(), bounded),
                    status: None,
                    mime_type: None,
                    failure: None,
                    script: None,
                    messages: None,
                },
            );
            // Firefox does not report the start of a load of the address it
            // stopped loading before, only its request.
            if top_level && page.opening.is_none() && p["navigation"].is_string() {
                page.opening = Some(Opening {
                    navigation: text(&p["navigation"]),
                    url: text(&request["url"]),
                });
                return true;
            }
        }
        "network.responseStarted" | "network.responseCompleted" | "network.fetchError" => {
            let id = p["request"]["request"].as_str().unwrap_or_default();
            let failed = method == "network.fetchError";
            let status = p["response"]["status"].as_u64().map(|s| s as u16);
            // The log drops an old entry, and the page may still wait for it.
            let logged = page.requests.iter_mut().rev().find(|r| r.id == id);
            if let Some(entry) = logged {
                if failed {
                    entry.failure = Some(text(&p["errorText"]));
                } else {
                    entry.status = status;
                    entry.mime_type = p["response"]["mimeType"].as_str().map(bounded);
                }
            }
            // A page stays when the server has none to show instead, which
            // Firefox reports only as this response, or when its request
            // ended. (A request that failed brings an error page.)
            let none = failed || matches!(status, Some(204 | 205));
            // Nor is there one when it redirects to another app. Whether the
            // response then completes or fails depends on the app.
            let elsewhere = (method == "network.responseStarted" && p["navigation"].is_string())
                .then(|| redirect_to_other_app(&p["response"]))
                .flatten();
            if let Some(scheme) = &elsewhere {
                page.log_unopened(scheme);
            }
            return (none || elsewhere.is_some()) && page.keeps(p);
        }
        _ => {}
    }
    false
}

/// Forgets the dialog the document of `context` had open.
fn close_dialog(page: &Page, context: &str) {
    page.dialog
        .send_if_modified(|open| open.take_if(|open| open.context == context).is_some());
}

fn push<T>(list: &mut VecDeque<T>, entry: T) {
    if list.len() == MAX_ENTRIES {
        list.pop_front();
    }
    list.push_back(entry);
}

fn text(value: &Value) -> String {
    value.as_str().map(bounded).unwrap_or_default()
}

fn bounded(s: &str) -> String {
    let mut end = s.len().min(MAX_TEXT);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

impl Engine for Firefox {
    type Context = FirefoxContext;

    fn name(&self) -> &'static str {
        "firefox"
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn listening_ports(&self) -> &[u16] {
        &self.ports
    }

    async fn create_context(&self) -> Result<FirefoxContext> {
        let created = self
            .bidi
            .call("browser.createUserContext", json!({}), CALL)
            .await?;
        let user_context = created["userContext"]
            .as_str()
            .ok_or_else(|| engine("createUserContext gave no id"))?
            .to_owned();
        // The snapshot script watches each document from its start: a
        // password typed into it stays masked, also once the page shows it.
        let dom = dom_function();
        let watch = format!(
            "() => {{ ({dom})('visible', 0); {}(false); {}(); }}",
            drive::SWALLOW,
            drive::LINKS
        );
        let params = json!({
            "functionDeclaration": watch,
            "userContexts": [user_context],
            "sandbox": SANDBOX,
        });
        self.bidi
            .call("script.addPreloadScript", params, CALL)
            .await?;
        Ok(FirefoxContext {
            bidi: self.bidi.clone(),
            tabs: self.tabs.clone(),
            next_ref: self.next_ref.clone(),
            changes: self.changes.clone(),
            mouse: self.mouse.clone(),
            downloads: self.downloads.clone(),
            feeds: self.feeds.clone(),
            files: Mutex::default(),
            user_context,
            opened: Arc::default(),
        })
    }

    fn exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst) || self.bidi.closed()
    }
}

pub struct FirefoxContext {
    bidi: Arc<Bidi>,
    tabs: Arc<Mutex<Tabs>>,
    next_ref: Arc<AtomicU64>,
    changes: Arc<Notify>,
    mouse: Arc<drive::Mouse>,
    downloads: Arc<files::Downloads>,
    feeds: files::Feeds,
    files: Mutex<Option<files::Files>>,
    user_context: String,
    opened: Arc<Mutex<Opened>>,
}

/// A context's tabs in the order they opened: service tab id and BiDi browsing
/// context, and the counter for the next id.
type Opened = (Vec<(TabId, String)>, u64);

/// [`FirefoxContext::adopt_popups`], without their windows.
fn adopt(tabs: &Mutex<Tabs>, opened: &Mutex<Opened>, user_context: &str) {
    let mut opened = lock(opened);
    let mut tabs = lock(tabs);
    let mine = tabs.2.extract_if(.., |(of, _)| of == user_context);
    for (_, context) in mine {
        opened.1 += 1;
        let tab = TabId(format!("t{}", opened.1));
        opened.0.push((tab, context));
    }
}

/// Evaluates `expression` in the sandbox of a browsing context; its string
/// result. For `activated` see [`FirefoxContext::evaluate_as`].
async fn run_script(
    bidi: &Bidi,
    context: &str,
    expression: String,
    activated: bool,
) -> Result<String> {
    let params = json!({
        "expression": expression,
        "target": { "context": context, "sandbox": SANDBOX },
        "awaitPromise": false,
        "resultOwnership": "none",
        "userActivation": activated,
    });
    let result = bidi.call("script.evaluate", params, CALL).await?;
    match result["type"].as_str() {
        Some("success") => result["result"]["value"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| engine("page script returned no string")),
        _ => Err(engine(format!(
            "{SCRIPT_FAILED}: {}",
            result["exceptionDetails"]["text"]
                .as_str()
                .unwrap_or("unknown exception")
        ))),
    }
}

impl Drop for FirefoxContext {
    fn drop(&mut self) {
        let (bidi, user_context) = (self.bidi.clone(), self.user_context.clone());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let params = json!({ "userContext": user_context });
                let _ = bidi.call("browser.removeUserContext", params, CALL).await;
            });
        }
    }
}

/// A tab Firefox created for an open. Dropped before the open is `done`, it
/// closes the tab: whoever asked for it never gets its id.
struct NewTab {
    bidi: Arc<Bidi>,
    tabs: Arc<Mutex<Tabs>>,
    opened: Arc<Mutex<Opened>>,
    context: String,
    done: bool,
}

impl NewTab {
    async fn create(
        bidi: Arc<Bidi>,
        tabs: Arc<Mutex<Tabs>>,
        opened: Arc<Mutex<Opened>>,
        changes: Arc<Notify>,
        params: Value,
    ) -> Result<Self> {
        let user_context = params["userContext"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        lock(&tabs).4.push(user_context.clone());
        // However late the answer comes; it fails once Firefox is gone.
        let created = bidi
            .call("browsingContext.create", params, Duration::MAX)
            .await;
        let context = created.as_ref().ok().and_then(|c| c["context"].as_str());
        if lock(&tabs).answered(&user_context, context) {
            changes.notify_one();
        }
        let context = context.map(str::to_owned);
        created?;
        let context = context.ok_or_else(|| engine("browsingContext.create gave no context"))?;
        Ok(Self {
            bidi,
            tabs,
            opened,
            context,
            done: false,
        })
    }
}

impl Drop for NewTab {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        lock(&self.opened).0.retain(|(_, c)| *c != self.context);
        lock(&self.tabs).0.remove(&self.context);
        self.bidi
            .tell("browsingContext.close", json!({ "context": self.context }));
    }
}

#[derive(Deserialize)]
struct Projection {
    url: String,
    text: String,
    issued: u64,
    #[serde(default)]
    stale: bool,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum InputResult {
    Ok,
    Stale,
    Hidden,
    Rejected { reason: String },
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum ValueResult {
    Ok { value: String },
    Stale,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum SelectResult {
    Ok { value: String, label: String },
    Stale,
    Rejected { reason: String },
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum BoxResult {
    Ok { rect: [f64; 4] },
    Stale,
    Hidden,
}

/// The document box of a snapshot node, so a capture of the document
/// holds all of an element larger than the viewport.
const ELEMENT_BOX: &str = "(number) => {
    const node = globalThis.__clastPage?.nodes.get(number);
    if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
    const r = node.getBoundingClientRect();
    if (!r.width || !r.height) return JSON.stringify({ status: 'hidden' });
    const rect = [r.x + scrollX, r.y + scrollY, r.width, r.height];
    return JSON.stringify({ status: 'ok', rect });
}";

/// Whether the DOM projection's click would pass its checks before the hit
/// test, read without moving the focus or scrolling: `"true"` or `"false"`.
const CLICKABLE: &str = "(number) => {
    const node = globalThis.__clastPage?.nodes.get(number);
    if (!node?.isConnected) return 'false';
    const r = node.getBoundingClientRect();
    if (!r.width || !r.height || getComputedStyle(node).visibility !== 'visible') return 'false';
    const disabled = node.matches(':disabled') || node.getAttribute('aria-disabled') === 'true';
    return String(!disabled);
}";

impl FirefoxContext {
    /// The browsing context behind `tab`, if it is still open.
    fn context(&self, tab: &TabId) -> Result<String> {
        let opened = lock(&self.opened);
        let context = opened
            .0
            .iter()
            .find(|(id, _)| id == tab)
            .map(|(_, context)| context.clone())
            .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))?;
        if lock(&self.tabs).0.contains_key(&context) {
            Ok(context)
        } else {
            Err(EngineError::UnknownTab(tab.0.clone()))
        }
    }

    /// Lists the popups pages of this context opened since the last call,
    /// each as the next tab.
    fn adopt_popups(&self) {
        adopt(&self.tabs, &self.opened, &self.user_context);
        let _ = self.settling_popups();
    }

    /// Gives the windows of new popups the size of the others, whatever the page
    /// asked for, and the front to `context`, where an input goes, or to the tab
    /// a person went on to: Enter presses a button and an element tells of its
    /// focus only in the window in front. An input waits for that; what is under
    /// way goes on when its call is dropped.
    async fn settle_popups(&self, context: &str) {
        if let Some(settling) = self.settling_popups() {
            let _ = settling.await;
        }
        // Firefox tells of a popup only some time after it opened its window.
        self.mouse.front_for(&self.bidi, context).await;
    }

    fn settling_popups(&self) -> Option<tokio::task::JoinHandle<()>> {
        if lock(&self.tabs).3.is_empty() && self.mouse.popups.try_lock().is_ok() {
            return None;
        }
        let (bidi, tabs) = (self.bidi.clone(), self.tabs.clone());
        let mouse = self.mouse.clone();
        Some(tokio::spawn(async move {
            let mut unsized_yet = mouse.popups.lock().await;
            let new = std::mem::take(&mut lock(&tabs).3);
            let any = !new.is_empty();
            for (window, popup, opener) in new {
                mouse
                    .settle_popup(&bidi, window, &popup, opener, &mut unsized_yet)
                    .await;
            }
            drop(unsized_yet);
            if any {
                tokio::spawn(async move { mouse.settle_late_popups(&bidi).await });
            }
        }))
    }

    /// The tabs this context has open now, from the browsing contexts it
    /// tracks: no page script runs, so a page that never answers is listed
    /// like any other.
    pub fn tab_ids(&self) -> Vec<TabId> {
        self.adopt_popups();
        let opened: Vec<(TabId, String)> = lock(&self.opened).0.clone();
        let tabs = lock(&self.tabs);
        opened
            .into_iter()
            .filter(|(_, context)| tabs.0.contains_key(context))
            .map(|(id, _)| id)
            .collect()
    }

    /// The tab whose page opened `tab`, while this context still lists it.
    /// A closed opener keeps its name; one closed by a client has none.
    pub fn opener(&self, tab: &TabId) -> Option<TabId> {
        let context = self.context(tab).ok()?;
        let opener = lock(&self.tabs).0.get(&context)?.opener.clone()?;
        lock(&self.opened)
            .0
            .iter()
            .find(|(_, c)| *c == opener)
            .map(|(id, _)| id.clone())
    }

    /// Resolves once a [`Status`] changed, a pick ended or a popup opened.
    pub async fn changed(&self) {
        self.changes.notified().await;
    }

    pub fn status(&self, tab: &TabId) -> Result<Status> {
        let context = self.context(tab)?;
        let status = self.page(&context, |page| Status {
            crashed: false,
            url: page.url.clone(),
            revision: page.revision,
            dialog: page
                .dialog
                .borrow()
                .as_ref()
                .map(|d| (d.id, d.dialog.clone())),
            opening: page.opening.as_ref().map(|opening| opening.url.clone()),
            unfinished: page.unfinished,
        })?;
        // Read last: a new document ends the crash before it changes the rest.
        let crashed = self.bidi.crashed(&context);
        Ok(Status { crashed, ..status })
    }

    /// The tab id the service knows a browsing context by.
    fn tab_of(&self, context: &str) -> String {
        lock(&self.opened)
            .0
            .iter()
            .find(|(_, c)| c == context)
            .map_or_else(|| context.to_owned(), |(id, _)| id.0.clone())
    }

    fn page<T>(&self, context: &str, read: impl FnOnce(&Page) -> T) -> Result<T> {
        let page = lock(&self.tabs).0.get(context).map(read);
        page.ok_or_else(|| EngineError::UnknownTab(self.tab_of(context)))
    }

    /// A BiDi command; a tab that closed meanwhile is named by its tab id.
    async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.named(self.bidi.call(method, params, timeout).await)
    }

    /// `result`; a tab it does not know is named by its tab id.
    fn named<T>(&self, result: Result<T>) -> Result<T> {
        match result {
            Err(EngineError::UnknownTab(context)) => {
                Err(EngineError::UnknownTab(self.tab_of(&context)))
            }
            result => result,
        }
    }

    /// Evaluates `expression` in the tab's sandbox; its string result.
    async fn evaluate(&self, context: &str, expression: String) -> Result<String> {
        self.evaluate_as(context, expression, false).await
    }

    /// [`Self::evaluate`]; with `activated`, the page first gets the user
    /// activation a person's click gives it, which lets it open one tab.
    async fn evaluate_as(
        &self,
        context: &str,
        expression: String,
        activated: bool,
    ) -> Result<String> {
        self.named(run_script(&self.bidi, context, expression, activated).await)
    }

    /// Runs one operation of the DOM projection with a JSON `argument`.
    async fn dom<T: for<'de> Deserialize<'de>>(
        &self,
        context: &str,
        operation: &str,
        argument: Value,
    ) -> Result<T> {
        self.dom_as(context, operation, argument, false).await
    }

    /// [`Self::dom`], with user activation as [`Self::evaluate_as`] gives it.
    async fn dom_as<T: for<'de> Deserialize<'de>>(
        &self,
        context: &str,
        operation: &str,
        argument: Value,
        activated: bool,
    ) -> Result<T> {
        let function = dom_function();
        let call = format!("({function})({operation:?}, {argument})");
        let json = self.evaluate_as(context, call, activated).await?;
        from_page_json(&json).map_err(|e| engine(format!("invalid page script result: {e}")))
    }

    /// The ref's number and whether this tab issued it before, for telling
    /// a stale ref from an unknown one.
    fn number(&self, context: &str, r: &str) -> Result<(u64, bool)> {
        let number = ref_number(r).ok_or_else(|| EngineError::UnknownRef(r.to_owned()))?;
        Ok((number, self.page(context, |p| p.was_issued(number))?))
    }

    async fn input(&self, context: &str, r: &str, operation: &str, argument: Value) -> Result<()> {
        self.input_as(context, r, operation, argument, false).await
    }

    /// [`Self::input`], with user activation as [`Self::evaluate_as`] gives it.
    async fn input_as(
        &self,
        context: &str,
        r: &str,
        operation: &str,
        argument: Value,
        activated: bool,
    ) -> Result<()> {
        self.mouse.agent_in(context);
        self.settle_popups(context).await;
        let (number, issued) = self.number(context, r)?;
        let mut argument = argument;
        argument
            .as_array_mut()
            .expect("an argument list")
            .insert(0, number.into());
        match self.dom_as(context, operation, argument, activated).await? {
            InputResult::Ok => Ok(()),
            InputResult::Stale => Err(self.stale(context, r, issued).await),
            InputResult::Hidden => Err(EngineError::NotInteractable(
                r.to_owned(),
                "element has no visible box".into(),
            )),
            InputResult::Rejected { reason } => {
                Err(EngineError::NotInteractable(r.to_owned(), reason))
            }
        }
    }

    /// Refuses a screenshot of the document `revision` once another replaced it.
    fn still_shows(&self, context: &str, revision: u64) -> Result<()> {
        if self.page(context, |p| p.revision)? != revision {
            return Err(engine("page changed during screenshot; retry"));
        }
        Ok(())
    }

    /// A picture of the document `revision`.
    async fn capture(&self, context: &str, revision: u64, area: &Area) -> Result<Screenshot> {
        let mut params = json!({ "context": context, "origin": "viewport" });
        match area {
            Area::Viewport => {}
            Area::FullPage => params["origin"] = json!("document"),
            Area::Recording(_) => return Err(engine("Firefox has no element recording stream")),
            Area::Element(r) => {
                let (number, issued) = self.number(context, r)?;
                let measure = format!("({ELEMENT_BOX})({number})");
                let found = from_page_json(&self.evaluate(context, measure).await?)
                    .map_err(|e| engine(format!("invalid element box: {e}")))?;
                let [x, y, width, height] = match found {
                    BoxResult::Ok { rect } => rect,
                    BoxResult::Stale => return Err(self.stale(context, r, issued).await),
                    BoxResult::Hidden => {
                        return Err(EngineError::NotInteractable(
                            r.clone(),
                            "element has no visible box".into(),
                        ));
                    }
                };
                params["origin"] = json!("document");
                params["clip"] =
                    json!({ "type": "box", "x": x, "y": y, "width": width, "height": height });
            }
        }
        let shot = self
            .call("browsingContext.captureScreenshot", params, CALL)
            .await?;
        let png = base64::engine::general_purpose::STANDARD
            .decode(shot["data"].as_str().unwrap_or_default())
            .map_err(|e| engine(format!("invalid screenshot data: {e}")))?;
        self.still_shows(context, revision)?;
        Ok(Screenshot {
            png,
            revision,
            element: None,
            geometry: None,
        })
    }

    /// Whether a script ran in the blank page Firefox shows in the moment before
    /// it tells of a crash.
    async fn went_blank(&self, context: &str) -> bool {
        const BLANK: &str = "about:blank";
        if !matches!(self.page(context, |page| page.url != BLANK), Ok(true)) {
            return false;
        }
        let url = self.evaluate(context, "location.href".into());
        match tokio::time::timeout(drive::FRAME_WITHIN, url).await {
            Ok(Ok(url)) => url == BLANK && self.bidi.tells_of_crash(context).await,
            Ok(Err(EngineError::PageCrashed)) => true,
            _ => false,
        }
    }

    /// Why the page has no `r`.
    async fn stale(&self, context: &str, r: &str, issued: bool) -> EngineError {
        if issued && self.went_blank(context).await {
            return EngineError::PageCrashed;
        }
        stale(r, issued)
    }

    /// Sends a navigation, again when Firefox gave it up because the page before
    /// it crashed. A page that crashes as it loads is not loaded again.
    fn go(
        &self,
        method: &'static str,
        params: Value,
    ) -> impl Future<Output = Result<Value>> + Send + use<> {
        let (bidi, tabs) = (self.bidi.clone(), self.tabs.clone());
        async move {
            let context = params["context"].as_str().unwrap_or_default().to_owned();
            let page = || {
                let tabs = lock(&tabs);
                let page = tabs.0.get(&context)?;
                Some((page.revision, page.url.clone(), page.opening.is_some()))
            };
            let revision = || page().map(|(revision, ..)| revision);
            let before = revision();
            let _asked = Asked::new(&tabs, &context);
            let sent = bidi.call(method, params.clone(), LOAD).await;
            // Sent again, a step in the history would go one entry further.
            let again = method != "browsingContext.traverseHistory" && revision() == before;
            if !again || !matches!(sent, Err(EngineError::PageCrashed)) {
                return sent;
            }
            // That of a reload is the address the tab kept.
            let url = params["url"].as_str().map(str::to_owned);
            let url = url.or_else(|| Some(page()?.1)).unwrap_or_default();
            let data = |scheme: &str| scheme.eq_ignore_ascii_case("data:");
            if !url.get(..5).is_some_and(data) {
                return bidi.call(method, params, LOAD).await;
            }
            // Firefox's crash page takes no `data:` address. A blank page does.
            let load = |url: &str, wait: &Value| {
                let params = json!({ "context": context, "url": url, "wait": wait });
                bidi.call("browsingContext.navigate", params, LOAD)
            };
            let blank = load("about:blank", &"complete".into()).await?;
            match page() {
                Some((_, now, false)) if now == "about:blank" => load(&url, &params["wait"]).await,
                // A newer load took its place.
                _ => Ok(blank),
            }
        }
    }

    /// The first of `count` ref numbers no page has.
    fn reserve_refs(&self, count: u64) -> Result<u64> {
        let first = self.next_ref.fetch_add(count, Ordering::Relaxed);
        if first > MAX_JS_INTEGER - count {
            return Err(engine("page reference space exhausted"));
        }
        Ok(first)
    }

    async fn snapshot_of(
        &self,
        tab: &TabId,
        root: Option<&str>,
        show_revealed_passwords: bool,
    ) -> Result<PageSnapshot> {
        let context = self.awake(tab).await?;
        let (url, revision) = self.page(&context, |p| (p.url.clone(), p.revision))?;
        let root = root
            .map(|r| self.number(&context, r).map(|n| (r, n)))
            .transpose()?;
        let first = self.reserve_refs(REF_BATCH)?;
        let argument = json!([
            first,
            root.map(|(_, (number, _))| number),
            show_revealed_passwords
        ]);
        let projection: Projection = self.dom(&context, "snapshot", argument).await?;
        // As on WebKit: the document the script read must be the one the
        // events describe, whatever order the processes reported them in.
        if projection.url != url || self.page(&context, |p| p.revision)? != revision {
            // Firefox shows a blank page before it tells of a crash.
            if projection.url == "about:blank" && self.bidi.tells_of_crash(&context).await {
                return Err(EngineError::PageCrashed);
            }
            return Err(engine("page changed during snapshot; retry"));
        }
        if projection.stale {
            let (r, (_, issued)) = root.expect("only a rooted snapshot is stale");
            return Err(stale(r, issued));
        }
        if projection.issued > REF_BATCH {
            return Err(engine("invalid snapshot reference count"));
        }
        if projection.issued > 0 {
            let mut tabs = lock(&self.tabs);
            if let Some(page) = tabs.0.get_mut(&*context) {
                page.issue(first..first + projection.issued);
            }
        }
        Ok(PageSnapshot {
            held: None,
            url,
            text: projection.text,
            revision,
        })
    }
}

fn ref_number(reference: &str) -> Option<u64> {
    reference
        .strip_prefix('e')
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| *n > 0 && *n <= MAX_JS_INTEGER && reference == format!("e{n}"))
}

fn stale(r: &str, issued: bool) -> EngineError {
    if issued {
        EngineError::StaleRef(r.to_owned())
    } else {
        EngineError::UnknownRef(r.to_owned())
    }
}

/// WebDriver key values for the named keys a [`Chord`] may end in.
fn key_value(key: &str) -> &str {
    match key {
        "Enter" => "\u{E007}",
        "Tab" => "\u{E004}",
        "Backspace" => "\u{E003}",
        "Delete" => "\u{E017}",
        "Escape" => "\u{E00C}",
        "ArrowLeft" => "\u{E012}",
        "ArrowUp" => "\u{E013}",
        "ArrowRight" => "\u{E014}",
        "ArrowDown" => "\u{E015}",
        "Home" => "\u{E011}",
        "End" => "\u{E010}",
        "PageUp" => "\u{E00E}",
        "PageDown" => "\u{E00F}",
        // A letter, a digit or the space: the character itself.
        other => other,
    }
}

/// Key actions pressing `chord`: modifiers down, the key, modifiers up.
fn chord_actions(chord: &Chord) -> Vec<Value> {
    // The page runs on this machine's platform.
    let modifiers = chord.modifiers(cfg!(target_os = "macos"));
    let held: Vec<&str> = [
        (CONTROL, "\u{E009}"),
        (ALT, "\u{E00A}"),
        (META, "\u{E03D}"),
        (SHIFT, "\u{E008}"),
    ]
    .into_iter()
    .filter(|(bit, _)| modifiers & bit != 0)
    .map(|(_, value)| value)
    .collect();
    let key = key_value(&chord.key.key);
    let down = held
        .iter()
        .chain([&key])
        .map(|v| json!({ "type": "keyDown", "value": v }));
    let up = held
        .iter()
        .rev()
        .map(|v| json!({ "type": "keyUp", "value": v }));
    down.chain([json!({ "type": "keyUp", "value": key })])
        .chain(up)
        .collect()
}

impl Context for FirefoxContext {
    /// Call it before the first tab opens.
    fn set_app_requests(&self, requests: Arc<dyn AppRequests>) {
        let source = files::Source {
            bidi: self.bidi.clone(),
            tabs: self.tabs.clone(),
            opened: self.opened.clone(),
            user_context: self.user_context.clone(),
            downloads: self.downloads.clone(),
        };
        let files = files::Files::start(source, &self.feeds, requests);
        *lock(&self.files) = Some(files);
    }

    async fn crashed(&self, tab: &TabId) -> Result<bool> {
        Ok(self.status(tab)?.crashed)
    }

    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        // A window of its own: Firefox sends the mouse to the tab in front of
        // a window. One created behind the others keeps the focus in its
        // address bar.
        let params = json!({
            "type": "window",
            "userContext": self.user_context,
            "background": false,
        });
        // In a task, which takes the answer also when this call is dropped or
        // gives up first: only the answer names the tab to close then.
        let creating = tokio::spawn(NewTab::create(
            self.bidi.clone(),
            self.tabs.clone(),
            self.opened.clone(),
            self.changes.clone(),
            params,
        ));
        let mut new = tokio::time::timeout(CALL, creating)
            .await
            .map_err(|_| EngineError::Timeout(format!("opening a tab took over {CALL:?}")))?
            .map_err(|e| engine(format!("open a tab: {e}")))??;
        let context = new.context.clone();
        self.mouse.opened(&self.bidi, &context).await;
        // Firefox gives a new window the size that one was given last, also by a
        // page that resized its popup.
        if let Ok(window) = self.window(&context).await {
            drive::fill_screen(&self.bidi, &window).await;
        }
        let tab = {
            let mut opened = lock(&self.opened);
            opened.1 += 1;
            let tab = TabId(format!("t{}", opened.1));
            opened.0.push((tab.clone(), context));
            tab
        };
        if let Some(url) = url
            && let Err(e) = self.navigate(&tab, url).await
            // A page that opened a dialog as it loaded is there.
            && !matches!(e, EngineError::DialogOpened(_))
        {
            return Err(e);
        }
        new.done = true;
        Ok(tab)
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        let context = self.context(tab)?;
        let until = Instant::now() + CALL;
        let (title, url, revision) = loop {
            let before = self.page(&context, |p| p.revision)?;
            let title = self.evaluate(&context, "JSON.stringify(document.title)".into());
            let title = match title.await {
                Ok(title) => {
                    from_page_json(&title).map_err(|e| engine(format!("invalid title: {e}")))?
                }
                Err(EngineError::PageCrashed) => String::new(),
                Err(e) => return Err(e),
            };
            let (url, revision) = self.page(&context, |p| (p.url.clone(), p.revision))?;
            // Otherwise it can be the title of the document before.
            if revision == before {
                break (title, url, revision);
            }
            if Instant::now() >= until {
                return Err(EngineError::Timeout("the page keeps being replaced".into()));
            }
        };
        // This engine has no back or forward (no History capability), and a
        // page's own history API cannot see entries of other origins.
        Ok(TabInfo {
            url,
            title,
            revision,
            can_go_back: false,
            can_go_forward: false,
            opener: self.opener(tab),
        })
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        self.adopt_popups();
        let ids: Vec<TabId> = lock(&self.opened)
            .0
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        let mut tabs = Vec::new();
        for id in ids {
            match self.tab_info(&id).await {
                Ok(info) => tabs.push((id, info)),
                Err(EngineError::UnknownTab(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(tabs)
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        let context = self.context(tab)?;
        clast_browser_engine::may_start()?;
        if let Some(files) = &*lock(&self.files) {
            files.close_tab(tab);
        }
        lock(&self.opened).0.retain(|(id, _)| id != tab);
        lock(&self.tabs).0.remove(&context);
        self.call("browsingContext.close", json!({ "context": context }), CALL)
            .await?;
        Ok(())
    }

    async fn wake(&self, tab: &TabId) -> Result<()> {
        self.awake(tab).await.map(drop)
    }

    async fn freeze_idle(&self, idle: Duration) -> Result<Vec<TabId>> {
        self.adopt_popups();
        Ok(self.rest_unused(idle).await)
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        let context = self.awake(tab).await?;
        let params = json!({ "context": *context, "url": url, "wait": "complete" });
        clast_browser_engine::may_start()?;
        let load = self.go("browsingContext.navigate", params);
        match self.named(self.unless_dialog(&context, load).await) {
            Ok(loaded) => {
                let downloaded = self.page(&context, |page| page.downloaded.clone())?;
                match downloaded.is_some_and(|navigation| loaded["navigation"] == navigation) {
                    true => Err(EngineError::NavigationFailed(DOWNLOAD_STARTED.into())),
                    false => Ok(()),
                }
            }
            Err(EngineError::Engine(message)) => Err(EngineError::NavigationFailed(message)),
            Err(e) => Err(e),
        }
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        self.snapshot_of(tab, None, false).await
    }

    async fn snapshot_root(&self, tab: &TabId, r: &str) -> Result<PageSnapshot> {
        self.snapshot_of(tab, Some(r), false).await
    }

    async fn snapshot_with_revealed_passwords(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> Result<PageSnapshot> {
        self.snapshot_of(tab, root, true).await
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let context = self.awake(tab).await?;
        self.unless_dialog(&context, async {
            // The click's user activation comes before its script runs, so
            // an element the probe rejects gets none; the click then reports
            // why. A covered element, or one that changes between the two
            // calls, still gets it. The check moves no focus, so the page's focus
            // handlers run in the click, with the activation.
            let (number, _) = self.number(&context, r)?;
            let probe = format!("({CLICKABLE})({number})");
            let activated = self.evaluate(&context, probe).await? == "true";
            self.input_as(&context, r, "click", json!([]), activated)
                .await
        })
        .await
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let context = self.awake(tab).await?;
        self.unless_dialog(&context, self.input(&context, r, "type", json!([text])))
            .await
    }

    async fn press(&self, tab: &TabId, r: Option<&str>, key: &Chord) -> Result<()> {
        let context = self.awake(tab).await?;
        self.unless_dialog(&context, async {
            let keys = self.agent_keys(&context).await?;
            match r {
                Some(r) => self.input(&context, r, "focus", json!([])).await?,
                None => {
                    self.mouse.agent_in(&context);
                    self.settle_popups(&context).await;
                }
            }
            match key.key.code.as_str() {
                "Enter" | "Space" => self.press_control(&context, key).await?,
                _ => {
                    let chord = chord_actions(key);
                    self.type_in(&context, &context, "keyboard", chord).await?;
                }
            }
            self.named(keys.let_go().await)
        })
        .await
    }

    async fn fill(&self, tab: &TabId, r: &str, text: &str) -> Result<String> {
        let context = self.awake(tab).await?;
        self.unless_dialog(&context, async {
            // Focus and select all of the field, then replace the selection.
            self.input(&context, r, "fill", json!([])).await?;
            if text.is_empty() {
                let delete = [
                    json!({ "type": "keyDown", "value": "\u{E017}" }),
                    json!({ "type": "keyUp", "value": "\u{E017}" }),
                ];
                let keys = self.agent_keys(&context).await?;
                self.type_in(&context, &context, "keyboard", delete.to_vec())
                    .await?;
                return self.named(keys.let_go().await);
            }
            self.input(&context, r, "type", json!([text])).await
        })
        .await?;
        let (number, issued) = self.number(&context, r)?;
        match self.dom(&context, "value", json!(number)).await? {
            ValueResult::Ok { value } => Ok(value),
            ValueResult::Stale => Err(self.stale(&context, r, issued).await),
        }
    }

    async fn select_option(&self, tab: &TabId, r: &str, option: &str) -> Result<SelectedOption> {
        let context = self.awake(tab).await?;
        let (number, issued) = self.number(&context, r)?;
        let choose = self.dom(&context, "select_option", json!([number, option]));
        match self.unless_dialog(&context, choose).await? {
            SelectResult::Ok { value, label } => Ok(SelectedOption { value, label }),
            SelectResult::Stale => Err(self.stale(&context, r, issued).await),
            SelectResult::Rejected { reason } => {
                Err(EngineError::NotInteractable(r.to_owned(), reason))
            }
        }
    }

    async fn dialog(&self, tab: &TabId) -> Result<Option<Dialog>> {
        Ok(self.identified_dialog(tab).await?.map(|(_, dialog)| dialog))
    }

    async fn identified_dialog(&self, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
        Ok(self.status(tab)?.dialog)
    }

    async fn opening(&self, tab: &TabId) -> Result<bool> {
        Ok(self.status(tab)?.opening.is_some())
    }

    async fn loading(&self, tab: &TabId) -> Result<bool> {
        let status = self.status(tab)?;
        Ok(status.opening.is_some() || status.unfinished)
    }

    async fn answer_dialog(&self, tab: &TabId, accept: bool, text: Option<&str>) -> Result<()> {
        self.answer(tab, None, accept, text).await
    }

    async fn answer_identified_dialog(
        &self,
        tab: &TabId,
        id: u64,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        self.answer(tab, Some(id), accept, text).await
    }

    async fn drive(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_press(tab, input, Press::default(), false).await
    }

    async fn undo(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        // An empty composition also brings the tab to the front, for a person
        // who takes it. One that only cancels must not.
        if matches!(input, DriveInput::Compose { text, .. } if text.is_empty()) {
            self.composed(&self.in_use(tab)?).await;
            return Ok(Driven::Done);
        }
        self.drive_input(tab, input, Press::default(), false).await
    }

    async fn drive_popups(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_press(tab, input, Press::default(), true).await
    }

    async fn drive_press(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        self.person_in(tab, input)?;
        self.drive_input(tab, input, press, popups).await
    }

    /// The result waits at [`FirefoxContext::pick_ends`]: this engine has no
    /// event stream.
    async fn pick_start(&self, tab: &TabId) -> Result<()> {
        self.start_pick(tab).await
    }

    async fn pick_cancel(&self, tab: &TabId) -> Result<()> {
        self.end_pick(tab).await
    }

    async fn picking(&self, tab: &TabId) -> Result<bool> {
        self.page(&self.context(tab)?, |page| page.picking.is_some())
    }

    async fn find_anchor(&self, tab: &TabId, anchor: &str) -> Result<Option<String>> {
        Ok(match self.look_up(tab, "find", anchor).await? {
            AnchorMatch::Found { r#ref } => Some(r#ref),
            _ => None,
        })
    }

    async fn lookup_anchor(&self, tab: &TabId, anchor: &str) -> Result<AnchorMatch> {
        self.look_up(tab, "lookup", anchor).await
    }

    async fn set_viewport(&self, tab: &TabId, viewport: Option<Viewport>) -> Result<()> {
        let context = self.awake(tab).await?;
        let sizing = self.page(&context, |page| page.sizing.clone())?;
        let mut sizing = sizing.lock().await;
        if sizing.explicit == viewport && !sizing.unsure {
            return Ok(());
        }
        let size = viewport.map(|view| json!({ "width": view.width, "height": view.height }));
        let ratio = viewport.map(|view| view.scale).or(sizing.automatic_scale);
        let params = json!({ "context": *context, "viewport": size, "devicePixelRatio": ratio });
        clast_browser_engine::may_start()?;
        sizing.unsure = true;
        self.call("browsingContext.setViewport", params, CALL)
            .await?;
        sizing.explicit = viewport;
        sizing.unsure = false;
        Ok(())
    }

    async fn viewport(&self, tab: &TabId) -> Result<[f64; 2]> {
        self.viewport_size(&self.awake(tab).await?).await
    }

    async fn screenshot(&self, tab: &TabId, area: &Area) -> Result<Screenshot> {
        let context = self.awake(tab).await?;
        let revision = self.page(&context, |p| p.revision)?;
        match self.capture(&context, revision, area).await {
            // Firefox gives a capture up when a frame's process ends under it.
            // Had the page's own ended, this would be `PageCrashed`.
            Err(EngineError::Engine(m)) if m.contains("Unable to capture screenshot") => {
                self.still_shows(&context, revision)?;
                self.capture(&context, revision, area).await
            }
            shot => shot,
        }
    }

    async fn console(&self, tab: &TabId) -> Result<Recorded<ConsoleMessage>> {
        let context = self.in_use(tab)?;
        self.page(&context, |p| Recorded {
            entries: p.console.iter().cloned().collect(),
            missed_events: false,
        })
    }

    async fn network(&self, tab: &TabId) -> Result<Recorded<NetworkRequest>> {
        let context = self.in_use(tab)?;
        self.page(&context, |p| Recorded {
            entries: p.requests.iter().cloned().collect(),
            missed_events: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    /// On a loaded machine Firefox listens long before its startup is done,
    /// and only then answers `session.new`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_may_take_longer_than_an_ordinary_call() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("firefox");
        // Another process writes the script: a concurrent test's fork could
        // hold this one's descriptor open, and the script would not start.
        let script = format!(
            "#!/bin/sh\necho 'WebDriver BiDi listening on ws://127.0.0.1:{port}' >&2\nexec sleep 600\n"
        );
        let written = std::process::Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$2" && chmod +x "$2""#, "sh"])
            .arg(script)
            .arg(&exe)
            .status()
            .unwrap();
        assert!(written.success());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let call: Value = serde_json::from_str(&text).unwrap();
                if call["method"] == "session.new" {
                    tokio::time::pause();
                    tokio::time::advance(CALL + Duration::from_secs(1)).await;
                    tokio::time::resume();
                }
                let answer = json!({ "type": "success", "id": call["id"], "result": {} });
                let _ = socket.send(Message::text(answer.to_string())).await;
            }
        });

        Firefox::launch(&exe).await.unwrap();
    }

    /// A context whose Firefox creates the tabs 1, 2, … each once `create` lets
    /// it, never answers a load of `http://hangs`, fails one of `http://fails`
    /// and gives the first screenshot up, and the calls this Firefox gets, each
    /// with its tab.
    async fn fake_firefox(
        create: Arc<Notify>,
    ) -> (FirefoxContext, mpsc::UnboundedReceiver<(String, Value)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://{}", listener.local_addr().unwrap());
        let (called, calls) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut created = 0;
            let mut gave_up = false;
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let call: Value = serde_json::from_str(&text).unwrap();
                let (method, params) = (call["method"].as_str().unwrap(), &call["params"]);
                let _ = called.send((method.to_owned(), params["context"].clone()));
                if method == "browsingContext.create" {
                    created += 1;
                    let event = json!({
                        "type": "event",
                        "method": "browsingContext.contextCreated",
                        "params": {
                            "context": created.to_string(),
                            "parent": null,
                            "originalOpener": null,
                            "userContext": params["userContext"],
                            "url": "about:blank",
                        },
                    });
                    let _ = socket.send(Message::text(event.to_string())).await;
                    create.notified().await;
                }
                let answer = match params["url"].as_str() {
                    Some("http://hangs") => continue,
                    Some("http://fails") => {
                        json!({ "type": "error", "id": call["id"], "error": "unknown error" })
                    }
                    _ if method == "browsingContext.captureScreenshot" && !gave_up => {
                        gave_up = true;
                        json!({
                            "type": "error",
                            "id": call["id"],
                            "error": "unknown error",
                            "message": "Unable to capture screenshot: ",
                        })
                    }
                    _ => {
                        let result = json!({ "context": created.to_string() });
                        json!({ "type": "success", "id": call["id"], "result": result })
                    }
                };
                let _ = socket.send(Message::text(answer.to_string())).await;
            }
        });
        let tabs: Arc<Mutex<Tabs>> = Arc::default();
        let events = tabs.clone();
        let on_event = move |method: &str, params: &Value| {
            record(&mut lock(&events), method, params);
        };
        let context = FirefoxContext {
            bidi: Arc::new(Bidi::connect(&ws, Box::new(on_event)).await.unwrap()),
            tabs,
            next_ref: Arc::default(),
            changes: Arc::default(),
            mouse: Arc::default(),
            downloads: Arc::new(
                files::Downloads::new(tempfile::tempdir().unwrap().path()).unwrap(),
            ),
            feeds: Arc::default(),
            files: Mutex::default(),
            user_context: "user".into(),
            opened: Arc::default(),
        };
        (context, calls)
    }

    /// Waits until Firefox gets `method`; the tab it names.
    async fn gets(calls: &mut mpsc::UnboundedReceiver<(String, Value)>, method: &str) -> Value {
        let got = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some((called, context)) = calls.recv().await {
                if called == method {
                    return context;
                }
            }
            panic!("the connection closed before {method}");
        });
        got.await.unwrap_or_else(|_| panic!("no {method}"))
    }

    #[tokio::test]
    async fn an_open_cut_off_before_firefox_answers_leaves_no_tab() {
        let create = Arc::new(Notify::new());
        let (context, mut calls) = fake_firefox(create.clone()).await;
        tokio::select! {
            opened = context.open_tab(None) => panic!("no answer yet: {opened:?}"),
            _ = gets(&mut calls, "browsingContext.create") => {}
        }
        create.notify_one();
        assert_eq!(gets(&mut calls, "browsingContext.close").await, "1");
        assert!(context.tab_ids().is_empty());
        // Nor was it taken for a popup, which would be listed here.
        assert!(lock(&context.opened).0.is_empty());
    }

    #[tokio::test]
    async fn a_link_opened_during_an_open_is_listed_after_it() {
        let create = Arc::new(Notify::new());
        let (context, mut calls) = fake_firefox(create.clone()).await;
        let link = json!({ "context": "link", "parent": null, "originalOpener": null,
            "userContext": "user", "url": "about:blank" });
        let link_opens = async {
            gets(&mut calls, "browsingContext.create").await;
            record(
                &mut lock(&context.tabs),
                "browsingContext.contextCreated",
                &link,
            );
            assert!(context.tab_ids().is_empty(), "either may be the engine's");
            create.notify_one();
        };
        let (tab, ()) = tokio::join!(context.open_tab(None), link_opens);
        let tab = tab.unwrap();
        assert_eq!(context.context(&tab).unwrap(), "1");
        let tabs = context.tab_ids();
        assert_eq!(tabs.len(), 2, "{tabs:?}");
        let link = tabs.iter().find(|id| **id != tab).unwrap();
        assert_eq!(context.context(link).unwrap(), "link");
    }

    /// Firefox shows every `data:` address the engine asks for, however late.
    #[tokio::test]
    async fn an_asked_for_data_address_is_waited_for() {
        let create = Arc::new(Notify::new());
        let (context, mut calls) = fake_firefox(create.clone()).await;
        create.notify_one();
        let tab = context.open_tab(None).await.unwrap();
        let load = json!({ "context": "1", "navigation": "n1", "url": "data:,x" });
        let start = || {
            let method = "browsingContext.navigationStarted";
            record(&mut lock(&context.tabs), method, &load);
        };
        let settled = || settles(&context.tabs, &context.changes, &load);
        tokio::select! {
            loaded = context.navigate(&tab, "http://hangs") => panic!("answered: {loaded:?}"),
            () = async {
                gets(&mut calls, "browsingContext.navigate").await;
                start();
                assert!(!settled());
                assert!(context.opening(&tab).await.unwrap());
            } => {}
        }
        // The call is gone, and so is the reason to wait.
        assert!(settled());
        assert!(!context.opening(&tab).await.unwrap());
        // An answered one is no reason either.
        context.navigate(&tab, "http://loads").await.unwrap();
        start();
        assert!(settled());
        assert!(!context.opening(&tab).await.unwrap());
        // A newer load is another one's to end.
        let newer = json!({ "context": "1", "navigation": "n2", "url": "http://a.test/" });
        let method = "browsingContext.navigationStarted";
        record(&mut lock(&context.tabs), method, &newer);
        assert!(settled());
        assert!(context.opening(&tab).await.unwrap());
    }

    #[tokio::test]
    async fn an_open_whose_load_is_cut_off_or_fails_leaves_no_tab() {
        let create = Arc::new(Notify::new());
        let (context, mut calls) = fake_firefox(create.clone()).await;
        create.notify_one();
        tokio::select! {
            opened = context.open_tab(Some("http://hangs")) => panic!("loaded: {opened:?}"),
            _ = gets(&mut calls, "browsingContext.navigate") => {}
        }
        assert_eq!(gets(&mut calls, "browsingContext.close").await, "1");
        assert!(context.tab_ids().is_empty());

        create.notify_one();
        let failed = context.open_tab(Some("http://fails")).await.unwrap_err();
        assert!(
            matches!(failed, EngineError::NavigationFailed(_)),
            "{failed:?}"
        );
        assert_eq!(gets(&mut calls, "browsingContext.close").await, "2");
        assert!(context.tab_ids().is_empty());

        create.notify_one();
        let kept = context.open_tab(Some("http://loads")).await.unwrap();
        assert_eq!(context.tab_ids(), [kept]);
        assert_eq!(lock(&context.opened).0.len(), 1);
    }

    #[tokio::test]
    async fn a_screenshot_firefox_gave_up_is_taken_again_of_the_same_document_only() {
        for navigates in [false, true] {
            let create = Arc::new(Notify::new());
            let (context, mut calls) = fake_firefox(create.clone()).await;
            create.notify_one();
            let tab = context.open_tab(None).await.unwrap();
            let (shot, ()) = tokio::join!(context.screenshot(&tab, &Area::Viewport), async {
                gets(&mut calls, "browsingContext.captureScreenshot").await;
                if navigates {
                    let params = json!({ "context": "1", "url": "http://next" });
                    let method = "browsingContext.navigationCommitted";
                    record(&mut lock(&context.tabs), method, &params);
                }
            });
            if navigates {
                let refused = shot.unwrap_err().to_string();
                assert!(refused.contains("page changed"), "{refused}");
                assert!(calls.try_recv().is_err(), "the next page is not asked");
            } else {
                assert_eq!(shot.unwrap().revision, 1);
                gets(&mut calls, "browsingContext.captureScreenshot").await;
            }
        }
    }

    /// Workspaces run Firefox on Linux only.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_profile_removes_the_profiles_nobody_uses() {
        let dir = tempfile::tempdir().unwrap();
        // No system gives a process so large a number.
        let (ended, running) = (i32::MAX, std::process::id());
        let made = |name: String| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("user.js"), PREFS).unwrap();
            path
        };
        let left = made(format!("{PROFILE_PREFIX}{LOCKED}abc"));
        let used = made(format!("{PROFILE_PREFIX}{LOCKED}def"));
        // As a version that takes no lock names them.
        let old_left = made(format!("{PROFILE_PREFIX}{ended}-abc"));
        let old_used = made(format!("{PROFILE_PREFIX}{running}-abc"));
        // In use although this process sees no such process, as in another
        // PID namespace.
        let unseen = made(format!("{PROFILE_PREFIX}{ended}-def"));
        let other = made("not-a-profile".to_owned());
        // Opening it to read would wait for a writer.
        let pipe = dir.path().join(format!("{PROFILE_PREFIX}{LOCKED}ghi"));
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let _locks = [&used, &unseen].map(|path| lock_profile(path).unwrap());
        let earlier = new_profile(dir.path(), "").unwrap();

        let current = new_profile(dir.path(), "").unwrap();

        for path in [&left, &old_left] {
            assert!(!path.exists(), "{path:?} was left by an ended process");
        }
        let own = [earlier.dir.path(), current.dir.path()];
        for path in [&*used, &old_used, &unseen, &other].into_iter().chain(own) {
            assert!(path.exists(), "{path:?} is not a profile left behind");
        }
        for path in own {
            let mode =
                std::os::unix::fs::PermissionsExt::mode(&path.metadata().unwrap().permissions());
            assert_eq!(mode & 0o777, 0o700, "nobody else can lock {path:?}");
        }
    }

    /// Sweeps meet profiles that are not locked yet.
    #[cfg(target_os = "linux")]
    #[test]
    fn profiles_made_at_the_same_time_all_stay() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let profile = new_profile(dir.path(), "").unwrap();
                        std::fs::write(profile.dir.path().join("user.js"), PREFS).unwrap();
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_chord_presses_its_modifiers_around_the_key() {
        let actions = chord_actions(&"Control+Shift+a".parse().unwrap());
        let values: Vec<(&str, &str)> = actions
            .iter()
            .map(|a| (a["type"].as_str().unwrap(), a["value"].as_str().unwrap()))
            .collect();
        assert_eq!(
            values,
            [
                ("keyDown", "\u{E009}"),
                ("keyDown", "\u{E008}"),
                ("keyDown", "A"),
                ("keyUp", "A"),
                ("keyUp", "\u{E008}"),
                ("keyUp", "\u{E009}"),
            ]
        );
        let enter = chord_actions(&"Enter".parse().unwrap());
        assert_eq!(enter[0]["value"], "\u{E007}");
    }

    #[test]
    fn events_of_frames_and_unknown_contexts_are_ignored() {
        let mut tabs = Tabs::default();
        tabs.0.insert("top".into(), Page::default());
        let commit = |context: &str| json!({ "context": context, "url": "https://a.test/" });
        record(
            &mut tabs,
            "browsingContext.navigationCommitted",
            &commit("frame"),
        );
        assert_eq!(tabs.0["top"].revision, 0);
        record(
            &mut tabs,
            "browsingContext.navigationCommitted",
            &commit("top"),
        );
        assert_eq!(
            (tabs.0["top"].revision, tabs.0["top"].url.as_str()),
            (1, "https://a.test/")
        );
    }

    #[test]
    fn a_popup_names_the_tab_whose_page_or_frame_opened_it() {
        let mut tabs = Tabs::default();
        tabs.0.insert("top".into(), Page::default());
        let frame = json!({ "context": "frame", "parent": "top" });
        record(&mut tabs, "browsingContext.contextCreated", &frame);
        for (popup, opener) in [("a", "top"), ("b", "frame")] {
            let created = json!({
                "context": popup,
                "parent": null,
                "originalOpener": opener,
                "userContext": "u",
            });
            let told = record(&mut tabs, "browsingContext.contextCreated", &created);
            assert!(told, "{popup}: a waiting host looks at once");
            assert_eq!(tabs.0[popup].opener.as_deref(), Some("top"), "{popup}");
        }
        let engine =
            json!({ "context": "c", "parent": null, "originalOpener": null, "userContext": "u" });
        tabs.4 = vec!["u".into()];
        record(&mut tabs, "browsingContext.contextCreated", &engine);
        let listed = |tabs: &Tabs| tabs.2.iter().map(|(_, c)| c.as_str()).collect::<String>();
        assert!(!tabs.answered("u", Some("c")));
        assert_eq!(
            listed(&tabs),
            "ab",
            "a tab the engine opened is not a popup"
        );
        let preloaded = json!({ "context": "d", "parent": null, "userContext": "default" });
        record(&mut tabs, "browsingContext.contextCreated", &preloaded);
        assert!(!tabs.0.contains_key("d"), "a page of no session");

        // Firefox opens "f" and "h" for links, "e" and "g" for the engine.
        let opens = |tabs: &mut Tabs, context: &str| {
            let mut created = engine.clone();
            created["context"] = context.into();
            record(tabs, "browsingContext.contextCreated", &created)
        };
        tabs.4 = vec!["u".into(), "other".into(), "u".into()];
        for context in ["e", "f", "g", "h"] {
            assert!(!opens(&mut tabs, context), "{context}: nobody knows yet");
        }
        let gone = json!({ "context": "h" });
        record(&mut tabs, "browsingContext.contextDestroyed", &gone);
        let commit = json!({ "context": "f", "url": "https://a.test/" });
        record(&mut tabs, "browsingContext.navigationCommitted", &commit);
        assert!(!tabs.answered("u", Some("e")));
        assert_eq!(listed(&tabs), "ab");
        assert!(tabs.answered("u", Some("g")));
        assert_eq!(listed(&tabs), "abf");
        assert_eq!(tabs.0["f"].url, "https://a.test/");
        assert!(tabs.0["f"].opener.is_none());
        assert!(opens(&mut tabs, "i"), "no open is under way");
        assert_eq!(listed(&tabs), "abfi");
    }

    #[test]
    fn a_frame_logs_to_its_tab_and_its_navigations_change_nothing() {
        let mut tabs = Tabs::default();
        tabs.0.insert("top".into(), Page::default());
        let created = |child: &str, parent: &str| json!({ "context": child, "parent": parent });
        record(
            &mut tabs,
            "browsingContext.contextCreated",
            &created("frame", "top"),
        );
        record(
            &mut tabs,
            "browsingContext.contextCreated",
            &created("inner", "frame"),
        );
        let log = json!({ "source": { "context": "inner" }, "level": "info", "text": "hi" });
        record(&mut tabs, "log.entryAdded", &log);
        assert_eq!(tabs.0["top"].console[0].text, "hi");
        let commit = json!({ "context": "frame", "url": "https://b.test/" });
        record(&mut tabs, "browsingContext.navigationCommitted", &commit);
        assert_eq!(tabs.0["top"].revision, 0);

        let fragment = json!({ "context": "top", "url": "https://a.test/#x" });
        record(&mut tabs, "browsingContext.fragmentNavigated", &fragment);
        assert_eq!(
            (tabs.0["top"].revision, tabs.0["top"].url.as_str()),
            (0, "https://a.test/#x")
        );

        let gone = json!({ "context": "top" });
        record(&mut tabs, "browsingContext.contextDestroyed", &gone);
        assert!(tabs.0.is_empty() && tabs.1.is_empty());
    }

    #[test]
    fn a_tab_waits_for_no_page_of_another_app() {
        let mut tabs = Tabs::default();
        tabs.0.insert("top".into(), Page::default());
        let mut navigate = |url: &str, status: u16, location: &str| {
            let started = json!({ "context": "top", "navigation": "n1", "url": url });
            record(&mut tabs, "browsingContext.navigationStarted", &started);
            let request = json!({ "request": "r1", "method": "GET", "url": url });
            let mut event = json!({ "context": "top", "navigation": "n1", "request": request });
            record(&mut tabs, "network.beforeRequestSent", &event);
            let to = json!({ "type": "string", "value": location });
            event["response"] =
                json!({ "status": status, "headers": [{ "name": "Location", "value": to }] });
            record(&mut tabs, "network.responseStarted", &event);
            record(&mut tabs, "network.responseCompleted", &event);
            let page = tabs.0.get_mut("top").unwrap();
            let logged = page.console.drain(..).map(|message| message.text);
            (page.opening.take().is_some(), logged.collect::<String>())
        };
        let page = "https://a.test/";
        let (waits, logged) = navigate(page, 302, "myapp://signed-in?code=1");
        assert!(!waits);
        assert_eq!(
            logged,
            "Not opened: a myapp: link. Links to other apps are off."
        );
        for location in ["https://b.test/", "/next", "next?to=myapp://x"] {
            let (waits, logged) = navigate(page, 302, location);
            assert!(waits && logged.is_empty(), "{location}: {logged}");
        }
        for status in [200, 304] {
            let (waits, logged) = navigate(page, status, "myapp://x");
            assert!(waits && logged.is_empty(), "{status}: {logged}");
        }

        // An image of the page may redirect anywhere.
        let to = json!({ "type": "string", "value": "myapp://x" });
        let headers = json!([{ "name": "location", "value": to }]);
        let image = json!({ "context": "top", "navigation": null,
            "request": { "request": "r1", "method": "GET", "url": page },
            "response": { "status": 302, "headers": headers } });
        record(&mut tabs, "network.beforeRequestSent", &image);
        record(&mut tabs, "network.responseStarted", &image);
        assert!(tabs.0["top"].console.is_empty());

        // The header is not UTF-8, and the log no longer has the request.
        let started = json!({ "context": "top", "navigation": "n2", "url": page });
        record(&mut tabs, "browsingContext.navigationStarted", &started);
        tabs.0.get_mut("top").unwrap().requests.clear();
        let value =
            base64::engine::general_purpose::STANDARD.encode(b"mailto:a@a.test?subject=\xfc");
        let to = json!({ "type": "base64", "value": value });
        let redirect = json!({ "context": "top", "navigation": "n2",
            "request": { "request": "r2" },
            "response": { "status": 302, "headers": [{ "name": "location", "value": to }] } });
        assert!(record(&mut tabs, "network.responseStarted", &redirect));
        let page = &tabs.0["top"];
        assert!(page.opening.is_none());
        assert!(page.console[0].text.contains("a mailto: link"));
    }

    #[test]
    fn a_request_gets_its_outcome_and_logs_stay_bounded() {
        let mut tabs = Tabs::default();
        tabs.0.insert("top".into(), Page::default());
        let request = json!({ "request": "r1", "method": "GET", "url": "https://a.test/x" });
        record(
            &mut tabs,
            "network.beforeRequestSent",
            &json!({ "context": "top", "request": request }),
        );
        // Headers alone give the status: a stream may never complete.
        record(
            &mut tabs,
            "network.responseStarted",
            &json!({ "context": "top", "request": request,
                    "response": { "status": 404, "mimeType": "text/html" } }),
        );
        let entry = &tabs.0["top"].requests[0];
        assert_eq!(
            (entry.status, entry.mime_type.as_deref()),
            (Some(404), Some("text/html"))
        );
        assert_eq!(entry.resource_type, "other");
        for n in 0..MAX_ENTRIES + 5 {
            let log =
                json!({ "source": { "context": "top" }, "level": "warn", "text": n.to_string() });
            record(&mut tabs, "log.entryAdded", &log);
        }
        let console = &tabs.0["top"].console;
        assert_eq!(console.len(), MAX_ENTRIES);
        assert_eq!(console[0].text, "5");
        assert_eq!(console[0].level, Level::Warning);
    }
}
