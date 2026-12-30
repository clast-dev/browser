use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use clast_browser_engine::{EngineError, Result, TrafficPoint};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;

use super::{
    InUse, NAVIGATION_TIMEOUT, SWAP_WAIT, Shared, Tab, Undo, events, page_script, past_swap,
};
use crate::evidence::Log;

const HISTORY_POLL: std::time::Duration = std::time::Duration::from_millis(100);
/// How long a person's address bar waits to hear that a load failed.
/// Chromium answers `Page.navigate` only once the server has, so waiting
/// longer would hold back their next input.
const QUICK_FAILURE: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a page about to be left may take to answer before the script that
/// keeps it busy is ended.
const PAGE_ANSWERS: std::time::Duration = std::time::Duration::from_secs(1);
/// How long ending that script may take.
const SCRIPT_ENDS: std::time::Duration = std::time::Duration::from_secs(3);
/// Why a document the server has sent does not show.
const NO_WAY: &str = "; the server answered, but the page before is busy and does not give way: \
                      close the tab if it stays so";
const LOAD_STOPPED: &str = "load stopped";
const LOAD_CRASHED: &str = "the page crashed before it loaded; try again";

/// The error of a load that [`Shared::stop_tab`] ended.
pub(super) fn stopped(e: &EngineError) -> bool {
    matches!(e, EngineError::NavigationFailed(m) if m == LOAD_STOPPED)
}

/// The error of a load that [`Dropped`] ended.
pub(super) fn crashed(e: &EngineError) -> bool {
    matches!(e, EngineError::NavigationFailed(m) if m == LOAD_CRASHED)
}

/// Tells from a tab's events that a renderer crash dropped a load.
///
/// Chromium can hand a page to a renderer that is dying: it reports success,
/// then drops the load, and no page or `load` event ever comes (#641). The
/// frame stops loading, then the crash is reported. A load of another site
/// goes on in its own renderer: it has not stopped when the old one's crash
/// is reported.
#[derive(Default)]
struct Dropped {
    /// Whether the frame stopped loading; `None` until the load starts.
    stopped: Option<bool>,
}

impl Dropped {
    /// Whether `method` ends the load of the main frame `main`. `loader` is
    /// the load's own, if known: events of an earlier load say nothing.
    fn on(&mut self, method: &str, p: &Value, main: &str, loader: Option<&str>) -> bool {
        let in_main = p["frameId"] == main;
        match method {
            "Page.frameStartedNavigating" if in_main => {
                if self.stopped.is_some() || loader.is_none_or(|l| p["loaderId"] == l) {
                    self.stopped = Some(false);
                }
            }
            "Page.frameStoppedLoading" if in_main && self.stopped.is_some() => {
                self.stopped = Some(true);
            }
            "Inspector.targetCrashed" => return self.stopped == Some(true),
            _ => {}
        }
        false
    }
}

pub(super) struct History {
    entries: Vec<Value>,
    current: usize,
}

impl History {
    pub(super) fn can_go_back(&self) -> bool {
        self.current > 0
    }

    pub(super) fn can_go_forward(&self) -> bool {
        self.current + 1 < self.entries.len()
    }

    /// The entry `offset` steps away: its id, and whether it shows the
    /// same top-level URL as the current one (an iframe's own history
    /// entry, which commits no main-frame event).
    fn entry(&self, offset: isize) -> Result<(i64, usize, bool)> {
        let index = self
            .current
            .checked_add_signed(offset)
            .filter(|i| *i < self.entries.len())
            .ok_or_else(|| EngineError::NavigationFailed("no history entry".into()))?;
        let id = self.entries[index]
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| EngineError::Engine("history entry without an id".into()))?;
        let url = |i: usize| self.entries[i].get("url").and_then(Value::as_str);
        Ok((id, index, url(index) == url(self.current)))
    }
}

/// A stop only notifies the load it found in progress, even if another
/// navigation starts while Chromium is answering the stop command.
#[derive(Default)]
pub(super) struct Loading(Mutex<Option<Arc<Notify>>>);

impl Loading {
    fn current(&self) -> std::sync::MutexGuard<'_, Option<Arc<Notify>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Loading {
    /// Registers a load before its first await, so a stop that comes
    /// while it is still preparing reaches it.
    pub(super) fn begin(&self) -> LoadWait<'_> {
        let stopped = Arc::new(Notify::new());
        *self.current() = Some(stopped.clone());
        LoadWait {
            loading: self,
            stopped,
        }
    }
}

/// The stops sent to a tab, and how many of them its page is known to have
/// heard of. Chromium answers a stop before it tells the page, and a page
/// takes the input it has first: the stop then ended the load that input had
/// just started (#647).
#[derive(Default)]
pub(super) struct Stops {
    sent: AtomicU64,
    heard: AtomicU64,
}

/// Counts a stop when dropped: once it was sent, also when its caller went
/// away. Counted before, a question to the page could overtake the stop and
/// pass for one the page answered after it.
struct SentStop<'a>(&'a Stops);

impl Drop for SentStop<'_> {
    fn drop(&mut self) {
        self.0.sent.fetch_add(1, Ordering::Relaxed);
    }
}

/// Stops a load that is given up: its caller went away, or it took too long.
struct GiveUp<'a> {
    /// First, so that it is sent before it is counted.
    stop: Undo,
    sent: SentStop<'a>,
}

impl GiveUp<'_> {
    fn disarm(self) {
        self.stop.disarm();
        std::mem::forget(self.sent);
    }
}

pub(super) struct LoadWait<'a> {
    loading: &'a Loading,
    stopped: Arc<Notify>,
}

impl Drop for LoadWait<'_> {
    fn drop(&mut self) {
        let mut current = self.loading.current();
        if current
            .as_ref()
            .is_some_and(|n| Arc::ptr_eq(n, &self.stopped))
        {
            current.take();
        }
    }
}

enum Navigation<'a> {
    Url(&'a str),
    History {
        entry: i64,
        /// Set for an entry with the same top-level URL: the step may move
        /// only an iframe, so the history index tells when it is done.
        same_url_index: Option<usize>,
    },
    Reload,
}

/// Why `Page.navigate` loaded no page, from its `reply`. One stopped for its
/// certificate reads as aborted there.
async fn load_error(tab: &Tab, reply: &Value) -> Option<String> {
    let error = reply.get("errorText")?.as_str()?;
    if let Some(loader) = reply["loaderId"].as_str()
        && error == "net::ERR_ABORTED"
    {
        certificate_answered(&tab.log, loader).await;
        let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(refused) = log.refused_certificate(loader) {
            return Some(refused.to_owned());
        }
    }
    Some(error.to_owned())
}

/// Waits until no certificate question about this request is open: Chromium
/// can abort the request first, and only the answer tells why. Each question
/// gets one, also when the tab is gone.
async fn certificate_answered(log: &Mutex<Log>, request: &str) {
    let open = || {
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        log.asks_certificate(request)
    };
    while open() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// The URL and certificate error of the tab's document whose
/// `Network.loadingFailed` has `params`, if that is what ended it and it
/// was asked for after `since`.
async fn refused_document(
    tab: &Tab,
    params: &Value,
    since: TrafficPoint,
) -> Option<(String, String)> {
    let request = params["requestId"].as_str()?;
    if params["type"] == "Document" {
        certificate_answered(&tab.log, request).await;
    }
    let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
    log.refused_document(request, &tab.target, since)
}

/// Whether the document on its way comes to wait for the page of `revision`,
/// which is stuck. Calls that need the page then fail at once.
async fn blocked_by_page(engine: Arc<Shared>, tab: Arc<Tab>, revision: u64) -> bool {
    let same = || tab.revision.get() == revision;
    // Chromium can take a while to report that the document is on its way.
    let mut opened = false;
    while same() && (tab.revision.opening() || !opened) {
        opened |= tab.revision.opening();
        // It tries for as long as a page usually takes to give way.
        let history = engine.history(&tab).await;
        if matches!(history, Err(EngineError::Engine(m)) if m.contains("Not attached")) {
            engine.cdp.hold_stuck(&tab.session, same);
            return same();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Chromium's "Not attached to an active page" in words a person understands.
fn still_swapping(e: EngineError) -> EngineError {
    match e {
        EngineError::Engine(m) if m.contains("Not attached") => EngineError::Timeout(
            "the next page is still taking the place of this one; try again in a moment".into(),
        ),
        e => e,
    }
}

impl Shared {
    /// Ends a script that keeps the page busy before another document takes its
    /// place. Chromium can put that into the same renderer, and passes the page
    /// nothing more once the server has answered: a script that never ends
    /// would leave the tab between the two for good (#699). False if the page
    /// stays busy.
    pub(super) async fn free_page(&self, tab: &Tab) -> Result<bool> {
        // The navigation ends a page script that runs, which then frees the
        // page itself.
        if tab.page_script.try_lock().is_err() && tab.page_script_sent.load(Ordering::Relaxed) {
            return Ok(true);
        }
        // With another document on its way it may be too late, and what ends
        // the script could reach that document instead.
        let revision = tab.revision.get();
        let leaves = || tab.revision.opening() || tab.revision.get() != revision;
        if leaves() {
            return Ok(true);
        }
        let free = async {
            if page_script::answers(self, tab, PAGE_ANSWERS).await || leaves() {
                return Ok(true);
            }
            // A person can take the tab over at any time meanwhile.
            let may = || clast_browser_engine::may_start().is_ok();
            let freed = page_script::free_renderer(self, tab, revision, SCRIPT_ENDS, may).await;
            clast_browser_engine::may_start()?;
            Ok(freed)
        };
        self.unless_dialog(tab, free).await
    }

    /// Runs `leave`, a person's way to another document, after
    /// [`Shared::free_page`]. If that could not free the page, fails once the
    /// document waits for it, or has later calls fail if it comes to that
    /// after [`QUICK_FAILURE`].
    pub(super) async fn leave_freed(
        self: &Arc<Self>,
        tab: &InUse,
        leave: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let revision = tab.revision.get();
        let freed = self.free_page(tab).await?;
        leave.await?;
        if freed {
            return Ok(());
        }
        let blocked = blocked_by_page(self.clone(), tab.0.clone(), revision);
        let mut blocked = Box::pin(tokio::time::timeout(NAVIGATION_TIMEOUT, blocked));
        match tokio::time::timeout(QUICK_FAILURE, &mut blocked).await {
            Ok(Ok(true)) => Err(EngineError::Timeout(format!("the next page{NO_WAY}"))),
            Ok(_) => Ok(()),
            Err(_) => {
                tokio::spawn(blocked);
                Ok(())
            }
        }
    }

    pub(super) async fn history(&self, tab: &Tab) -> Result<History> {
        // While a navigation swaps the page's renderer, Chromium answers
        // "Not attached to an active page" for a moment.
        let mut tries = 0;
        let mut reply = loop {
            // Not cut short by a dialog: the browser process answers it,
            // so a tab's info stays readable while its page is blocked.
            let history = self.call_any(tab, "Page.getNavigationHistory", json!({}));
            match history.await {
                Err(EngineError::Engine(m)) if m.contains("Not attached") && tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                reply => break reply?,
            }
        };
        let current = reply
            .get("currentIndex")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| EngineError::Engine("history without a current index".into()))?;
        let entries = reply
            .get_mut("entries")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .ok_or_else(|| EngineError::Engine("history without entries".into()))?;
        Ok(History { entries, current })
    }

    pub(super) async fn traverse(&self, tab: &Tab, offset: isize) -> Result<()> {
        let wait = tab.loading.begin();
        let (entry, index, same_url) = self.history(tab).await?.entry(offset)?;
        let same_url_index = same_url.then_some(index);
        let navigation = Navigation::History {
            entry,
            same_url_index,
        };
        clast_browser_engine::may_start()?;
        self.load(tab, navigation, wait, true).await
    }

    /// Starts a person's move through the history. Their next input does
    /// not wait for the page, as after a click on a link.
    pub(super) async fn step_history(&self, tab: &Tab, offset: isize) -> Result<()> {
        let mut tries = 0;
        loop {
            let (entry, ..) = self.history(tab).await?.entry(offset)?;
            let go = json!({ "entryId": entry });
            match self.call(tab, "Page.navigateToHistoryEntry", go).await {
                // The step before is still swapping the page, as in `history`.
                Err(EngineError::Engine(m)) if m.contains("Not attached") && tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                gone => return gone.map(drop),
            }
        }
    }

    /// Starts a person's load of `url`, as [`Shared::step_history`] starts
    /// their move through the history.
    pub(super) async fn start_load(&self, tab: &Tab, url: &str) -> Result<()> {
        let go = async || {
            // A person can have taken the tab over while this waited.
            clast_browser_engine::may_start()?;
            let go = async {
                let reply = self.call(tab, "Page.navigate", json!({ "url": url }));
                Ok(load_error(tab, &reply.await?).await)
            };
            let answered = tokio::time::timeout(QUICK_FAILURE, go).await;
            answered.unwrap_or(Ok(None))
        };
        let error = past_swap(SWAP_WAIT, go).await.map_err(still_swapping)?;
        match error.as_deref() {
            // No page to show (a 204, a download): the page stays, as in a
            // browser.
            None | Some("net::ERR_ABORTED") => Ok(()),
            Some(error) => Err(EngineError::NavigationFailed(format!("{url}: {error}"))),
        }
    }

    /// Sends a command that replaces the page, again while an earlier one
    /// is still swapping it.
    pub(super) async fn leave_page(&self, tab: &Tab, method: &str, params: Value) -> Result<Value> {
        let send = || self.call(tab, method, params.clone());
        past_swap(SWAP_WAIT, send).await.map_err(still_swapping)
    }

    /// Loads `url` in a tab that shows a page.
    pub(super) async fn navigate_tab(&self, tab: &Tab, url: &str) -> Result<()> {
        self.load(tab, Navigation::Url(url), tab.loading.begin(), true)
            .await
    }

    /// Loads `url` in a tab that shows nothing yet, for a load registered
    /// earlier.
    pub(super) async fn navigate_registered(
        &self,
        tab: &Tab,
        url: &str,
        wait: LoadWait<'_>,
    ) -> Result<()> {
        self.load(tab, Navigation::Url(url), wait, false).await
    }

    pub(super) async fn reload_tab(&self, tab: &Tab) -> Result<()> {
        self.load(tab, Navigation::Reload, tab.loading.begin(), true)
            .await
    }

    /// The `about:blank` a new target starts on is not a page the caller
    /// opened, so going back must not reach it.
    /// Chromium can only drop all other entries, so entries the page made
    /// while loading (pushState, an iframe) keep the blank one as well.
    pub(super) async fn forget_initial_blank(&self, tab: &Tab) -> Result<()> {
        let mut tries = 0;
        loop {
            let history = self.history(tab).await?;
            let url = |i: usize| history.entries.get(i).and_then(|e| e.get("url")?.as_str());
            if history.entries.len() != 2 || history.current != 1 || url(0) != Some("about:blank") {
                return Ok(());
            }
            let reset = self.call(tab, "Page.resetNavigationHistory", json!({}));
            match reset.await {
                // The page is leaving for another site, as in `history`,
                // and may add or replace an entry: read them again.
                Err(EngineError::Engine(m)) if m.contains("Not attached") && tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                reply => return reply.map(drop),
            }
        }
    }

    /// Stops the load registered in `loading`, and the page's own loading
    /// when it has a page yet (a restore may still be setting it up). While
    /// a page takes over from the one before, waits to stop that page.
    pub(super) async fn stop_tab(&self, page: Option<&Tab>, loading: &Loading) -> Result<()> {
        let found = loading.current().clone();
        if let Some(page) = page {
            let _sent = SentStop(&page.stops);
            let stop = async || {
                // The load it was meant for ended; the next one goes on.
                if loading.current().as_ref().map(Arc::as_ptr) != found.as_ref().map(Arc::as_ptr) {
                    return Ok(Value::Null);
                }
                // A person can have taken the tab over since the last try.
                clast_browser_engine::may_start()?;
                self.call(page, "Page.stopLoading", json!({})).await
            };
            past_swap(SWAP_WAIT, stop).await.map_err(still_swapping)?;
        }
        if let Some(found) = found {
            found.notify_one();
        }
        Ok(())
    }

    /// Waits until the renderer behind `session`, the page's or that of one
    /// of its frames, has heard of every stop ([`Stops`]), and says whether
    /// it had to ask. An operation whose input can start a load calls this
    /// before it checks its target or sends anything. A release does not: it
    /// ends what began before the stop, and must get through.
    pub(super) async fn hear_stops(&self, tab: &Tab, session: &str) -> Result<bool> {
        let sent = tab.stops.sent.load(Ordering::Relaxed);
        if tab.stops.heard.load(Ordering::Relaxed) >= sent {
            return Ok(false);
        }
        // Answered after the stops that were sent before it.
        let asked = self.frame_call(tab, Some(session), "Page.getFrameTree", json!({}));
        match asked.await {
            // What a dialog means for the input, the input itself says.
            Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) => {}
            answer => {
                answer?;
                if session == tab.session {
                    tab.stops.heard.fetch_max(sent, Ordering::Relaxed);
                }
            }
        }
        Ok(true)
    }

    /// `leaves`: whether the tab shows a page, which it leaves.
    async fn load(
        &self,
        tab: &Tab,
        navigation: Navigation<'_>,
        wait: LoadWait<'_>,
        leaves: bool,
    ) -> Result<()> {
        let (method, params, same_url_index) = match &navigation {
            Navigation::Url(url) => ("Page.navigate", json!({ "url": url }), None),
            Navigation::History {
                entry,
                same_url_index,
            } => (
                "Page.navigateToHistoryEntry",
                json!({ "entryId": entry }),
                *same_url_index,
            ),
            Navigation::Reload => ("Page.reload", json!({}), None),
        };
        // Whether the server has answered with a document that does not show.
        let waits = AtomicBool::new(false);
        let timeout = || {
            let mut load = match navigation {
                Navigation::Url(url) => format!("load of {url}"),
                _ => format!("load after {method}"),
            };
            if waits.load(Ordering::Relaxed) {
                load += NO_WAY;
            }
            EngineError::Timeout(load)
        };
        // The main frame's id is the target's, also once its renderer died
        // and nothing could answer for the page.
        let in_main = |p: &Value| p["frameId"] == tab.target.as_str();
        // Stops the load when dropped, once there is one.
        let stop = Mutex::new(None::<GiveUp<'_>>);
        let lock_stop = || stop.lock().unwrap_or_else(|e| e.into_inner());
        let give_up = || GiveUp {
            stop: Undo::new(&self.cdp, tab, "Page.stopLoading", json!({})),
            sent: SentStop(&tab.stops),
        };
        let load = async || {
            let mut events = self.cdp.subscribe();
            let since = tab.log.lock().unwrap_or_else(|e| e.into_inner()).now();
            let reply = self.call(tab, method, params.clone()).await?;
            let mut loader = None;
            if let Navigation::Url(url) = navigation {
                if reply["isDownload"] == true {
                    if let Some(stop) = lock_stop().take() {
                        stop.disarm();
                    }
                    return Err(EngineError::NavigationFailed(
                        clast_browser_engine::DOWNLOAD_STARTED.into(),
                    ));
                }
                if let Some(err) = load_error(tab, &reply).await {
                    return Err(EngineError::NavigationFailed(format!("{url}: {err}")));
                }
                loader = reply
                    .get("loaderId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            // An iframe's history step commits nothing in the main frame,
            // and an out-of-process iframe sends this session no event at
            // all: the history index is the only sign it is done. A
            // same-URL entry can still be another document (a form POST to
            // the same URL); its load starts the main frame loading before
            // the index moves, so the index counts only once every event
            // queued before the history reply is seen and none was that.
            let start = tokio::time::Instant::now() + HISTORY_POLL;
            let mut poll = tokio::time::interval_at(start, HISTORY_POLL);
            let (mut main_loading, mut index_reached) = (false, false);
            let (asked, mut dropped) = (loader.clone(), Dropped::default());
            loop {
                let index_only = loader.is_none() && !main_loading;
                if index_only && index_reached && events.is_empty() {
                    return Ok(());
                }
                let received = tokio::select! {
                    received = events.recv() => received,
                    _ = poll.tick(), if index_only && same_url_index.is_some() => {
                        index_reached = Some(self.history(tab).await?.current) == same_url_index;
                        continue;
                    }
                };
                let ended = || EngineError::Engine("the tab closed during the load".into());
                let event = match received {
                    // Chromium can answer the command as if the load went on.
                    Ok(event) if events::detached(&event, &tab.session) => return Err(ended()),
                    Ok(event) if event.session.as_deref() == Some(&tab.session) => event,
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) if tab.revision.detached() => return Err(ended()),
                    // The lost events can include the start of another load.
                    Err(RecvError::Lagged(_)) => {
                        dropped = Dropped::default();
                        continue;
                    }
                    Err(RecvError::Closed) => {
                        return Err(EngineError::Crashed("browser exited".into()));
                    }
                };
                let p = &event.params;
                if dropped.on(&event.method, p, &tab.target, asked.as_deref()) {
                    return Err(EngineError::NavigationFailed(LOAD_CRASHED.into()));
                }
                match event.method.as_str() {
                    // It commits no error page, so nothing else ends a reload
                    // or a step. The reply names a URL's own failure above.
                    "Network.loadingFailed" if loader.is_none() => {
                        if let Some((url, err)) = refused_document(tab, p, since).await {
                            return Err(EngineError::NavigationFailed(format!("{url}: {err}")));
                        }
                    }
                    "Page.frameStartedLoading" if in_main(p) => main_loading = true,
                    "Network.responseReceived" if in_main(p) && p["type"] == "Document" => {
                        waits.store(true, Ordering::Relaxed);
                    }
                    "Page.frameNavigated" if p.pointer("/frame/parentId").is_none() => {
                        waits.store(false, Ordering::Relaxed);
                        // Cached documents already loaded. A client-side
                        // redirect before load can commit a different loader.
                        if p.get("type").and_then(Value::as_str) == Some("BackForwardCacheRestore")
                        {
                            return Ok(());
                        }
                        loader = p
                            .pointer("/frame/loaderId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                    }
                    // The command reply can arrive before the fragment or
                    // history entry is visible to the next operation.
                    "Page.navigatedWithinDocument"
                        if !matches!(navigation, Navigation::Reload)
                            && loader.is_none()
                            && in_main(p) =>
                    {
                        return Ok(());
                    }
                    "Page.lifecycleEvent"
                        if p.get("name").and_then(Value::as_str) == Some("load")
                            && loader.is_some()
                            && p.get("loaderId").and_then(Value::as_str) == loader.as_deref()
                            && in_main(p) =>
                    {
                        return Ok(());
                    }
                    _ => {}
                }
            }
        };
        let run = async {
            if leaves {
                self.free_page(tab).await?;
                // A person can have taken the tab over while the page was
                // asked, also if it answered.
                clast_browser_engine::may_start()?;
            }
            // Only now: what loads in the tab before is not this call's.
            *lock_stop() = Some(give_up());
            tokio::select! {
                biased;
                loaded = load() => return loaded,
                () = self.load_lost(tab, self.cdp.subscribe()) => {}
            }
            // This stops it: Chromium takes no address again that it still loads.
            *lock_stop() = None;
            clast_browser_engine::may_start()?;
            *lock_stop() = Some(give_up());
            load().await
        };
        // A dropped client or an expired deadline must release the tab
        // even if the browser is still waiting for a response.
        let mut shown = tab.revision.dialog();
        crate::refuse_open(&shown)?;
        let disarm = || {
            if let Some(stop) = lock_stop().take() {
                stop.disarm();
            }
        };
        // A stop that came while the load was preparing wins before its
        // command is sent.
        tokio::select! {
            biased;
            _ = wait.stopped.notified() => {
                disarm();
                Err(EngineError::NavigationFailed(LOAD_STOPPED.into()))
            }
            // A `beforeunload` dialog holds the load until it is answered:
            // the load goes on or ends with the answer, so it is not
            // stopped here.
            dialog = crate::blocked(&mut shown) => {
                disarm();
                Err(EngineError::DialogOpened(dialog))
            }
            result = tokio::time::timeout(NAVIGATION_TIMEOUT, run) => {
                let result = result.map_err(|_| timeout())?;
                if matches!(result, Ok(()) | Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_))) {
                    disarm();
                }
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether these events, in order, end a load of loader `L2` (`None`: a
    /// load whose loader is not known).
    fn dropped(loader: Option<&str>, events: &[(&str, &str)]) -> bool {
        let mut dropped = Dropped::default();
        events.iter().any(|(event, of)| {
            let (method, params) = match *event {
                "start" => (
                    "Page.frameStartedNavigating",
                    json!({ "frameId": "T", "loaderId": of }),
                ),
                "stop" => ("Page.frameStoppedLoading", json!({ "frameId": of })),
                _ => ("Inspector.targetCrashed", json!({})),
            };
            dropped.on(method, &params, "T", loader)
        })
    }

    #[tokio::test]
    async fn an_aborted_load_waits_for_the_answer_about_its_certificate() {
        const URL: &str = "https://localhost:8443/";
        let log = Mutex::new(Log::default());
        let since = log.lock().unwrap().now();
        let question = json!({"eventId": 1, "requestURL": URL});
        let sent = json!({
            "requestId": "d", "type": "Document", "frameId": "T", "request": {"url": URL}
        });
        let failed = json!({"requestId": "d", "errorText": "net::ERR_ABORTED"});
        for (event, params) in [
            ("Network.requestWillBeSent", &sent),
            ("Security.certificateError", &question),
            ("Network.loadingFailed", &failed),
        ] {
            log.lock().unwrap().record(event, params);
        }
        let mut waits = std::pin::pin!(certificate_answered(&log, "d"));
        let soon = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(soon, &mut waits).await.is_err());
        log.lock().unwrap().drop_certificate(&question);
        waits.await;
        let (_, why) = (log.lock().unwrap().refused_document("d", "T", since)).unwrap();
        assert!(why.contains("load it again"), "{why}");
        // Nothing was asked about this one.
        certificate_answered(&log, "other").await;
    }

    #[test]
    fn a_crash_ends_only_a_load_that_stopped() {
        let (start, stop, crash) = (("start", "L2"), ("stop", "T"), ("crash", ""));
        for loader in [Some("L2"), None] {
            assert!(dropped(loader, &[start, stop, crash]));
            // Another site: the page before crashes, the load goes on.
            assert!(!dropped(loader, &[start, crash]));
            // A crash reported before the load started.
            assert!(!dropped(loader, &[stop, crash, start]));
            // An iframe stopped.
            assert!(!dropped(loader, &[start, ("stop", "F"), crash]));
            // The page went on to another one, which is still on its way.
            assert!(!dropped(loader, &[start, stop, ("start", "L3"), crash]));
        }
        // An earlier load's own end, seen only now.
        let earlier = [("start", "L1"), stop, crash, start];
        assert!(!dropped(Some("L2"), &earlier));
    }
}
