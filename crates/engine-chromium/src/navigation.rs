use std::sync::{Arc, Mutex};

use clast_browser_engine::{EngineError, Result, TrafficPoint};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;

use super::{NAVIGATION_TIMEOUT, Shared, Tab, Undo, str_field};

const HISTORY_POLL: std::time::Duration = std::time::Duration::from_millis(100);
/// How long a person's address bar waits to hear that a load failed.
/// Chromium answers `Page.navigate` only once the server has, so waiting
/// longer would hold back their next input.
const QUICK_FAILURE: std::time::Duration = std::time::Duration::from_secs(1);
const LOAD_STOPPED: &str = "load stopped";

/// The error of a load that [`Shared::stop_tab`] ended.
pub(super) fn stopped(e: &EngineError) -> bool {
    matches!(e, EngineError::NavigationFailed(m) if m == LOAD_STOPPED)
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
        frame: String,
        /// Set for an entry with the same top-level URL: the step may move
        /// only an iframe, so the history index tells when it is done.
        same_url_index: Option<usize>,
    },
    Reload,
}

/// Why `Page.navigate` loaded no page, from its `reply`. One stopped for its
/// certificate reads as aborted there.
fn load_error(tab: &Tab, reply: &Value) -> Option<String> {
    let error = reply.get("errorText")?.as_str()?;
    let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
    let refused = reply["loaderId"]
        .as_str()
        .filter(|_| error == "net::ERR_ABORTED")
        .and_then(|loader| log.refused_certificate(loader));
    Some(refused.unwrap_or(error).to_owned())
}

/// The URL and certificate error of the tab's document whose
/// `Network.loadingFailed` has `params`, if that is what ended it and it
/// was asked for after `since`.
fn refused_document(tab: &Tab, params: &Value, since: TrafficPoint) -> Option<(String, String)> {
    let log = tab.log.lock().unwrap_or_else(|e| e.into_inner());
    log.refused_document(params["requestId"].as_str()?, &tab.target, since)
}

impl Shared {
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
        let frame = str_field(&self.main_frame(tab).await?, "id")?;
        let same_url_index = same_url.then_some(index);
        let navigation = Navigation::History {
            entry,
            frame,
            same_url_index,
        };
        clast_browser_engine::may_start()?;
        self.load(tab, navigation, wait).await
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
        let go = self.leave_page(tab, "Page.navigate", json!({ "url": url }));
        let Ok(reply) = tokio::time::timeout(QUICK_FAILURE, go).await else {
            return Ok(());
        };
        match load_error(tab, &reply?).as_deref() {
            // No page to show (a 204, a download): the page stays, as in a
            // browser.
            None | Some("net::ERR_ABORTED") => Ok(()),
            Some(error) => Err(EngineError::NavigationFailed(format!("{url}: {error}"))),
        }
    }

    /// Sends a command that replaces the page, again while an earlier one
    /// is still swapping it, as in [`Shared::history`].
    pub(super) async fn leave_page(&self, tab: &Tab, method: &str, params: Value) -> Result<Value> {
        let mut tries = 0;
        loop {
            match self.call(tab, method, params.clone()).await {
                Err(EngineError::Engine(m)) if m.contains("Not attached") && tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                reply => return reply,
            }
        }
    }

    pub(super) async fn navigate_tab(&self, tab: &Tab, url: &str) -> Result<()> {
        self.navigate_registered(tab, url, tab.loading.begin())
            .await
    }

    /// [`Shared::navigate_tab`] for a load registered earlier.
    pub(super) async fn navigate_registered(
        &self,
        tab: &Tab,
        url: &str,
        wait: LoadWait<'_>,
    ) -> Result<()> {
        self.load(tab, Navigation::Url(url), wait).await
    }

    pub(super) async fn reload_tab(&self, tab: &Tab) -> Result<()> {
        self.load(tab, Navigation::Reload, tab.loading.begin())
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
    /// when it has a page yet (a restore may still be setting it up).
    pub(super) async fn stop_tab(&self, page: Option<&Tab>, loading: &Loading) -> Result<()> {
        let loading = loading.current().clone();
        if let Some(page) = page {
            self.call(page, "Page.stopLoading", json!({})).await?;
        }
        if let Some(loading) = loading {
            loading.notify_one();
        }
        Ok(())
    }

    async fn load(&self, tab: &Tab, navigation: Navigation<'_>, wait: LoadWait<'_>) -> Result<()> {
        let mut events = self.cdp.subscribe();
        let since = tab.log.lock().unwrap_or_else(|e| e.into_inner()).now();
        let (method, params, frame, same_url_index) = match &navigation {
            Navigation::Url(url) => ("Page.navigate", json!({ "url": url }), None, None),
            Navigation::History {
                entry,
                frame,
                same_url_index,
            } => (
                "Page.navigateToHistoryEntry",
                json!({ "entryId": entry }),
                Some(frame.as_str()),
                *same_url_index,
            ),
            Navigation::Reload => ("Page.reload", json!({}), None, None),
        };
        let timeout = || {
            let load = match navigation {
                Navigation::Url(url) => format!("load of {url}"),
                _ => format!("load after {method}"),
            };
            EngineError::Timeout(load)
        };
        let run = async {
            let reply = self.call(tab, method, params).await?;
            let mut loader = None;
            if let Navigation::Url(url) = navigation {
                if let Some(err) = load_error(tab, &reply) {
                    return Err(EngineError::NavigationFailed(format!("{url}: {err}")));
                }
                loader = reply
                    .get("loaderId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            let mut frame = frame.map(str::to_owned).or_else(|| {
                reply
                    .get("frameId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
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
                let event = match received {
                    Ok(event) if event.session.as_deref() == Some(&tab.session) => event,
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => {
                        return Err(EngineError::Crashed("browser exited".into()));
                    }
                };
                let p = &event.params;
                match event.method.as_str() {
                    // It commits no error page, so nothing else ends a reload
                    // or a step. The reply names a URL's own failure above.
                    "Network.loadingFailed"
                        if loader.is_none()
                            && let Some((url, err)) = refused_document(tab, p, since) =>
                    {
                        return Err(EngineError::NavigationFailed(format!("{url}: {err}")));
                    }
                    "Page.frameStartedLoading"
                        if frame.is_some()
                            && p.get("frameId").and_then(Value::as_str) == frame.as_deref() =>
                    {
                        main_loading = true;
                    }
                    "Page.frameNavigated" if p.pointer("/frame/parentId").is_none() => {
                        // Cached documents already loaded. A client-side
                        // redirect before load can commit a different loader.
                        if p.get("type").and_then(Value::as_str) == Some("BackForwardCacheRestore")
                        {
                            return Ok(());
                        }
                        frame = p
                            .pointer("/frame/id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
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
                            && frame.is_some()
                            && p.get("frameId").and_then(Value::as_str) == frame.as_deref() =>
                    {
                        return Ok(());
                    }
                    "Page.lifecycleEvent"
                        if p.get("name").and_then(Value::as_str) == Some("load")
                            && loader.is_some()
                            && p.get("loaderId").and_then(Value::as_str) == loader.as_deref()
                            && p.get("frameId").and_then(Value::as_str) == frame.as_deref() =>
                    {
                        return Ok(());
                    }
                    _ => {}
                }
            }
        };
        // A dropped client or an expired deadline must release the tab
        // even if the browser is still waiting for a response.
        let mut shown = tab.revision.dialog();
        crate::refuse_open(&shown)?;
        let stop = Undo::new(&self.cdp, tab, "Page.stopLoading", json!({}));
        // A stop that came while the load was preparing wins before its
        // command is sent.
        tokio::select! {
            biased;
            _ = wait.stopped.notified() => {
                stop.disarm();
                Err(EngineError::NavigationFailed(LOAD_STOPPED.into()))
            }
            // A `beforeunload` dialog holds the load until it is answered:
            // the load goes on or ends with the answer, so it is not
            // stopped here.
            dialog = crate::blocked(&mut shown) => {
                stop.disarm();
                Err(EngineError::DialogOpened(dialog))
            }
            result = tokio::time::timeout(NAVIGATION_TIMEOUT, run) => {
                let result = result.map_err(|_| timeout())?;
                if matches!(result, Ok(()) | Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_))) {
                    stop.disarm();
                }
                result
            }
        }
    }
}
