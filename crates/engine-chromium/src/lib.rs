//! Chromium implementation of the engine interface: one pinned
//! `chrome-headless-shell` over a CDP pipe, one browser context per workspace.

mod cdp;
mod download;
mod evidence;
mod snapshot;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use clast_browser_engine::{
    Area, BodyContent, Capability, ConsoleMessage, Context, Engine, EngineError, NetworkRequest,
    PageSnapshot, Recorded, ResponseBody, Result, TabId, TabInfo,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

pub use download::{CHROME_VERSION, default_cache_dir, ensure_chrome};

use cdp::{Browser, Cdp, CdpError};

const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest response body Chromium keeps per request (8 MiB); four times
/// that per tab.
const MAX_KEPT_BODY: u64 = 8 << 20;

/// Default deadline for one CDP reply.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs on the clicked element, in an isolated world the page's scripts
/// cannot patch, after the pointer moved onto it: is the element still
/// attached, and is it what the pointer hits? Only then is the press sent.
///
/// The press itself is a person's click at that point. Whatever the page
/// does in response, such as re-rendering on press or forwarding to a
/// hidden input, is what a person clicking there would get, and shows in
/// the next snapshot. The engine never picks another element for a ref: a
/// stale ref fails, and nothing is matched by role or name.
const HIT_CHECK: &str = "function (x, y) {
    if (!this.isConnected) return 'detached';
    const root = this.getRootNode();
    const hit = (root.elementFromPoint ? root : document).elementFromPoint(x, y);
    return hit && (hit === this || this.contains(hit)) ? 'ok' : 'covered';
}";

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Run without Chromium's sandbox, for kernels that block it.
    pub no_sandbox: bool,
    /// Deadline for each CDP reply.
    pub call_timeout: Duration,
    /// Viewport of new tabs in CSS pixels; Chromium's default (800×600)
    /// when unset.
    pub window_size: Option<(u32, u32)>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            no_sandbox: false,
            call_timeout: CALL_TIMEOUT,
            window_size: None,
        }
    }
}

/// Longest side of a full-page or element capture in CSS pixels:
/// Chromium's largest texture. A longer page (infinite scroll) or element is
/// cut there, which also keeps the reply line the client buffers bounded.
const MAX_CAPTURE: f64 = 16384.0;

pub struct Chromium {
    browser: Browser,
}

impl Chromium {
    /// Starts the browser. The process lives as long as this value.
    pub async fn launch(executable: &Path, opts: &LaunchOptions) -> Result<Self> {
        let browser = Browser::launch(executable, opts)
            .map_err(|e| EngineError::Engine(format!("launch {}: {e}", executable.display())))?;
        // First round trip proves the pipe works before anyone connects.
        browser
            .cdp
            .call(None, "Browser.getVersion", json!({}))
            .await
            .map_err(engine)?;
        Ok(Self { browser })
    }

    pub fn pid(&self) -> u32 {
        self.browser.pid()
    }

    /// Open page targets in the whole browser. For tests and diagnostics;
    /// no client reaches this.
    pub async fn page_count(&self) -> Result<usize> {
        let reply = self
            .browser
            .cdp
            .call(None, "Target.getTargets", json!({}))
            .await
            .map_err(engine)?;
        Ok(reply
            .get("targetInfos")
            .and_then(Value::as_array)
            .map_or(0, |t| {
                t.iter()
                    .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                    .count()
            }))
    }
}

impl Engine for Chromium {
    type Context = ChromiumContext;

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::Snapshot,
            Capability::Input,
            Capability::Screenshot,
            Capability::Console,
            Capability::Network,
        ]
    }

    async fn create_context(&self) -> Result<ChromiumContext> {
        let cdp = self.browser.cdp.clone();
        let reply = cdp
            .call(
                None,
                "Target.createBrowserContext",
                json!({ "disposeOnDetach": false }),
            )
            .await
            .map_err(engine)?;
        Ok(ChromiumContext {
            cdp,
            context: str_field(&reply, "browserContextId")?,
            tabs: Mutex::default(),
            next_tab: AtomicU64::new(1),
        })
    }
}

/// One browser context: its own cookies, storage, tabs and lock.
pub struct ChromiumContext {
    cdp: Arc<Cdp>,
    context: String,
    tabs: Mutex<HashMap<String, Arc<Tab>>>,
    next_tab: AtomicU64,
}

struct Tab {
    target: String,
    session: String,
    refs: Mutex<Refs>,
    /// Held for each navigate, snapshot and action, so a navigation never
    /// runs between resolving a ref and acting on it.
    busy: Mutex<()>,
    /// Console and network evidence, filled by `recorder`.
    log: Arc<std::sync::Mutex<evidence::Log>>,
    recorder: tokio::task::AbortHandle,
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.recorder.abort();
    }
}

/// Refs of one tab. They belong to one document (CDP loader id); when the
/// document changes they all become stale. The counter never resets, so an
/// old `eN` can never name an element of a newer document.
#[derive(Default)]
struct Refs {
    next: u64,
    loader: String,
    by_ref: HashMap<u64, i64>,
    by_node: HashMap<i64, u64>,
}

impl Refs {
    fn enter(&mut self, loader: &str) {
        if self.loader != loader {
            self.loader = loader.to_owned();
            self.by_ref.clear();
            self.by_node.clear();
        }
    }

    fn assign(&mut self, backend: i64) -> String {
        let n = match self.by_node.get(&backend) {
            Some(n) => *n,
            None => {
                self.next += 1;
                self.by_ref.insert(self.next, backend);
                self.by_node.insert(backend, self.next);
                self.next
            }
        };
        format!("e{n}")
    }

    fn resolve(&self, r: &str) -> Result<i64> {
        let n = r
            .strip_prefix('e')
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| EngineError::UnknownRef(r.to_owned()))?;
        match self.by_ref.get(&n) {
            Some(backend) => Ok(*backend),
            None if n >= 1 && n <= self.next => Err(EngineError::StaleRef(r.to_owned())),
            None => Err(EngineError::UnknownRef(r.to_owned())),
        }
    }
}

impl ChromiumContext {
    /// URL and title of every page target in this context, by target id.
    async fn live_targets(&self) -> Result<HashMap<String, TabInfo>> {
        let reply = self
            .cdp
            .call(None, "Target.getTargets", json!({}))
            .await
            .map_err(engine)?;
        // A malformed reply is an error, never evidence that tabs are gone:
        // callers unregister tabs whose target is missing from this map.
        let infos = reply
            .get("targetInfos")
            .and_then(Value::as_array)
            .ok_or_else(|| EngineError::Engine("Target.getTargets without targetInfos".into()))?;
        let mut live = HashMap::new();
        for t in infos {
            if t.get("browserContextId").and_then(Value::as_str) != Some(&self.context) {
                continue;
            }
            let info = TabInfo {
                url: str_field(t, "url")?,
                title: str_field(t, "title")?,
            };
            live.insert(str_field(t, "targetId")?, info);
        }
        Ok(live)
    }

    async fn tab(&self, tab: &TabId) -> Result<Arc<Tab>> {
        self.tabs
            .lock()
            .await
            .get(&tab.0)
            .cloned()
            .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))
    }

    async fn call(&self, tab: &Tab, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call(Some(&tab.session), method, params)
            .await
            .map_err(engine)
    }

    /// A call on the element behind ref `r`; CDP errors become element errors.
    async fn on_element(&self, tab: &Tab, r: &str, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call(Some(&tab.session), method, params)
            .await
            .map_err(|e| element_error(r, e))
    }

    /// The current main-frame document of `tab`: (loader id, URL).
    async fn document(&self, tab: &Tab) -> Result<(String, String)> {
        let tree = self.call(tab, "Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame")
            .ok_or_else(|| EngineError::Engine("frame tree without a main frame".into()))?;
        Ok((str_field(frame, "loaderId")?, str_field(frame, "url")?))
    }

    /// Navigates and waits for the main frame's load. A page that redirects
    /// itself (`location.replace`) before loading commits a new document; the
    /// wait follows it and ends on that document's load. The tab's `busy`
    /// lock keeps other clients' navigations out, so every main-frame commit
    /// seen here belongs to this navigation.
    async fn navigate_tab(&self, tab: &Tab, url: &str) -> Result<()> {
        let mut events = self.cdp.subscribe();
        let run = async {
            let reply = self
                .call(tab, "Page.navigate", json!({ "url": url }))
                .await?;
            if let Some(err) = reply.get("errorText").and_then(Value::as_str) {
                return Err(EngineError::NavigationFailed(format!("{url}: {err}")));
            }
            // No loader id: a same-document navigation, nothing to wait for.
            let Some(mut loader) = reply
                .get("loaderId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return Ok(());
            };
            loop {
                let ev = match events.recv().await {
                    Ok(ev) if ev.session.as_deref() == Some(&tab.session) => ev,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return Err(EngineError::Engine("browser exited".into())),
                };
                let p = &ev.params;
                match ev.method.as_str() {
                    "Page.frameNavigated" if p.pointer("/frame/parentId").is_none() => {
                        if let Some(l) = p.pointer("/frame/loaderId").and_then(Value::as_str) {
                            loader = l.to_owned();
                        }
                    }
                    "Page.lifecycleEvent"
                        if p.get("name").and_then(Value::as_str) == Some("load")
                            && p.get("loaderId").and_then(Value::as_str)
                                == Some(loader.as_str()) =>
                    {
                        return Ok(());
                    }
                    _ => {}
                }
            }
        };
        tokio::time::timeout(NAVIGATION_TIMEOUT, run)
            .await
            .map_err(|_| EngineError::Timeout(format!("load of {url}")))?
    }

    /// Attaches to a new target and enables the events tabs rely on.
    async fn attach(&self, target: &str, url: Option<&str>) -> Result<Tab> {
        let attached = self
            .cdp
            .call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
            )
            .await
            .map_err(engine)?;
        let session = str_field(&attached, "sessionId")?;
        // Subscribed before the domains are enabled, so no early event is lost.
        let log = Arc::default();
        let recorder = tokio::spawn(evidence::record(
            self.cdp.subscribe(),
            session.clone(),
            Arc::clone(&log),
        ))
        .abort_handle();
        let tab = Tab {
            target: target.to_owned(),
            session,
            refs: Mutex::default(),
            busy: Mutex::default(),
            log,
            recorder,
        };
        self.call(&tab, "Page.enable", json!({})).await?;
        self.call(&tab, "Runtime.enable", json!({})).await?;
        // Chromium keeps bodies for `response_body` within these bounds; a
        // larger one is dropped there, so the daemon never reads it whole.
        self.call(
            &tab,
            "Network.enable",
            json!({ "maxResourceBufferSize": MAX_KEPT_BODY, "maxTotalBufferSize": 4 * MAX_KEPT_BODY }),
        )
        .await?;
        self.call(
            &tab,
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
        )
        .await?;
        if let Some(url) = url {
            self.navigate_tab(&tab, url).await?;
        }
        Ok(tab)
    }

    /// Calls `function` on the element in the isolated click world.
    async fn on_isolated(
        &self,
        tab: &Tab,
        object: &str,
        function: &str,
        args: Value,
    ) -> Result<String> {
        let reply = self
            .call(
                tab,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object,
                    "functionDeclaration": function,
                    "arguments": args,
                    "returnByValue": true,
                }),
            )
            .await?;
        Ok(reply
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    /// The element as an object in a fresh isolated world of the main frame.
    async fn isolated_element(&self, tab: &Tab, r: &str, node: i64, group: &str) -> Result<String> {
        let tree = self.call(tab, "Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::Engine("frame tree without a main frame".into()))?;
        let world = self
            .call(
                tab,
                "Page.createIsolatedWorld",
                json!({ "frameId": frame, "worldName": "clast-click" }),
            )
            .await?;
        let context = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| EngineError::Engine("isolated world without a context".into()))?;
        let object = self
            .on_element(
                tab,
                r,
                "DOM.resolveNode",
                json!({ "backendNodeId": node, "executionContextId": context, "objectGroup": group }),
            )
            .await?;
        object
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))
    }

    /// Checks the element (see [`HIT_CHECK`]), then presses and releases at
    /// (x, y).
    async fn checked_click(&self, tab: &Tab, r: &str, node: i64, x: f64, y: f64) -> Result<()> {
        let group = "clast-click";
        let object = self.isolated_element(tab, r, node, group).await?;
        let checked = self
            .on_isolated(
                tab,
                &object,
                HIT_CHECK,
                json!([{ "value": x }, { "value": y }]),
            )
            .await;
        let _ = self
            .call(
                tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": group }),
            )
            .await;
        verdict(r, &checked?, "ok")?;
        for kind in ["mousePressed", "mouseReleased"] {
            self.call(
                tab,
                "Input.dispatchMouseEvent",
                json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 }),
            )
            .await?;
        }
        Ok(())
    }

    /// Backend node id for `r`, checked against the tab's current document.
    async fn element(&self, tab: &Tab, r: &str) -> Result<i64> {
        let (loader, _) = self.document(tab).await?;
        let mut refs = tab.refs.lock().await;
        refs.enter(&loader);
        refs.resolve(r)
    }

    /// Border box of the element behind `r` in document CSS pixels:
    /// (x, y, width, height). Scrolls it into view first, as for a click.
    /// Main-frame elements only: a ref inside an out-of-process iframe would
    /// get that frame's coordinates.
    async fn element_box(&self, tab: &Tab, r: &str) -> Result<(f64, f64, f64, f64)> {
        let node = self.element(tab, r).await?;
        let target = json!({ "backendNodeId": node });
        self.on_element(tab, r, "DOM.scrollIntoViewIfNeeded", target.clone())
            .await?;
        let model = self.on_element(tab, r, "DOM.getBoxModel", target).await?;
        let metrics = self.call(tab, "Page.getLayoutMetrics", json!({})).await?;
        let scroll = |key: &str| {
            metrics
                .pointer(&format!("/cssVisualViewport/{key}"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        let (left, top, right, bottom) = model
            .pointer("/model/border")
            .and_then(bounds)
            .ok_or_else(|| EngineError::NotInteractable(r.to_owned(), "no box".into()))?;
        if right - left < 1.0 || bottom - top < 1.0 {
            return Err(EngineError::NotInteractable(
                r.to_owned(),
                "the element has no size".into(),
            ));
        }
        Ok((
            left + scroll("pageX"),
            top + scroll("pageY"),
            right - left,
            bottom - top,
        ))
    }
}

impl Context for ChromiumContext {
    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        // If the reply only comes after the deadline, close what it created:
        // the caller already got an error and no tab id.
        let cdp = self.cdp.clone();
        let close_late: cdp::Late = Box::new(move |reply| {
            if let Some(target) = reply.get("targetId").and_then(Value::as_str) {
                cdp.send_and_forget("Target.closeTarget", json!({ "targetId": target }));
            }
        });
        let target = self
            .cdp
            .call_creating(
                None,
                "Target.createTarget",
                json!({ "url": "about:blank", "browserContextId": self.context }),
                close_late,
            )
            .await
            .map_err(engine)?;
        let target_id = str_field(&target, "targetId")?;
        let tab = match self.attach(&target_id, url).await {
            Ok(tab) => Arc::new(tab),
            Err(e) => {
                // The client never gets an id for it, so nobody else could
                // close it: a failed open must not leave a tab behind.
                let _ = self
                    .cdp
                    .call(None, "Target.closeTarget", json!({ "targetId": target_id }))
                    .await;
                return Err(e);
            }
        };
        let id = format!("t{}", self.next_tab.fetch_add(1, Ordering::Relaxed));
        self.tabs.lock().await.insert(id.clone(), tab);
        Ok(TabId(id))
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        let tab = self.tab(tab).await?;
        let reply = self
            .cdp
            .call(
                None,
                "Target.getTargetInfo",
                json!({ "targetId": tab.target }),
            )
            .await
            .map_err(engine)?;
        let info = reply
            .get("targetInfo")
            .ok_or_else(|| EngineError::Engine("CDP reply without targetInfo".into()))?;
        Ok(TabInfo {
            url: str_field(info, "url")?,
            title: str_field(info, "title")?,
        })
    }

    /// Reconciles with the browser: a registered tab whose target is gone
    /// (closed by a close that timed out, or by the page itself) is
    /// unregistered here instead of failing the whole list.
    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        // Only tabs registered before the browser is asked can be judged
        // gone; one opened meanwhile is simply not listed yet.
        let known: Vec<(String, String)> = self
            .tabs
            .lock()
            .await
            .iter()
            .map(|(id, t)| (id.clone(), t.target.clone()))
            .collect();
        let live = self.live_targets().await?;
        let mut tabs = Vec::with_capacity(known.len());
        let mut registry = self.tabs.lock().await;
        for (id, target) in known {
            match live.get(&target) {
                Some(info) => tabs.push((TabId(id), info.clone())),
                None => {
                    registry.remove(&id);
                }
            }
        }
        drop(registry);
        tabs.sort_by_key(|(id, _)| id.0[1..].parse::<u64>().unwrap_or(u64::MAX));
        Ok(tabs)
    }

    /// The tab stays registered until its target is confirmed gone, so a
    /// failed, timed-out or cancelled close never leaves a page no client
    /// can see. A close that fails ambiguously is settled by asking the
    /// browser whether the target still exists.
    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        let entry = self.tab(tab).await?;
        let closed = self
            .cdp
            .call(
                None,
                "Target.closeTarget",
                json!({ "targetId": entry.target }),
            )
            .await;
        if let Err(e) = closed
            && self.live_targets().await?.contains_key(&entry.target)
        {
            return Err(engine(e));
        }
        self.tabs.lock().await.remove(&tab.0);
        Ok(())
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.busy.lock().await;
        self.navigate_tab(&tab, url).await
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        let tab = self.tab(tab).await?;
        let _busy = tab.busy.lock().await;
        let (loader, url) = self.document(&tab).await?;
        let tree = self
            .call(&tab, "Accessibility.getFullAXTree", json!({}))
            .await?;
        // A navigation between the two calls would pair refs with the wrong
        // document; refuse rather than hand out refs that point nowhere.
        let (after, _) = self.document(&tab).await?;
        if after != loader {
            return Err(EngineError::Engine(
                "page navigated during snapshot; retry".into(),
            ));
        }
        let nodes = tree
            .get("nodes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut refs = tab.refs.lock().await;
        refs.enter(&loader);
        let text = snapshot::render(nodes, |backend| refs.assign(backend));
        Ok(PageSnapshot { url, text })
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.busy.lock().await;
        let node = self.element(&tab, r).await?;
        let target = json!({ "backendNodeId": node });
        self.on_element(&tab, r, "DOM.scrollIntoViewIfNeeded", target.clone())
            .await?;
        let quads = self
            .on_element(&tab, r, "DOM.getContentQuads", target)
            .await?;
        let metrics = self.call(&tab, "Page.getLayoutMetrics", json!({})).await?;
        let viewport = (
            metrics
                .pointer("/cssLayoutViewport/clientWidth")
                .and_then(Value::as_f64)
                .unwrap_or(f64::MAX),
            metrics
                .pointer("/cssLayoutViewport/clientHeight")
                .and_then(Value::as_f64)
                .unwrap_or(f64::MAX),
        );
        let (x, y) = quads
            .get("quads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|q| visible_center(q, viewport))
            .ok_or_else(|| EngineError::NotInteractable(r.to_owned(), "no visible box".into()))?;
        self.call(
            &tab,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        )
        .await?;
        self.checked_click(&tab, r, node, x, y).await
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.busy.lock().await;
        let node = self.element(&tab, r).await?;
        self.on_element(&tab, r, "DOM.focus", json!({ "backendNodeId": node }))
            .await?;
        self.call(&tab, "Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    async fn screenshot(&self, tab: &TabId, area: &Area) -> Result<Vec<u8>> {
        let tab = self.tab(tab).await?;
        let mut params = json!({ "format": "png" });
        // Measuring and capturing as one step: another client's navigation
        // in between would move the box.
        let _busy = match area {
            Area::Viewport => None,
            _ => Some(tab.busy.lock().await),
        };
        // A clip is in document CSS pixels; captureBeyondViewport renders
        // what lies outside the viewport instead of leaving it blank.
        let clip = match area {
            Area::Viewport => None,
            Area::FullPage => {
                let metrics = self.call(&tab, "Page.getLayoutMetrics", json!({})).await?;
                let size = |key| {
                    metrics
                        .pointer(&format!("/cssContentSize/{key}"))
                        .and_then(Value::as_f64)
                        .ok_or_else(|| {
                            EngineError::Engine("layout metrics without a content size".into())
                        })
                };
                Some((0.0, 0.0, size("width")?, size("height")?))
            }
            Area::Element(r) => Some(self.element_box(&tab, r).await?),
        };
        if let Some((x, y, width, height)) = clip {
            let (width, height) = (width.min(MAX_CAPTURE), height.min(MAX_CAPTURE));
            params["clip"] =
                json!({ "x": x, "y": y, "width": width, "height": height, "scale": 1 });
            params["captureBeyondViewport"] = json!(true);
        }
        let shot = self.call(&tab, "Page.captureScreenshot", params).await?;
        base64::engine::general_purpose::STANDARD
            .decode(str_field(&shot, "data")?)
            .map_err(|e| EngineError::Engine(format!("screenshot data: {e}")))
    }

    async fn console(&self, tab: &TabId) -> Result<Recorded<ConsoleMessage>> {
        let tab = self.tab(tab).await?;
        Ok(tab.log.lock().unwrap_or_else(|e| e.into_inner()).console())
    }

    async fn network(&self, tab: &TabId) -> Result<Recorded<NetworkRequest>> {
        let tab = self.tab(tab).await?;
        Ok(tab.log.lock().unwrap_or_else(|e| e.into_inner()).requests())
    }

    async fn response_body(
        &self,
        tab: &TabId,
        request: &str,
        max_bytes: usize,
    ) -> Result<ResponseBody> {
        let tab = self.tab(tab).await?;
        let unknown = || EngineError::UnknownRequest(request.to_owned());
        // Only ids this tab recorded: never a request of another tab.
        let url = tab
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .url_of(request)
            .ok_or_else(unknown)?;
        let reply = self
            .cdp
            .call(
                Some(&tab.session),
                "Network.getResponseBody",
                json!({ "requestId": request }),
            )
            .await
            .map_err(|e| {
                if e.message.contains("No resource with given identifier") {
                    unknown()
                } else if e.timed_out {
                    engine(e)
                } else {
                    // Recorded, but still loading, too large to keep, or gone
                    // with its document.
                    EngineError::Engine(format!(
                        "body of {request} is not available: {}",
                        e.message
                    ))
                }
            })?;
        let data = str_field(&reply, "body")?;
        if reply.get("base64Encoded").and_then(Value::as_bool) == Some(true) {
            let mut bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| EngineError::Engine(format!("response body: {e}")))?;
            let truncated = bytes.len() > max_bytes;
            bytes.truncate(max_bytes);
            Ok(ResponseBody {
                url,
                content: BodyContent::Binary(bytes),
                truncated,
            })
        } else {
            let mut text = data;
            let truncated = text.len() > max_bytes;
            if truncated {
                let mut cut = max_bytes;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            Ok(ResponseBody {
                url,
                content: BodyContent::Text(text),
                truncated,
            })
        }
    }
}

/// Center of the part of a CDP quad `[x1,y1,…,x4,y4]` (viewport CSS
/// pixels) that lies inside the viewport `(width, height)`: an element
/// wider than the viewport has its full center off-screen. `None` when
/// nothing of it is visible. The hit check then confirms the point.
fn visible_center(quad: &Value, (width, height): (f64, f64)) -> Option<(f64, f64)> {
    let (left, top, right, bottom) = bounds(quad)?;
    let (left, top) = (left.max(0.0), top.max(0.0));
    let (right, bottom) = (right.min(width), bottom.min(height));
    (right - left > 1.0 && bottom - top > 1.0).then(|| ((left + right) / 2.0, (top + bottom) / 2.0))
}

/// Bounding rectangle `(left, top, right, bottom)` of a CDP quad
/// `[x1,y1,…,x4,y4]`.
fn bounds(quad: &Value) -> Option<(f64, f64, f64, f64)> {
    let q: Vec<f64> = quad.as_array()?.iter().filter_map(Value::as_f64).collect();
    if q.len() != 8 {
        return None;
    }
    let xs = [q[0], q[2], q[4], q[6]];
    let ys = [q[1], q[3], q[5], q[7]];
    Some((
        xs.iter().copied().fold(f64::MAX, f64::min),
        ys.iter().copied().fold(f64::MAX, f64::min),
        xs.iter().copied().fold(f64::MIN, f64::max),
        ys.iter().copied().fold(f64::MIN, f64::max),
    ))
}

/// Maps the hit check's answer to a result: `want` means go on.
fn verdict(r: &str, got: &str, want: &str) -> Result<()> {
    match got {
        g if g == want => Ok(()),
        "detached" => Err(EngineError::StaleRef(r.to_owned())),
        "covered" => Err(EngineError::NotInteractable(
            r.to_owned(),
            "the pointer hits another element".into(),
        )),
        other => Err(EngineError::NotInteractable(
            r.to_owned(),
            format!("click not delivered to the element ({other})"),
        )),
    }
}

/// A node removed from its document is a stale ref, not an engine fault.
fn element_error(r: &str, e: CdpError) -> EngineError {
    if e.timed_out {
        engine(e)
    } else if e.message.contains("No node") || e.message.contains("node with given id") {
        EngineError::StaleRef(r.to_owned())
    } else {
        EngineError::NotInteractable(r.to_owned(), e.message)
    }
}

/// A page that stops answering (a script in an endless loop) is a typed
/// timeout; the client can open another tab.
fn engine(e: CdpError) -> EngineError {
    if e.timed_out {
        EngineError::Timeout(e.message)
    } else {
        EngineError::Engine(e.message)
    }
}

fn str_field(v: &Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| EngineError::Engine(format!("CDP reply without {key}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A target that goes away without `close_tab` (a close that timed out
    /// but still ran, or the page closing itself) is dropped from the list
    /// instead of failing it; the other tabs stay listed, and closing the
    /// gone tab again succeeds (OCR findings on 40a6040).
    #[tokio::test]
    async fn a_target_gone_behind_the_engines_back_leaves_the_list() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let kept = context.open_tab(None).await.unwrap();
        let gone = context.open_tab(None).await.unwrap();
        let other = context.open_tab(None).await.unwrap();
        let target = context.tab(&gone).await.unwrap().target.clone();
        context
            .cdp
            .call(None, "Target.closeTarget", json!({ "targetId": target }))
            .await
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ids: Vec<TabId> = context
                .list_tabs()
                .await
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            if ids == [kept.clone(), other.clone()] {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "still listed: {ids:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(matches!(
            context.snapshot(&gone).await.unwrap_err(),
            EngineError::UnknownTab(_)
        ));
    }

    /// A close whose target is already gone (its reply was lost or came too
    /// late) counts as done instead of keeping a dead registration.
    #[tokio::test]
    async fn closing_an_already_gone_target_unregisters_it() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        let target = context.tab(&tab).await.unwrap().target.clone();
        context
            .cdp
            .call(None, "Target.closeTarget", json!({ "targetId": target }))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while context.live_targets().await.unwrap().contains_key(&target) {
            assert!(std::time::Instant::now() < deadline, "target never closed");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        context.close_tab(&tab).await.unwrap();
        assert!(matches!(
            context.close_tab(&tab).await.unwrap_err(),
            EngineError::UnknownTab(_)
        ));
    }

    #[test]
    fn refs_go_stale_when_the_document_changes_and_never_repeat() {
        let mut refs = Refs::default();
        refs.enter("doc-a");
        assert_eq!(refs.assign(10), "e1");
        assert_eq!(refs.assign(11), "e2");
        assert_eq!(refs.assign(10), "e1", "same element keeps its ref");
        assert_eq!(refs.resolve("e2").unwrap(), 11);

        refs.enter("doc-b");
        assert!(matches!(refs.resolve("e1"), Err(EngineError::StaleRef(_))));
        assert_eq!(refs.assign(10), "e3", "counter continues across documents");
        assert!(matches!(
            refs.resolve("e9"),
            Err(EngineError::UnknownRef(_))
        ));
        assert!(matches!(
            refs.resolve("x1"),
            Err(EngineError::UnknownRef(_))
        ));
    }

    #[test]
    fn click_point_is_the_center_of_the_visible_part() {
        let vp = (800.0, 600.0);
        assert_eq!(
            visible_center(&json!([0, 0, 10, 0, 10, 20, 0, 20]), vp),
            Some((5.0, 10.0))
        );
        // 2000 px wide from the left edge: the visible part is 0..800.
        assert_eq!(
            visible_center(&json!([0, 0, 2000, 0, 2000, 40, 0, 40]), vp),
            Some((400.0, 20.0))
        );
        assert_eq!(visible_center(&json!([0, 0, 0, 0, 0, 0, 0, 0]), vp), None);
        // Entirely off-screen.
        assert_eq!(
            visible_center(&json!([900, 0, 950, 0, 950, 20, 900, 20]), vp),
            None
        );
    }
}
