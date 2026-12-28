//! The element picker on Chromium (#666): the engine-neutral overlay
//! ([`picker_expression`]) runs in an isolated world of the main frame, and this
//! module is its binding.
//!
//! The binding is [`BINDING`], exposed only in the world named [`WORLD`], so
//! the page's own scripts can neither see the overlay nor report a pick.
//! The overlay reports `{"kind":"pick",..}` or `{"kind":"cancel"}`; one task
//! per pick waits for that, turns the picked element into a ref of the same
//! series snapshots use, and sends the tab event.
//!
//! The isolated world protects the binding and the controller. The overlay's
//! host element is in the page's shared DOM: page code can see and remove it,
//! which ends the pick (the overlay checks at its next event).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use clast_browser_engine::{
    Bounds, DriveInput, EngineError, MAX_ANCHOR, Result, TabEvent, TabEventKind, TabId,
    anchor_expression, from_page_json, picker_expression, report_reload, reporting_reload,
};
use serde_json::{Value, json};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::cdp::{Cdp, Event};
use crate::{ChromiumContext, Tab, Undo, str_field};

/// The isolated world the overlay runs in; the binding exists only there.
pub const WORLD: &str = "clast-pick";
pub const BINDING: &str = "clastPick";

const GROUP: &str = "clast-pick";

/// A running pick: its id, the overlay's world and the task that waits for
/// it. Isolated worlds of one name are reused across picks, so everything
/// the page side holds is keyed by the pick's id: a late or repeated call
/// for one pick can never touch another.
pub struct Picking {
    id: u64,
    context: i64,
    pub(crate) task: tokio::task::AbortHandle,
}

static NEXT: AtomicU64 = AtomicU64::new(1);

/// Where pick `id`'s controller lives in the overlay's world.
fn key(id: u64) -> String {
    format!("globalThis.__clastPicker{id}")
}

/// Ends pick `id`'s overlay, if it is still there; it reports the cancel.
fn cancel_src(id: u64) -> String {
    let k = key(id);
    format!("(() => {{ const p = {k}; delete {k}; if (p) p.cancel(); }})()")
}

/// Has pick `id` pick what is at the point, unless it is over.
fn pick_src(id: u64, [x, y]: [f64; 2], extend: bool) -> String {
    format!("{}?.pick({x}, {y}, {extend})", key(id))
}

/// Pick `id`'s picked element, once, as an object.
fn take_src(id: u64) -> String {
    let k = key(id);
    format!("(() => {{ const p = {k}; delete {k}; return p && p.take(); }})()")
}

/// Hides the highlight of the pick `id`, or shows it again.
fn show_src(id: u64, visible: bool) -> String {
    format!("{}?.show({visible})", key(id))
}

fn forget_src(id: u64) -> String {
    format!("delete {}", key(id))
}

impl ChromiumContext {
    /// Sends a key to the picker only, dropping it if the pick ended meanwhile.
    pub async fn drive_picker_key(
        &self,
        tab: &TabId,
        key: clast_browser_engine::Chord,
    ) -> Result<()> {
        if let Some(tab) = self.live_tab(tab).await? {
            self.pick_takes(&tab, &DriveInput::Key(key)).await?;
        }
        Ok(())
    }
}

impl crate::Shared {
    /// Runs as its own task: a client that hangs up mid-start does not leave
    /// the tab half set up, because the start still ends one way or the
    /// other (running, or rolled back).
    pub(crate) async fn start_pick(self: &Arc<Self>, id: &TabId) -> Result<()> {
        let (this, id) = (self.clone(), id.clone());
        // The task has no reload scope of its own: it reports a reload of
        // the tab (an unloaded one is loaded first) to the caller's.
        let (done, reloaded) =
            tokio::spawn(reporting_reload(
                async move { this.start_pick_now(&id).await },
            ))
            .await
            .map_err(|e| EngineError::Engine(format!("pick start: {e}")))?;
        if let Some(url) = reloaded {
            report_reload(url);
        }
        done
    }

    async fn start_pick_now(self: &Arc<Self>, id: &TabId) -> Result<()> {
        let tab = self.tab(id).await?;
        // Starts and cancels of one tab take turns, so a cancel never lands
        // between the state being published and the overlay being there.
        let _gate = tab.pick_gate.lock().await;
        let _busy = tab.turn().await?;
        if lock(&tab).is_some() {
            return Err(EngineError::Busy(
                "a pick is already running on this tab".into(),
            ));
        }
        // A capture under way has no highlight to hide yet.
        let free = async { Ok(tab.capture.lock().await) };
        let _capture = self.unless_dialog(&tab, free).await?;
        let pick = NEXT.fetch_add(1, Ordering::Relaxed);
        let revision = tab.revision.get();
        let frame = self.main_frame(&tab).await?;
        let world = self
            .call(
                &tab,
                "Page.createIsolatedWorld",
                json!({ "frameId": str_field(&frame, "id")?, "worldName": WORLD }),
            )
            .await?;
        let context = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| EngineError::Engine("isolated world without a context".into()))?;
        // Subscribed before the overlay starts, so no report is missed.
        let task = tokio::spawn(wait(
            self.cdp.subscribe(),
            self.cdp.clone(),
            (tab.session.clone(), (pick, revision), context),
            (id.clone(), Arc::downgrade(&tab.0)),
            self.events.clone(),
        ))
        .abort_handle();
        *lock(&tab) = Some(Picking {
            id: pick,
            context,
            task,
        });
        let source = format!(
            "{} = ({})(s => {BINDING}('{pick}:' + s)); undefined",
            key(pick),
            picker_expression()
        );
        let started = self
            .call(
                &tab,
                "Runtime.evaluate",
                json!({ "expression": source, "contextId": context }),
            )
            .await
            .and_then(|r| match r.get("exceptionDetails") {
                None => Ok(()),
                Some(_) => Err(EngineError::Engine("the picker did not start".into())),
            });
        if started.is_err() {
            if let Some(p) = lock(&tab).take() {
                p.task.abort();
            }
            // The install may still run, late (a timed-out call is sent
            // all the same): commands of a session run in order, so this
            // one removes it, and one that a dialog holds up goes after it.
            let cancel = json!({ "expression": cancel_src(pick), "contextId": context });
            if let Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) =
                self.call(&tab, "Runtime.evaluate", cancel.clone()).await
            {
                self.after_dialog(&tab, "Runtime.evaluate", cancel);
            }
        }
        started
    }

    /// Does nothing for a tab that is unloaded: it has no pick, and ending
    /// one must not load it again.
    pub(crate) async fn end_pick(self: &Arc<Self>, id: &TabId) -> Result<()> {
        let Some(tab) = self.live_tab(id).await? else {
            return Ok(());
        };
        let _gate = tab.pick_gate.lock().await;
        let Some((pick, context)) = lock(&tab).as_ref().map(|p| (p.id, p.context)) else {
            return Ok(());
        };
        // The overlay reports the cancel itself; the task sends the event.
        // Under a dialog the page cannot run it: the pick ends without it, and
        // the overlay goes once the dialog is gone.
        let cancel = json!({ "expression": cancel_src(pick), "contextId": context });
        match self.call(&tab, "Runtime.evaluate", cancel.clone()).await {
            Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_)) => {
                // The task may stop before it lets go of the element.
                let release = json!({ "objectGroup": GROUP });
                self.after_dialog_all(
                    &tab,
                    vec![
                        ("Runtime.evaluate", cancel),
                        ("Runtime.releaseObjectGroup", release),
                    ],
                );
                let kind = TabEventKind::PickCancelled;
                if let Some(ended) = finish(&tab, id.clone(), pick, kind, &self.events) {
                    ended.task.abort();
                }
                return Ok(());
            }
            cancelled => cancelled?,
        };
        // Returns once the pick is over, so a start may follow at once.
        let over = async {
            while lock(&tab).as_ref().is_some_and(|p| p.id == pick) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), over).await;
        Ok(())
    }

    /// Takes a person's click while a pick runs: the picker names what is
    /// there, and the page gets no press. `false` leaves the input to the
    /// page. Also while the page is about to be replaced, as it may stay.
    pub(crate) async fn pick_takes(&self, tab: &Tab, input: &DriveInput) -> Result<bool> {
        let none = lock(tab).is_none() && tab.pick_pressed.load(Ordering::Relaxed) == 0;
        if none || (!presses(input) && pick_key(input).is_none()) {
            return Ok(false);
        }
        let _busy = tab.turn_on_any_page().await?;
        self.pick_takes_now(tab, input).await
    }

    /// [`Self::pick_takes`] with the tab's turn held, so no pick starts
    /// meanwhile.
    pub(crate) async fn pick_takes_now(&self, tab: &Tab, input: &DriveInput) -> Result<bool> {
        if let Some((key_name, extend)) = pick_key(input) {
            let Some((id, context)) = lock(tab).as_ref().map(|p| (p.id, p.context)) else {
                return Ok(false);
            };
            let expression = format!("{}?.key({}, {extend})", key(id), json!(key_name));
            self.call(
                tab,
                "Runtime.evaluate",
                json!({ "expression": expression, "contextId": context }),
            )
            .await?;
            return Ok(true);
        }
        if !presses(input) {
            return Ok(false);
        }
        let pressed = &tab.pick_pressed;
        let pick = lock(tab).as_ref().map(|p| (p.id, p.context));
        let at = match input {
            DriveInput::Down { .. } => {
                pressed.store(pick.map_or(0, |(id, _)| id), Ordering::Relaxed);
                None
            }
            // The page has no button down.
            DriveInput::Move { .. } if pressed.load(Ordering::Relaxed) != 0 => return Ok(true),
            DriveInput::Up { at, .. } => match pressed.load(Ordering::Relaxed) {
                0 => return Ok(false),
                // Outside the page, the service lets go of the button.
                owner if pick.is_some_and(|(id, _)| id == owner) => {
                    Some((*at, false)).filter(|([x, y], _)| *x >= 0.0 && *y >= 0.0)
                }
                // Its pick is over, and no other one gets it.
                _ => None,
            },
            DriveInput::Click { at, extend, .. } => Some((*at, *extend)),
            DriveInput::RightClick { .. } => None,
            _ => return Ok(false),
        };
        let up = matches!(input, DriveInput::Up { .. });
        if pick.is_none() && !up {
            return Ok(false);
        }
        if let (Some((id, context)), Some((at, extend))) = (pick, at) {
            let pick = json!({ "expression": pick_src(id, at, extend), "contextId": context });
            tokio::select! {
                picked = self.call(tab, "Runtime.evaluate", pick.clone()) => {
                    if let Err(e) = picked {
                        // The service counts these as a release.
                        if up
                            && matches!(e, EngineError::DialogOpened(_) | EngineError::PageCrashed)
                        {
                            pressed.store(0, Ordering::Relaxed);
                        }
                        return Err(e);
                    }
                }
                // Chromium holds the call back until the server answers. If
                // the page stays, the picker gets it then, and once.
                () = tab.revision.opened() => self.after_dialog(tab, "Runtime.evaluate", pick),
            }
        }
        // Not before: a release that failed, or that nobody waited for, comes
        // again, also at a hand back.
        if up {
            pressed.store(0, Ordering::Relaxed);
        }
        Ok(true)
    }

    /// Hides a running pick's highlight until the answer is dropped.
    pub(crate) async fn hide_highlight(&self, tab: &Tab) -> Result<Option<Undo>> {
        let Some((pick, context)) = lock(tab).as_ref().map(|p| (p.id, p.context)) else {
            return Ok(None);
        };
        let method = "Runtime.evaluate";
        let params =
            |visible| json!({ "expression": show_src(pick, visible), "contextId": context });
        let shown = Undo::new(&self.cdp, tab, method, params(true));
        match self.call(tab, method, params(false)).await {
            // The context disappearing means the highlight went with it.
            Err(EngineError::Engine(message)) if message.contains("Cannot find context") => {}
            result => drop(result?),
        }
        Ok(Some(shown))
    }

    /// A tab about to be unloaded ends its pick first, so the subscriber
    /// still gets a result: the page and its overlay go with it.
    pub(crate) async fn settle_pick_on_unload(&self, tab: &mut Tab, id: &TabId) {
        let Some(p) = tab
            .picking
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        p.task.abort();
        // Should the page stay (the unload can fail), it has no overlay.
        // Not waited out behind a dialog: the page cannot run it then.
        let cancel = self.cdp.call(
            Some(&tab.session),
            "Runtime.evaluate",
            json!({ "expression": cancel_src(p.id), "contextId": p.context }),
        );
        let _ = self
            .unless_dialog(tab, async { cancel.await.map_err(crate::engine) })
            .await;
        let open = tab.open.lock().unwrap_or_else(|e| e.into_inner());
        if *open {
            let kind = TabEventKind::PickCancelled;
            let _ = self.events.send(TabEvent {
                tab: id.clone(),
                kind,
            });
        }
    }
}

/// Whether `input` presses or releases a button, or moves with it down.
fn presses(input: &DriveInput) -> bool {
    matches!(
        input,
        DriveInput::Click { .. }
            | DriveInput::RightClick { .. }
            | DriveInput::Down { .. }
            | DriveInput::Move { pressed: true, .. }
            | DriveInput::Up { .. }
    )
}

fn pick_key(input: &DriveInput) -> Option<(&str, bool)> {
    let DriveInput::Key(chord) = input else {
        return None;
    };
    chord.picker_key()
}

fn lock(tab: &Tab) -> std::sync::MutexGuard<'_, Option<Picking>> {
    tab.picking.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits for the overlay's report, or for its world to go away (the page
/// navigated), and sends the tab's pick event.
async fn wait(
    mut events: broadcast::Receiver<Event>,
    cdp: Arc<Cdp>,
    (session, (pick, revision), context): (String, (u64, u64), i64),
    (id, tab): (TabId, Weak<Tab>),
    out: broadcast::Sender<TabEvent>,
) {
    let report = loop {
        match events.recv().await {
            Ok(ev) if ev.session.as_deref() == Some(&session) => {
                let p = &ev.params;
                let ours = p.get("executionContextId").and_then(Value::as_i64) == Some(context);
                match ev.method.as_str() {
                    "Runtime.bindingCalled" if ours && str_at(p, "/name") == Some(BINDING) => {
                        // Only this pick's: the world is shared by all.
                        let payload = str_at(p, "/payload").unwrap_or("");
                        if let Some(report) = payload.strip_prefix(&format!("{pick}:")) {
                            break parse(report);
                        }
                    }
                    "Runtime.executionContextDestroyed" if ours => break None,
                    "Runtime.executionContextsCleared" => break None,
                    _ => {}
                }
            }
            Ok(_) => {}
            // The report may be among the lost events: end the pick.
            Err(RecvError::Lagged(_)) => {
                let _ = cdp
                    .call(
                        Some(&session),
                        "Runtime.evaluate",
                        json!({ "expression": cancel_src(pick), "contextId": context }),
                    )
                    .await;
                break None;
            }
            Err(RecvError::Closed) => return,
        }
    };
    let Some(tab) = tab.upgrade() else { return };
    let kind = match report {
        Some(report) => picked(&cdp, &session, (pick, context), (&tab, revision), report).await,
        None => {
            let _ = cdp
                .call(
                    Some(&session),
                    "Runtime.evaluate",
                    json!({ "expression": forget_src(pick), "contextId": context }),
                )
                .await;
            None
        }
    };
    finish(
        &tab,
        id,
        pick,
        kind.unwrap_or(TabEventKind::PickCancelled),
        &out,
    );
}

/// Ends pick `pick` with `kind`, unless something else ended it before: a pick
/// has one result. The next one waits for the lock, so it cannot start before
/// this result is sent.
fn finish(
    tab: &Tab,
    id: TabId,
    pick: u64,
    kind: TabEventKind,
    out: &broadcast::Sender<TabEvent>,
) -> Option<Picking> {
    let mut slot = lock(tab);
    let ended = slot.take_if(|p| p.id == pick)?;
    // As the tab's watcher does: nothing follows the tab's close, which waits
    // for this lock.
    let open = tab.open.lock().unwrap_or_else(|e| e.into_inner());
    if *open {
        let _ = out.send(TabEvent { tab: id, kind });
    }
    Some(ended)
}

/// The picked element as a ref of the page it was picked on; `None` when
/// the page moved on meanwhile or the element is gone.
async fn picked(
    cdp: &Cdp,
    session: &str,
    (pick, context): (u64, i64),
    (tab, revision): (&Tab, u64),
    report: PickReport,
) -> Option<TabEventKind> {
    let PickReport {
        mut bounds,
        point,
        extend,
        in_row,
    } = report;
    // Bound to the document the pick started on, not to whatever the tab
    // shows when this runs: a commit can come first.
    if tab.revision.get() != revision {
        return None;
    }
    let node = async {
        let found = cdp
            .call(
                Some(session),
                "Runtime.evaluate",
                json!({ "expression": take_src(pick), "contextId": context, "objectGroup": GROUP }),
            )
            .await
            .ok()?;
        let object = found.pointer("/result/objectId")?.as_str()?.to_owned();
        let node = cdp
            .call(
                Some(session),
                "DOM.describeNode",
                json!({ "objectId": object }),
            )
            .await
            .ok()?;
        Some((object, node.pointer("/node/backendNodeId")?.as_i64()?))
    }
    .await;
    let node_id = node.as_ref().map(|(_, id)| *id);
    // What is at the click is what a person picked, also inside a closed
    // shadow root, which the overlay only sees as its host.
    let hit = match point.filter(|_| node.is_some()) {
        Some((x, y)) => cdp
            .call(
                Some(session),
                "DOM.getNodeForLocation",
                // As a click hits: elements with `pointer-events: none` are
                // looked through, as the overlay's own host is.
                json!({ "x": x.round() as i64, "y": y.round() as i64,
                    "includeUserAgentShadowDOM": false, "ignorePointerEventsNone": false }),
            )
            .await
            .ok()
            .and_then(|r| r.get("backendNodeId").and_then(Value::as_i64)),
        None => None,
    };
    // The overlay's element stays the pick unless the click's point is in
    // its own tree (a closed shadow root): the layout may have moved since
    // the click, and whatever is there now is not what was clicked.
    let hit = match (hit, &node) {
        (Some(hit), Some((object, _))) if inside(cdp, session, context, hit, object).await => {
            Some(hit)
        }
        _ => None,
    };
    if let Some(hit) = hit.filter(|h| Some(*h) != node_id) {
        let model = cdp
            .call(
                Some(session),
                "DOM.getBoxModel",
                json!({ "backendNodeId": hit }),
            )
            .await
            .ok();
        if let Some((l, t, r, b)) = model
            .as_ref()
            .and_then(|m| m.pointer("/model/border"))
            .and_then(crate::bounds)
        {
            bounds = Bounds {
                x: l,
                y: t,
                width: r - l,
                height: b - t,
            };
        }
    }
    // No element from the overlay's own document: it is gone.
    let node = node_id.map(|n| hit.unwrap_or(n));
    let anchor = match node {
        Some(node) => describe(cdp, session, context, node).await,
        None => None,
    };
    let _ = cdp
        .call(
            Some(session),
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": GROUP }),
        )
        .await;
    let mut refs = tab.refs.lock().await;
    // Under the refs lock, so a snapshot of a newer page cannot be reset
    // to this older one's table.
    if tab.revision.get() != revision {
        return None;
    }
    refs.enter(revision);
    let r#ref = refs.assign(node?);
    refs.picked.record(revision, r#ref.clone(), anchor.clone());
    Some(TabEventKind::Picked {
        r#ref,
        bounds,
        revision,
        anchor,
        extend,
        in_row,
    })
}

/// Node `node`'s DOM anchor ([`anchor_expression`]), when it has one.
async fn describe(cdp: &Cdp, session: &str, context: i64, node: i64) -> Option<String> {
    let resolved = cdp
        .call(
            Some(session),
            "DOM.resolveNode",
            json!({ "backendNodeId": node, "executionContextId": context, "objectGroup": GROUP }),
        )
        .await
        .ok()?;
    let object = resolved.pointer("/object/objectId")?.as_str()?;
    let described = cdp
        .call(
            Some(session),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object,
                "functionDeclaration": format!(
                    "function () {{ return ({})('describe', this); }}",
                    anchor_expression()
                ),
                "returnByValue": true,
            }),
        )
        .await
        .ok()?;
    described
        .pointer("/result/value")?
        .as_str()
        .filter(|a| a.len() <= MAX_ANCHOR)
        .map(str::to_owned)
}

/// Whether node `hit` is `object` or below it, shadow roots included.
async fn inside(cdp: &Cdp, session: &str, context: i64, hit: i64, object: &str) -> bool {
    let Ok(resolved) = cdp
        .call(
            Some(session),
            "DOM.resolveNode",
            json!({ "backendNodeId": hit, "executionContextId": context, "objectGroup": GROUP }),
        )
        .await
    else {
        return false;
    };
    let Some(hit_object) = resolved.pointer("/object/objectId").and_then(Value::as_str) else {
        return false;
    };
    cdp.call(
        Some(session),
        "Runtime.callFunctionOn",
        json!({
            "objectId": hit_object,
            // Through the prototype: a form answers `form.parentNode` with its
            // control of that name, and the walk would go round in it for ever.
            "functionDeclaration": "function (root) { \
                const { get } = Object.getOwnPropertyDescriptor(Node.prototype, 'parentNode'); \
                const up = (n) => get.call(n) ?? (n instanceof ShadowRoot ? n.host : null); \
                for (let n = this; n; n = up(n)) if (n === root) return true; \
                return false; }",
            "arguments": [{ "objectId": object }],
            "returnByValue": true,
        }),
    )
    .await
    .is_ok_and(|r| r.pointer("/result/value") == Some(&json!(true)))
}

/// The overlay's report: `Some` for a pick. The numbers are page-controlled
/// (an element's own geometry), so anything not finite becomes 0.
struct PickReport {
    bounds: Bounds,
    point: Option<(f64, f64)>,
    extend: bool,
    in_row: bool,
}

fn parse(payload: &str) -> Option<PickReport> {
    let v: Value = from_page_json(payload).ok()?;
    if str_at(&v, "/kind") != Some("pick") {
        return None;
    }
    let n = |k: &str| {
        v.get(k)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(0.0)
    };
    let at = |k: &str| v.get(k).and_then(Value::as_f64).filter(|n| n.is_finite());
    let bounds = Bounds {
        x: n("x"),
        y: n("y"),
        width: n("width"),
        height: n("height"),
    };
    Some(PickReport {
        bounds,
        point: at("cx").zip(at("cy")),
        extend: v.get("extend").and_then(Value::as_bool).unwrap_or_default(),
        in_row: v.get("in_row").and_then(Value::as_bool).unwrap_or_default(),
    })
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome};
    use clast_browser_engine::{Area, Context, Engine};
    use std::time::Duration;

    const PAGE: &str =
        "data:text/html,<title>t</title><button onclick=\"document.title='clicked'\">b</button>";

    async fn setup() -> (crate::Chromium, ChromiumContext, TabId) {
        setup_at(PAGE).await
    }

    async fn setup_at(page: &str) -> (crate::Chromium, ChromiumContext, TabId) {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = crate::Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let tab = context.open_tab(Some(page)).await.unwrap();
        (chromium, context, tab)
    }

    /// Runs `expression` in the page's own world and returns its value.
    async fn eval(context: &ChromiumContext, tab: &TabId, expression: &str) -> Value {
        let tab = context.tab(tab).await.unwrap();
        let reply = context
            .cdp
            .call(
                Some(&tab.session),
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true }),
            )
            .await
            .unwrap();
        reply
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null)
    }

    async fn input(context: &ChromiumContext, tab: &TabId, method: &str, params: Value) {
        let tab = context.tab(tab).await.unwrap();
        context
            .cdp
            .call(Some(&tab.session), method, params)
            .await
            .unwrap();
    }

    async fn next(events: &mut broadcast::Receiver<TabEvent>) -> TabEventKind {
        loop {
            let e = tokio::time::timeout(Duration::from_secs(30), events.recv())
                .await
                .expect("a pick event")
                .unwrap();
            if matches!(
                e.kind,
                TabEventKind::Picked { .. } | TabEventKind::PickCancelled
            ) {
                return e.kind;
            }
        }
    }

    /// Escape cancels, and neither that nor a pick leaves a node, an
    /// attribute or a console entry in the page; the page's own click
    /// handler never runs for the picking click, and its scripts can reach
    /// neither the binding nor the overlay.
    #[tokio::test]
    async fn the_overlay_leaves_no_trace_after_escape_or_a_pick() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        let before = eval(&context, &tab, "document.documentElement.outerHTML").await;
        let count = eval(&context, &tab, "document.getElementsByTagName('*').length").await;
        assert!(before.as_str().unwrap().contains("<button"));

        context.pick_start(&tab).await.unwrap();
        // Only the overlay's own world has the binding and the controller.
        let seen = eval(
            &context,
            &tab,
            "typeof clastPick + typeof __clastPicker + typeof clastTitle",
        )
        .await;
        assert_eq!(seen, "undefinedundefinedundefined");
        let moved = json!({ "type": "mouseMoved", "x": 20, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved.clone()).await;
        // The host is in the page's DOM while picking, nothing inside it.
        let during = eval(&context, &tab, "document.getElementsByTagName('*').length").await;
        assert_eq!(during.as_i64(), Some(count.as_i64().unwrap() + 1));
        // A script's own events are not a person's.
        eval(
            &context,
            &tab,
            "document.body.dispatchEvent(new MouseEvent('click', { bubbles: true }));
             document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));",
        )
        .await;
        for kind in ["keyDown", "keyUp"] {
            let key = json!({ "type": kind, "key": "Escape", "code": "Escape",
                "windowsVirtualKeyCode": 27 });
            input(&context, &tab, "Input.dispatchKeyEvent", key).await;
        }
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);
        let after = eval(&context, &tab, "document.documentElement.outerHTML").await;
        assert_eq!(after, before);

        context.pick_start(&tab).await.unwrap();
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        for kind in ["mousePressed", "mouseReleased"] {
            let click =
                json!({ "type": kind, "x": 20, "y": 18, "button": "left", "clickCount": 1 });
            input(&context, &tab, "Input.dispatchMouseEvent", click).await;
        }
        let TabEventKind::Picked { r#ref, bounds, .. } = next(&mut events).await else {
            panic!("the click did not pick");
        };
        assert!(bounds.width > 0.0 && bounds.height > 0.0);
        assert_eq!(eval(&context, &tab, "document.title").await, "t");
        assert_eq!(
            eval(&context, &tab, "typeof globalThis.__clastLastPicked").await,
            "undefined"
        );
        assert_eq!(
            eval(&context, &tab, "document.documentElement.outerHTML").await,
            before
        );
        let tab_state = context.tab(&tab).await.unwrap();
        let node = tab_state.refs.lock().await.resolve(&r#ref);
        assert!(node.is_ok(), "{ref}: {node:?}", ref = r#ref);

        let console = context.console(&tab).await.unwrap();
        assert!(console.entries.is_empty(), "{:?}", console.entries);
    }

    #[tokio::test]
    async fn a_capture_leaves_out_the_highlight_that_the_person_still_sees() {
        let (_chromium, context, tab) = setup().await;
        let found = context.locate(&tab, "button").await.unwrap().unwrap();
        let areas = [Area::Element(found.r#ref), Area::Viewport, Area::FullPage];
        let moved = json!({ "type": "mouseMoved", "x": 20, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        let shoot = async |area| context.screenshot(&tab, area).await.unwrap().png;
        let mut clean = Vec::new();
        for area in &areas {
            clean.push(shoot(area).await);
        }

        context.pick_start(&tab).await.unwrap();
        let moved = json!({ "type": "mouseMoved", "x": 21, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        let viewport = clean[1].clone();
        for (area, clean) in areas.iter().zip(&clean) {
            assert!(shoot(area).await == *clean, "{area:?}");
            let watched = context.watch_frame(&tab).await.unwrap().png;
            assert!(watched != viewport, "{area:?}: the highlight is back");
        }
        context.pick_cancel(&tab).await.unwrap();
        assert!(shoot(&Area::Viewport).await == viewport);

        // A pick waits for the capture under way, which would show it.
        let state = context.tab(&tab).await.unwrap();
        let capture = state.capture.lock().await;
        let mut start = std::pin::pin!(context.pick_start(&tab));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut start).await;
        assert!(early.is_err() && lock(&state).is_none());
        drop(capture);
        start.await.unwrap();
    }

    /// A form answers `form.parentNode` with its control of that name (#844).
    /// The layout can move after a click, so the walk may start in any form.
    #[tokio::test]
    async fn the_walk_up_from_a_click_leaves_a_form_with_a_control_named_parent_node() {
        let page = "data:text/html,<form><input type=hidden name=parentNode><b>hit</b></form>\
            <button>b</button>";
        let (_chromium, context, tab) = setup_at(page).await;
        let tab = context.tab(&tab).await.unwrap();
        let world = context.isolated_world(&tab).await.unwrap();
        let call = async |method: &str, params: Value| {
            context.cdp.call(Some(&tab.session), method, params).await
        };
        let object = async |selector: &str| {
            let expression = format!("document.querySelector('{selector}')");
            let params = json!({ "expression": expression, "contextId": world });
            let found = call("Runtime.evaluate", params).await.unwrap();
            found["result"]["objectId"].as_str().unwrap().to_owned()
        };
        let hit = json!({ "objectId": object("b").await });
        let hit = call("DOM.describeNode", hit).await.unwrap();
        let hit = hit["node"]["backendNodeId"].as_i64().unwrap();
        for (selector, below) in [("form", true), ("body", true), ("button", false)] {
            let object = object(selector).await;
            let walk = inside(&context.cdp, &tab.session, world, hit, &object);
            let found = tokio::time::timeout(Duration::from_secs(10), walk).await;
            assert_eq!(found, Ok(below), "{selector}");
        }
    }

    /// A page script removing the overlay's host ends the pick, instead of
    /// leaving clicks taken with nothing shown.
    #[tokio::test]
    async fn a_removed_host_cancels_the_pick() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        context.pick_start(&tab).await.unwrap();
        eval(
            &context,
            &tab,
            "document.documentElement.lastElementChild.remove()",
        )
        .await;
        let moved = json!({ "type": "mouseMoved", "x": 20, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);
        context.pick_start(&tab).await.unwrap();
    }

    /// A start whose caller gave up, at any point, ends running or rolled
    /// back: the tab is never left busy with no overlay or no listener.
    #[tokio::test]
    async fn a_start_dropped_midway_leaves_the_tab_usable() {
        let (_chromium, context, tab) = setup().await;
        for micros in [50, 200, 600, 2000] {
            let started =
                tokio::time::timeout(Duration::from_micros(micros), context.pick_start(&tab)).await;
            // Let the start finish on its own, then end whatever runs.
            tokio::time::sleep(Duration::from_millis(500)).await;
            context.pick_cancel(&tab).await.unwrap();
            let again = context.pick_start(&tab).await;
            assert!(again.is_ok(), "{micros}us ({started:?}): {again:?}");
            context.pick_cancel(&tab).await.unwrap();
        }
    }

    /// Ending a pick of another id, or one already over, touches nothing:
    /// the controller of a running pick is its own.
    #[tokio::test]
    async fn a_stale_cancel_does_not_end_a_newer_pick() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        context.pick_start(&tab).await.unwrap();
        let state = context.tab(&tab).await.unwrap();
        let (old, world) = {
            let p = lock(&state);
            let p = p.as_ref().unwrap();
            (p.id, p.context)
        };
        context.pick_cancel(&tab).await.unwrap();
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);

        context.pick_start(&tab).await.unwrap();
        // The first pick's cancel, late, in the same reused world.
        let late = json!({ "expression": cancel_src(old), "contextId": world });
        input(&context, &tab, "Runtime.evaluate", late).await;
        let moved = json!({ "type": "mouseMoved", "x": 20, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        for kind in ["mousePressed", "mouseReleased"] {
            let click =
                json!({ "type": kind, "x": 20, "y": 18, "button": "left", "clickCount": 1 });
            input(&context, &tab, "Input.dispatchMouseEvent", click).await;
        }
        assert!(matches!(
            next(&mut events).await,
            TabEventKind::Picked { .. }
        ));
    }

    /// #904: under a dialog the page cannot report the cancel. What it reports
    /// later is neither a second result nor the end of the next pick.
    #[tokio::test]
    async fn a_pick_cancelled_under_a_dialog_has_one_result() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        let mut results = async |within: u64| {
            let mut results = Vec::new();
            let all = async {
                loop {
                    results.push(next(&mut events).await);
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(within), all).await;
            results
        };
        context.pick_start(&tab).await.unwrap();
        eval(&context, &tab, "setTimeout(() => alert('late'), 50); 0").await;
        let opened = tokio::time::timeout(Duration::from_secs(10), async {
            while context.dialog(&tab).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        opened.await.expect("the page opens its dialog");
        context.pick_cancel(&tab).await.unwrap();
        assert_eq!(results(300).await, [TabEventKind::PickCancelled]);

        context.answer_dialog(&tab, true, None).await.unwrap();
        context.pick_start(&tab).await.unwrap();
        assert_eq!(results(500).await, []);
        let state = context.tab(&tab).await.unwrap();
        assert!(lock(&state).is_some(), "the next pick goes on");
    }

    #[tokio::test]
    async fn synthetic_pagehide_leaves_the_pick_active() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        context.pick_start(&tab).await.unwrap();
        let html = "document.documentElement.outerHTML";
        let during = eval(&context, &tab, html).await;
        eval(&context, &tab, "dispatchEvent(new Event('pagehide'))").await;
        assert_eq!(
            eval(&context, &tab, html).await,
            during,
            "synthetic pagehide removed the overlay"
        );
        assert!(matches!(
            context.pick_start(&tab).await,
            Err(EngineError::Busy(_))
        ));
        context.pick_cancel(&tab).await.unwrap();
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);
    }

    /// A trusted navigation ends the pick and leaves the history entry usable.
    #[tokio::test]
    async fn pagehide_removes_the_overlay_and_ends_the_pick() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        let before = eval(&context, &tab, "document.documentElement.outerHTML").await;
        context.pick_start(&tab).await.unwrap();
        context
            .navigate(&tab, "data:text/html,<title>other</title>")
            .await
            .unwrap();
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);
        context.back(&tab).await.unwrap();
        let after = eval(&context, &tab, "document.documentElement.outerHTML").await;
        assert_eq!(after, before);
        // No listener is left to take a click.
        let moved = json!({ "type": "mouseMoved", "x": 20, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        for kind in ["mousePressed", "mouseReleased"] {
            let click =
                json!({ "type": kind, "x": 20, "y": 18, "button": "left", "clickCount": 1 });
            input(&context, &tab, "Input.dispatchMouseEvent", click).await;
        }
        assert_eq!(eval(&context, &tab, "document.title").await, "clicked");
    }

    /// With a modal dialog open the highlight's host is in the top layer,
    /// above the dialog, and the pick still goes away without a trace.
    #[tokio::test]
    async fn the_host_is_in_the_top_layer_above_a_modal_dialog() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = crate::Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let page = "data:text/html,<dialog id=d><button>in</button></dialog><script>d.showModal()</script>";
        let tab = context.open_tab(Some(page)).await.unwrap();
        let mut events = context.events().unwrap();
        let before = eval(&context, &tab, "document.documentElement.outerHTML").await;

        context.pick_start(&tab).await.unwrap();
        let host = "document.documentElement.lastElementChild";
        let open = eval(&context, &tab, &format!("{host}.matches(':popover-open')")).await;
        assert_eq!(open, true, "the host is a shown popover");
        let at = eval(
            &context,
            &tab,
            "(() => { const r = document.querySelector('button').getBoundingClientRect(); \
             return [r.x + 2, r.y + 2]; })()",
        )
        .await;
        let (x, y) = (at[0].as_f64().unwrap(), at[1].as_f64().unwrap());
        input(
            &context,
            &tab,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        )
        .await;
        for kind in ["mousePressed", "mouseReleased"] {
            let click = json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 });
            input(&context, &tab, "Input.dispatchMouseEvent", click).await;
        }
        assert!(matches!(
            next(&mut events).await,
            TabEventKind::Picked { .. }
        ));
        let after = eval(&context, &tab, "document.documentElement.outerHTML").await;
        assert_eq!(after, before);
    }

    /// A keyboard click has no point: the pick names the focused element,
    /// not whatever is at the top-left corner.
    #[tokio::test]
    async fn enter_on_a_focused_button_picks_that_button() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        // A second button first, so (0, 0) is not the one focused.
        eval(
            &context,
            &tab,
            "document.body.prepend(document.createElement('input')); \
             document.querySelector('button').focus()",
        )
        .await;
        context.pick_start(&tab).await.unwrap();
        let key = |kind: &str| {
            json!({ "type": kind, "key": "Enter", "code": "Enter",
                "windowsVirtualKeyCode": 13, "text": "\r" })
        };
        input(&context, &tab, "Input.dispatchKeyEvent", key("keyDown")).await;
        input(&context, &tab, "Input.dispatchKeyEvent", key("keyUp")).await;
        let TabEventKind::Picked { r#ref, .. } = next(&mut events).await else {
            panic!("Enter did not pick");
        };
        let button = eval(
            &context,
            &tab,
            "document.querySelector('button').getBoundingClientRect().width",
        )
        .await
        .as_f64()
        .unwrap();
        assert!(button > 0.0);
        // The ref is the button's: its box is the button's, not the input's.
        assert_eq!(picked_node_name(&context, &tab, &r#ref).await, "BUTTON");
        assert_eq!(eval(&context, &tab, "document.title").await, "t");
    }

    async fn picked_node_name(context: &ChromiumContext, tab: &TabId, reference: &str) -> String {
        let state = context.tab(tab).await.unwrap();
        let node = state.refs.lock().await.resolve(reference).unwrap();
        let described = context
            .cdp
            .call(
                Some(&state.session),
                "DOM.describeNode",
                json!({ "backendNodeId": node.node }),
            )
            .await
            .unwrap();
        described["node"]["nodeName"].as_str().unwrap().to_owned()
    }

    async fn picker_key_event(
        context: &ChromiumContext,
        tab: &TabId,
        kind: &str,
        key: &str,
        key_code: u16,
        repeat: bool,
    ) {
        input(
            context,
            tab,
            "Input.dispatchKeyEvent",
            json!({
                "type": kind, "key": key, "code": key, "windowsVirtualKeyCode": key_code,
                "autoRepeat": repeat,
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn picker_key_events_stay_in_body_and_are_swallowed_through_release() {
        let (_chromium, context, tab) = setup().await;
        let mut events = context.events().unwrap();
        eval(
            &context,
            &tab,
            "window.heard = []; for (const type of ['keydown', 'keypress', 'keyup']) \
             document.addEventListener(type, e => heard.push(e.type + ':' + e.key), true);",
        )
        .await;
        for (sibling, code) in [("ArrowLeft", 37), ("ArrowRight", 39)] {
            context.pick_start(&tab).await.unwrap();
            for (key, code) in [("ArrowUp", 38), (sibling, code)] {
                picker_key_event(&context, &tab, "rawKeyDown", key, code, false).await;
                picker_key_event(&context, &tab, "keyUp", key, code, false).await;
            }
            picker_key_event(&context, &tab, "rawKeyDown", "Enter", 13, false).await;
            let TabEventKind::Picked { r#ref, .. } = next(&mut events).await else {
                panic!("Enter did not pick");
            };
            picker_key_event(&context, &tab, "rawKeyDown", "Enter", 13, true).await;
            picker_key_event(&context, &tab, "keyUp", "Enter", 13, false).await;
            assert_eq!(picked_node_name(&context, &tab, &r#ref).await, "BODY");
            assert_eq!(eval(&context, &tab, "heard").await, json!([]));
        }
        picker_key_event(&context, &tab, "rawKeyDown", "Enter", 13, false).await;
        picker_key_event(&context, &tab, "keyUp", "Enter", 13, false).await;
        assert_eq!(
            eval(&context, &tab, "heard").await,
            json!(["keydown:Enter", "keyup:Enter"])
        );
    }

    #[tokio::test]
    async fn picker_key_events_allow_ime_and_enter_picks_an_empty_document() {
        let (_chromium, context, tab) = setup_at("data:text/html,<title>Empty</title>").await;
        let mut events = context.events().unwrap();
        eval(
            &context,
            &tab,
            "document.body.appendChild(document.createElement('input')).focus(); \
             window.heard = []; for (const type of ['keydown', 'keyup']) \
             document.addEventListener(type, e => heard.push([e.keyCode, e.isComposing]), true);",
        )
        .await;
        context.pick_start(&tab).await.unwrap();
        input(
            &context,
            &tab,
            "Input.imeSetComposition",
            json!({ "text": "かな", "selectionStart": 2, "selectionEnd": 2 }),
        )
        .await;
        picker_key_event(&context, &tab, "rawKeyDown", "Enter", 13, false).await;
        assert_eq!(eval(&context, &tab, "heard[0]").await, json!([13, true]));
        assert!(context.picking(&tab).await.unwrap());
        picker_key_event(&context, &tab, "keyUp", "Enter", 13, false).await;
        eval(
            &context,
            &tab,
            "document.querySelector('input').remove(); heard.length = 0",
        )
        .await;
        picker_key_event(&context, &tab, "rawKeyDown", "Enter", 229, false).await;
        picker_key_event(&context, &tab, "keyUp", "Enter", 229, false).await;
        assert_eq!(
            eval(&context, &tab, "heard").await,
            json!([[229, false], [229, false]])
        );
        assert!(context.picking(&tab).await.unwrap());
        picker_key_event(&context, &tab, "rawKeyDown", "Enter", 13, false).await;
        picker_key_event(&context, &tab, "keyUp", "Enter", 13, false).await;
        let TabEventKind::Picked { r#ref, .. } = next(&mut events).await else {
            panic!("Enter did not pick");
        };
        assert_eq!(picked_node_name(&context, &tab, &r#ref).await, "HTML");
        assert_eq!(
            eval(&context, &tab, "heard").await,
            json!([[229, false], [229, false]])
        );
    }

    #[tokio::test]
    async fn a_pick_reports_a_button_row_but_not_a_column_or_an_only_child() {
        let (_chromium, context, tab) = setup_at("data:text/html,<main></main>").await;
        let mut events = context.events().unwrap();
        for (neighbour, direction, expected) in [
            ("<button>Archive</button>", "row", true),
            ("<button>Archive</button>", "column", false),
            // Closer than the button, and over the pick: it hides no row.
            (
                "<label style=\"position:absolute;top:0;pointer-events:none\">Near</label>\
                 <button>Archive</button>",
                "row",
                true,
            ),
            ("", "row", false),
        ] {
            eval(
                &context,
                &tab,
                &format!(
                    "document.body.innerHTML = '<main style=\"display:flex;flex-direction:{direction};align-items:start;gap:12px\">\
                     <span><button>Save</button></span>{neighbour}</main>'"
                ),
            )
            .await;
            let save = context.locate(&tab, "span button").await.unwrap().unwrap();
            let at = eval(
                &context,
                &tab,
                "(() => { const r = document.querySelector('button').getBoundingClientRect(); \
                 return [r.x + r.width / 2, r.y + r.height / 2] })()",
            )
            .await;
            context.pick_start(&tab).await.unwrap();
            context
                .drive(
                    &tab,
                    &DriveInput::Click {
                        at: serde_json::from_value(at).unwrap(),
                        count: 1,
                        extend: false,
                    },
                )
                .await
                .unwrap();
            let event = next(&mut events).await;
            assert!(
                matches!(&event, TabEventKind::Picked { r#ref, in_row, .. }
                    if *r#ref == save.r#ref && *in_row == expected),
                "{direction}, neighbour {neighbour:?}: {event:?}"
            );
        }
    }

    #[tokio::test]
    async fn shift_picks_and_arrow_navigation_leave_the_page_untouched() {
        let (_chromium, context, tab) = setup_at(
            "data:text/html,<main><section><button id=a>One</button><button id=b>Two</button></section><section><button id=c>Three</button></section></main>",
        ).await;
        let mut events = context.events().unwrap();
        let one = context.locate(&tab, "button#a").await.unwrap().unwrap();
        let two = context.locate(&tab, "button#b").await.unwrap().unwrap();
        eval(&context, &tab,
            "window.heard = []; for (const type of ['click', 'keydown', 'keypress', 'keyup']) \
             addEventListener(type, e => heard.push(e.type), true); document.querySelector('#c').focus();"
        ).await;
        context.pick_start(&tab).await.unwrap();
        let at = eval(
            &context,
            &tab,
            "(() => { const r = document.querySelector('#a').getBoundingClientRect(); \
             return [r.x + r.width / 2, r.y + r.height / 2] })()",
        )
        .await;
        let at = serde_json::from_value(at).unwrap();
        context
            .drive(
                &tab,
                &DriveInput::Click {
                    at,
                    count: 1,
                    extend: true,
                },
            )
            .await
            .unwrap();
        assert!(matches!(next(&mut events).await,
            TabEventKind::Picked { r#ref, extend: true, .. } if r#ref == one.r#ref));

        context.pick_start(&tab).await.unwrap();
        // The new pick starts at One even though the page still focuses Three.
        for key in ["ArrowUp", "ArrowDown", "ArrowRight", "Shift+Enter"] {
            context
                .drive(&tab, &DriveInput::Key(key.parse().unwrap()))
                .await
                .unwrap();
        }
        assert!(matches!(next(&mut events).await,
            TabEventKind::Picked { r#ref, extend: true, .. } if r#ref == two.r#ref));

        eval(&context, &tab, "document.querySelector('#b').remove(); 0").await;
        let focused_parent = context
            .locate(&tab, "section + section")
            .await
            .unwrap()
            .unwrap();
        context.pick_start(&tab).await.unwrap();
        for key in ["ArrowUp", "Enter"] {
            context
                .drive(&tab, &DriveInput::Key(key.parse().unwrap()))
                .await
                .unwrap();
        }
        assert!(matches!(next(&mut events).await,
            TabEventKind::Picked { r#ref, .. } if r#ref == focused_parent.r#ref));
        assert_eq!(eval(&context, &tab, "heard").await, json!([]));
    }

    /// The layout shifting between the click and the hit test does not
    /// change what was picked: the clicked button stays the pick although
    /// the point now lands on the page behind it.
    #[tokio::test]
    async fn the_clicked_element_stays_picked_when_the_layout_shifts() {
        // A listener the page registered first runs before the overlay's,
        // and hides the button the click is about to pick.
        let page = "data:text/html,<button id=b>b</button><script>\
            addEventListener('click', () => b.style.display = 'none', true)</script>";
        let (_chromium, context, tab) = setup_at(page).await;
        let mut events = context.events().unwrap();
        context.pick_start(&tab).await.unwrap();
        let moved = json!({ "type": "mouseMoved", "x": 20, "y": 18 });
        input(&context, &tab, "Input.dispatchMouseEvent", moved).await;
        for kind in ["mousePressed", "mouseReleased"] {
            let click =
                json!({ "type": kind, "x": 20, "y": 18, "button": "left", "clickCount": 1 });
            input(&context, &tab, "Input.dispatchMouseEvent", click).await;
        }
        let TabEventKind::Picked { r#ref, .. } = next(&mut events).await else {
            panic!("the click did not pick");
        };
        let state = context.tab(&tab).await.unwrap();
        let node = state.refs.lock().await.resolve(&r#ref).unwrap();
        let described = context
            .cdp
            .call(
                Some(&state.session),
                "DOM.describeNode",
                json!({ "backendNodeId": node.node }),
            )
            .await
            .unwrap();
        assert_eq!(described.pointer("/node/nodeName"), Some(&json!("BUTTON")));
    }

    /// A person's click while a pick runs picks what is there, and neither
    /// the page nor a page in one of its frames hears of a press (#981, #751).
    #[tokio::test]
    async fn no_page_sees_the_click_that_picks() {
        let page = "data:text/html,<style>* { margin: 0 } body > * { position: absolute; left: 0;\
            width: 200px; height: 40px; border: 0 }</style>\
            <script>heard = []; for (const type of ['pointerdown', 'mousedown', 'pointerup',\
            'mouseup', 'click', 'auxclick', 'contextmenu'])\
            addEventListener(type, (e) => heard.push(type), true);\
            addEventListener('message', (e) => heard.push(e.data));</script>\
            <button id=off disabled style='top: 0'>off</button>\
            <iframe id=same style='top: 50px' srcdoc=\"<style>* { margin: 0 }</style>\
            <button style='width: 200px; height: 40px'\
            onmousedown='parent.heard.push(1)'>in</button>\"></iframe>\
            <iframe id=other style='top: 100px' src=\"data:text/html,<body\
            onmousedown='parent.postMessage(2, `*`)'>in\"></iframe>\
            <video id=film controls style='top: 150px'></video>\
            <button id=on style='top: 200px'>on</button>";
        let (_chromium, context, tab) = setup_at(page).await;
        let mut events = context.events().unwrap();
        let state = context.tab(&tab).await.unwrap();
        for (id, y) in [
            ("off", 20.0),
            ("same", 70.0),
            ("other", 120.0),
            ("film", 170.0),
            ("on", 220.0),
        ] {
            let at = [20.0, y];
            let click = vec![DriveInput::Click {
                at,
                count: 1,
                extend: false,
            }];
            let press = vec![
                DriveInput::Down { at, count: 1 },
                DriveInput::Up { at, count: 1 },
            ];
            for inputs in [click, press] {
                context.pick_start(&tab).await.unwrap();
                let menu = DriveInput::RightClick { at };
                for input in std::iter::once(&menu).chain(&inputs) {
                    context.drive(&tab, input).await.unwrap();
                }
                let TabEventKind::Picked { r#ref, .. } = next(&mut events).await else {
                    panic!("the click on {id} did not pick");
                };
                let node = state.refs.lock().await.resolve(&r#ref).unwrap().node;
                let params = json!({ "backendNodeId": node });
                let described = context
                    .cdp
                    .call(Some(&state.session), "DOM.describeNode", params)
                    .await
                    .unwrap();
                let attributes = described.pointer("/node/attributes").unwrap();
                assert_eq!(attributes[1], id, "{described}");
            }
        }
        assert_eq!(eval(&context, &tab, "heard").await, json!([]));
        // The page has its clicks again.
        let at = [20.0, 70.0];
        let click = DriveInput::Click {
            at,
            count: 1,
            extend: false,
        };
        context.drive(&tab, &click).await.unwrap();
        assert_eq!(eval(&context, &tab, "heard").await, json!([1]));
    }

    /// Serves a page that notes what it hears, and `/held`, whose empty answer
    /// comes once `release` is told.
    async fn stays(release: Arc<tokio::sync::Notify>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let release = release.clone();
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    let read = stream.read(&mut request).await.unwrap_or(0);
                    let body = "<style>* { margin: 0 } body > * { display: block; width: 200px;\
                        height: 40px }</style><button>on</button><form><input name=shadowRoot\
                        hidden></form><script>heard = []; for (const type of ['mousedown',\
                        'mouseup', 'click']) addEventListener(type, () => heard.push(type), true)\
                        </script>";
                    let answer = if request[..read].starts_with(b"GET /held ") {
                        release.notified().await;
                        "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".to_owned()
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let _ = stream.write_all(answer.as_bytes()).await;
                });
            }
        });
        base
    }

    /// A press belongs to the pick it was made for: not to the page, not to
    /// the next pick, and not to the page while another one is on its way.
    #[tokio::test]
    async fn a_press_stays_with_its_pick() {
        let release = Arc::new(tokio::sync::Notify::new());
        let base = stays(release.clone()).await;
        let (_chromium, context, tab) = setup_at(&base).await;
        let mut events = context.events().unwrap();
        let at = [20.0, 20.0];
        let down = DriveInput::Down { at, count: 1 };
        let up = DriveInput::Up { at, count: 1 };
        let click = DriveInput::Click {
            at,
            count: 1,
            extend: false,
        };
        context.pick_start(&tab).await.unwrap();
        context.drive(&tab, &down).await.unwrap();
        context.pick_cancel(&tab).await.unwrap();
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);
        context.pick_start(&tab).await.unwrap();
        context.drive(&tab, &up).await.unwrap();
        assert!(context.picking(&tab).await.unwrap(), "no pick gets it");

        // The page stays, as the server has no other for it.
        context.drive(&tab, &down).await.unwrap();
        let held = DriveInput::Navigate(format!("{base}/held"));
        context.drive(&tab, &held).await.unwrap();
        let state = context.tab(&tab).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !state.revision.opening() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the page is being replaced");
        context.drive(&tab, &up).await.unwrap();
        release.notify_one();
        let picked = next(&mut events).await;
        assert!(matches!(picked, TabEventKind::Picked { .. }), "{picked:?}");
        assert!(!state.revision.opening(), "the page stays");
        assert_eq!(eval(&context, &tab, "heard").await, json!([]));

        // A dialog refuses the release, which then comes again.
        context.pick_start(&tab).await.unwrap();
        context.drive(&tab, &down).await.unwrap();
        let alert = json!({ "expression": "setTimeout(() => alert('Hello'))" });
        input(&context, &tab, "Runtime.evaluate", alert).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while context.dialog(&tab).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a dialog");
        let refused = context.drive(&tab, &up).await;
        let refused = refused.expect_err("the page is behind a dialog");
        assert!(matches!(refused, EngineError::DialogOpen(_)), "{refused}");
        context.answer_dialog(&tab, true, None).await.unwrap();
        context.pick_cancel(&tab).await.unwrap();
        assert_eq!(next(&mut events).await, TabEventKind::PickCancelled);
        assert!(
            !crate::unused_but(&state.0, Duration::ZERO, 1),
            "a press is down"
        );
        let out = DriveInput::Up {
            at: [-1.0, -1.0],
            count: 0,
        };
        context.drive(&tab, &out).await.unwrap();
        assert!(crate::unused_but(&state.0, Duration::ZERO, 1));
        assert_eq!(eval(&context, &tab, "heard").await, json!([]));

        // So does one that the caller gave up on, as the page was busy.
        context.pick_start(&tab).await.unwrap();
        context.drive(&tab, &down).await.unwrap();
        let busy = "setTimeout(() => { const end = Date.now() + 500; while (Date.now() < end); })";
        input(
            &context,
            &tab,
            "Runtime.evaluate",
            json!({ "expression": busy }),
        )
        .await;
        let up = tokio::time::timeout(Duration::from_millis(50), context.drive(&tab, &up));
        assert!(up.await.is_err(), "the page is busy");
        context.drive(&tab, &out).await.unwrap();
        let picked = next(&mut events).await;
        assert!(matches!(picked, TabEventKind::Picked { .. }), "{picked:?}");
        assert_eq!(eval(&context, &tab, "heard").await, json!([]));

        // A form whose control hides its shadow root is picked like another.
        context.pick_start(&tab).await.unwrap();
        let at = [20.0, 60.0];
        let form = DriveInput::Click {
            at,
            count: 1,
            extend: false,
        };
        context.drive(&tab, &form).await.unwrap();
        let picked = next(&mut events).await;
        assert!(matches!(picked, TabEventKind::Picked { .. }), "{picked:?}");
        context.drive(&tab, &click).await.unwrap();
        let heard = json!(["mousedown", "mouseup", "click"]);
        assert_eq!(eval(&context, &tab, "heard").await, heard);
    }

    /// The highlight follows the pointer onto a frame, whose page alone gets
    /// the pointer's moves.
    #[tokio::test]
    async fn the_highlight_reaches_a_frame() {
        let page = "data:text/html,<style>* { margin: 0 }</style><h1>head</h1>\
            <iframe style='width: 200px; height: 90px; border: 0; display: block'></iframe>";
        let (_chromium, context, tab) = setup_at(page).await;
        context.pick_start(&tab).await.unwrap();
        for y in [10.0, 80.0] {
            let at = [20.0, y];
            let moved = DriveInput::Move { at, pressed: false };
            context.drive(&tab, &moved).await.unwrap();
        }
        let state = context.tab(&tab).await.unwrap();
        let whole = json!({ "depth": -1, "pierce": true });
        let document = context
            .cdp
            .call(Some(&state.session), "DOM.getDocument", whole)
            .await
            .unwrap();
        let framed = "width: 200px !important; height: 90px !important";
        assert!(document.to_string().contains(framed), "{document}");
    }
}
