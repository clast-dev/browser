//! Tabs nobody uses go to rest ([`Context::freeze_idle`]). Firefox has no
//! freeze, but the page of a minimized window draws nothing and its timers run
//! about once a second. It keeps its state and size, and the focus stays where
//! it is.
//!
//! [`Context::freeze_idle`]: clast_browser_engine::Context::freeze_idle

use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_engine::{Result, TabId};
use futures_util::future::join_all;
use serde_json::json;

use crate::{CALL, FirefoxContext, Page, Tabs, lock};

/// Whether calls use a tab, and whether its page is at rest.
pub(crate) struct Use {
    /// The calls that use the tab now.
    calls: usize,
    /// When the last one ended.
    last: Instant,
    /// Held while the page is put to rest or woken, so a call that wakes it
    /// never runs on a page that goes to rest after that.
    state: Arc<tokio::sync::Mutex<State>>,
}

impl Default for Use {
    fn default() -> Self {
        Self {
            calls: 0,
            last: Instant::now(),
            state: Arc::default(),
        }
    }
}

#[derive(Default, PartialEq)]
enum State {
    #[default]
    Awake,
    Resting,
    /// Firefox was asked for a change and did not say that it made it.
    Unsure,
}

impl Page {
    /// Whether no call has used the tab for `idle` or uses it now, and nothing
    /// is open or held down in it.
    fn unused(&self, idle: Duration) -> bool {
        self.used.calls == 0
            && self.used.last.elapsed() >= idle
            && self.dialog.borrow().is_none()
            && self.picking.is_none()
            && self.starting_pick.is_none()
            && self.pressed.is_none()
            && self.keys.try_lock().is_ok()
    }
}

/// The browsing context of a tab that a call uses until this is dropped.
pub(crate) struct InUse {
    context: String,
    tabs: Arc<Mutex<Tabs>>,
}

impl Deref for InUse {
    type Target = String;

    fn deref(&self) -> &String {
        &self.context
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        if let Some(page) = lock(&self.tabs).0.get_mut(&self.context) {
            page.used.calls -= 1;
            page.used.last = Instant::now();
        }
    }
}

impl FirefoxContext {
    /// The browsing context behind `tab`, for a call that needs no page.
    pub(crate) fn in_use(&self, tab: &TabId) -> Result<InUse> {
        let context = self.context(tab)?;
        if let Some(page) = lock(&self.tabs).0.get_mut(&context) {
            page.used.calls += 1;
        }
        Ok(InUse {
            context,
            tabs: self.tabs.clone(),
        })
    }

    /// The browsing context behind `tab`, its page woken if it was at rest.
    pub(crate) async fn awake(&self, tab: &TabId) -> Result<InUse> {
        let context = self.in_use(tab)?;
        let state = self.page(&context, |page| page.used.state.clone())?;
        let mut state = state.lock().await;
        if *state != State::Awake {
            *state = State::Unsure;
            self.set_window(&context, "normal").await?;
            *state = State::Awake;
        }
        Ok(context)
    }

    /// Puts the tabs no call has used for `idle` to rest; returns them. All at
    /// once, since Firefox takes a second for each.
    pub(crate) async fn rest_unused(&self, idle: Duration) -> Vec<TabId> {
        // A popup gets its size, which would restore its window, at once; one
        // that opens from here on is not unused yet.
        if !lock(&self.tabs).3.is_empty() || self.mouse.popups.try_lock().is_err() {
            return Vec::new();
        }
        let opened = lock(&self.opened).0.clone();
        let rested = opened.into_iter().map(async |(tab, context)| {
            // A tab that closed meanwhile fails; the others go on.
            let rested = self.rest(&context, idle).await.unwrap_or(false);
            rested.then_some(tab)
        });
        join_all(rested).await.into_iter().flatten().collect()
    }

    async fn rest(&self, context: &str, idle: Duration) -> Result<bool> {
        let state = self.page(context, |page| page.used.state.clone())?;
        // A call that wakes the page uses it.
        let Ok(mut state) = state.try_lock() else {
            return Ok(false);
        };
        if *state == State::Resting || !self.page(context, |page| page.unused(idle))? {
            return Ok(false);
        }
        *state = State::Unsure;
        self.set_window(context, "minimized").await?;
        *state = State::Resting;
        Ok(true)
    }

    /// Changes the state of the tab's window. Neither call asks the page,
    /// which may hang.
    async fn set_window(&self, context: &str, state: &str) -> Result<()> {
        let params = json!({ "root": context, "maxDepth": 0 });
        let tree = self.call("browsingContext.getTree", params, CALL).await?;
        let window = &tree["contexts"][0]["clientWindow"];
        let params = json!({ "clientWindow": window, "state": state });
        self.call("browser.setClientWindowState", params, CALL)
            .await?;
        Ok(())
    }
}
