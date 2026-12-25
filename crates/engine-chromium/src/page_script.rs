use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use clast_browser_engine::{EngineError, PageScriptValue, Result, StartCheck, TabId};
use serde_json::{Value, json};
use tokio::sync::{OwnedMutexGuard, broadcast::error::RecvError, oneshot};
use tokio::time::Instant;

use crate::{InUse, Shared, Slot, Tab, cdp, evidence::cut, site_data};

const MAX_JSON_UNITS: usize = 16 << 10;
const MAX_EXCEPTION_BYTES: usize = 2 << 10;
const NO_DETAIL: &str = "[exception detail unavailable]";
const TOO_LARGE: &str =
    "result or thrown value is too large; the limit is 16384 UTF-16 code units of JSON";
const BAD_RESULT: &str = "result is not JSON-serializable";
const PROBE_TIME: Duration = Duration::from_millis(100);
/// The least time the page gets to say that its script ended.
const ANSWER_TIME: Duration = Duration::from_millis(500);
const CLEANUP_TIME: Duration = Duration::from_secs(3);
const DISCARD_TIME: Duration = Duration::from_secs(5);
/// How long Chromium gets to report the crash of a stuck page.
const CRASH_TIME: Duration = Duration::from_millis(500);
/// How often a stuck page that something holds is tried again.
const RETRY_DISCARD: Duration = Duration::from_millis(250);
pub(super) const SOURCE_URL: &str = "clast-internal://run-page-script";

/// The tab, once no other page script or its cleanup uses it.
pub(super) async fn turn(engine: &Arc<Shared>, id: &TabId) -> Result<(InUse, OwnedMutexGuard<()>)> {
    loop {
        // Awaited without the tab: a reference to it would keep a stuck page
        // from being unloaded.
        let turn = engine.tab(id).await?.page_script.clone();
        let held = turn.clone().lock_owned().await;
        let tab = engine.tab(id).await?;
        // Another one after an unload.
        if Arc::ptr_eq(&tab.page_script, &turn) {
            return Ok((tab, held));
        }
    }
}

/// Marks that a page script was sent, until dropped: before the turn goes on.
struct Sent(Arc<AtomicBool>);

impl Drop for Sent {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Runs with the tab's [`turn`] held until it returns.
pub(super) async fn run(
    engine: Arc<Shared>,
    id: TabId,
    tab: InUse,
    source: String,
    timeout: Duration,
    check: StartCheck,
    mut reply: oneshot::Sender<Result<(String, PageScriptValue)>>,
) {
    let revision = tab.revision.get();
    let left_stuck = stuck(&tab).clone();
    if let Some(page) = left_stuck.filter(|page| page.revision == revision) {
        // An unload that something else held up, such as a recording.
        let target = tab.target.clone();
        drop(tab);
        let end = discard(&engine, &id, &target, &page).await;
        let _ = reply.send(Err(unstoppable(end)));
        return;
    }
    if tab.revision.opening() {
        let _ = reply.send(Err(EngineError::Busy(
            "the tab is loading another document; run the script once it shows".into(),
        )));
        return;
    }
    let mut events = engine.cdp.subscribe();
    let committed = async {
        while tab.revision.get() == revision {
            if matches!(events.recv().await, Err(RecvError::Closed)) {
                std::future::pending::<()>().await;
            }
        }
    };
    let page = OnceLock::new();
    let sent = Sent(tab.page_script_sent.clone());
    let evaluate = async {
        let (url, _) = engine.target_info(&tab.target).await?;
        let _ = page.set(url.clone());
        if tab.revision.get() != revision || tab.revision.opening() {
            return Err(navigated());
        }
        // Behind a busy page the script would wait in the renderer, where a
        // takeover cannot take it back.
        engine
            .cdp
            .call_within(Some(&tab.session), "Runtime.evaluate", probe(), timeout)
            .await
            .map_err(call_error)?;
        check.run()?;
        sent.0.store(true, Ordering::Relaxed);
        let value = evaluate(&engine, &tab.session, &source, timeout).await?;
        Ok((url, value))
    };
    let stopped = tab.revision.opened();
    let result = tokio::select! {
        biased;
        () = reply.closed() => None,
        () = stopped => Some(Err(navigated())),
        () = committed => Some(Err(navigated())),
        () = tokio::time::sleep(timeout) => Some(Err(timed_out())),
        done = engine.unless_dialog(&tab, evaluate) => {
            let done = if revision != tab.revision.get() || tab.revision.opening() {
                Err(navigated())
            } else {
                done
            };
            if !matches!(done, Err(EngineError::Timeout(_))) {
                let _ = reply.send(done);
                return;
            }
            Some(done)
        }
    };
    // Nothing to stop: what keeps the page busy can be its own work.
    if !sent.0.load(Ordering::Relaxed) {
        if let Some(result) = result {
            let _ = reply.send(result.map_err(|error| match error {
                EngineError::Timeout(_) => never_ran(),
                error => error,
            }));
        }
        return;
    }
    let freed = free_renderer(&engine, &tab, revision, CLEANUP_TIME, || true).await;
    let result = if freed {
        result
    } else {
        let target = tab.target.clone();
        let page = StuckPage {
            revision,
            url: page.into_inner().unwrap_or_else(|| "about:blank".into()),
        };
        *stuck(&tab) = Some(page.clone());
        end_renderer(&engine, &tab, &page).await;
        drop(tab);
        let end = discard(&engine, &id, &target, &page).await;
        if matches!(end, Discard::Held) {
            tokio::spawn(discard_later(Arc::downgrade(&engine), id, target, page));
        }
        result.map(|result| match end {
            Discard::Moved => result,
            end => Err(unstoppable(end)),
        })
    };
    if let Some(result) = result {
        let _ = reply.send(result);
    }
}

async fn evaluate(
    engine: &Shared,
    session: &str,
    source: &str,
    timeout: Duration,
) -> Result<PageScriptValue> {
    static NEXT_GROUP: AtomicU64 = AtomicU64::new(0);
    let number = NEXT_GROUP.fetch_add(1, Ordering::Relaxed);
    let group = ObjectGroup {
        cdp: &engine.cdp,
        session,
        name: format!("clast-page-script-{number}"),
        slot: None,
    };
    let command = json!({
        "expression": format!("{source}\n//# sourceURL={SOURCE_URL}"),
        "replMode": true,
        "silent": true,
        // CDP normally disables eval restrictions while it runs, including
        // for the page's own synchronous callbacks.
        "allowUnsafeEvalBlockedByCSP": false,
        // Chromium can report this fallback as "Internal error". Let the
        // wall deadline classify it first.
        "timeout": (timeout + Duration::from_millis(500)).as_millis() as u64,
    });
    let reply = group.request("Runtime.evaluate", command, timeout).await?;
    let thrown = reply.get("exceptionDetails").is_some();
    let remote = if thrown {
        &reply["exceptionDetails"]["exception"]
    } else {
        &reply["result"]
    };
    let Some(object) = remote["objectId"].as_str() else {
        return primitive(remote, thrown);
    };
    serialize_object(group, object, thrown, timeout).await
}

async fn serialize_object(
    mut group: ObjectGroup<'_>,
    object: &str,
    thrown: bool,
    timeout: Duration,
) -> Result<PageScriptValue> {
    // callFunctionOn always allows string compilation during its call. Use it
    // only to assign into a CDP-session-specific lexical binding. Run any
    // page code (thenables, getters, toJSON) in a CSP-respecting evaluation.
    let slot = format!("__clastPageScript{}", group.session);
    group
        .call(
            "Runtime.evaluate",
            internal_eval(format!("let {slot} = void 0"), false, true),
            timeout,
        )
        .await?;
    group.slot = Some(slot.clone());
    group
        .call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object,
                "functionDeclaration": format!(
                    "function () {{ \"use strict\"; {slot} = this; }}\n//# sourceURL={SOURCE_URL}\n"
                ),
                "silent": true,
            }),
            timeout,
        )
        .await?;
    let serializer = include_str!("page_script.js");
    let reply = group
        .call(
            "Runtime.evaluate",
            internal_eval(
                format!(
                    "((value) => {{ {slot} = void 0; return ({serializer})(value, {MAX_JSON_UNITS}, {thrown}); }})({slot})"
                ),
                true,
                false,
            ),
            timeout,
        )
        .await?;
    group.slot = None;
    let output = reply.pointer("/result/value").and_then(Value::as_str);
    match output {
        Some("undefined") => Ok(PageScriptValue::Undefined),
        Some("invalid") => Err(script_error(BAD_RESULT)),
        Some("large") => Err(script_error(TOO_LARGE)),
        Some(value) if value.starts_with('!') => Ok(PageScriptValue::Threw(value[1..].to_owned())),
        Some(value) if value.starts_with('?') => {
            Ok(PageScriptValue::Rejected(value[1..].to_owned()))
        }
        Some(value) if value.starts_with('=') => clast_browser_engine::from_page_json(&value[1..])
            .map(PageScriptValue::Returned)
            .map_err(|_| script_error(BAD_RESULT)),
        _ => Err(script_error("could not return a result")),
    }
}

fn primitive(remote: &Value, thrown: bool) -> Result<PageScriptValue> {
    let value = remote.get("value");
    if let Some(text) = value.and_then(Value::as_str) {
        // CDP sends primitive strings by value even without returnByValue.
        check_size(text)?;
    }
    let kind = remote["type"].as_str();
    let special = remote["unserializableValue"].as_str();
    if thrown {
        let detail = match (value, kind, special) {
            (Some(Value::String(text)), _, _) => Cow::Borrowed(text.as_str()),
            (Some(value), _, _) => Cow::Owned(value.to_string()),
            (_, Some("undefined"), _) => "undefined".into(),
            (_, Some("number"), Some("-0")) => "0".into(),
            (_, Some("bigint"), Some(value)) => value.trim_end_matches('n').into(),
            (_, _, Some(value)) => value.into(),
            _ => NO_DETAIL.into(),
        };
        return Ok(PageScriptValue::Threw(
            cut(&detail, MAX_EXCEPTION_BYTES).to_owned(),
        ));
    }
    match (value, kind, special) {
        (Some(value), _, _) => {
            if value.is_string() {
                check_size(&value.to_string())?;
            }
            Ok(PageScriptValue::Returned(value.clone()))
        }
        (_, Some("undefined"), _) => Ok(PageScriptValue::Undefined),
        (_, Some("number"), Some("-0")) => Ok(PageScriptValue::Returned(json!(0))),
        (_, Some("number"), Some("NaN" | "Infinity" | "-Infinity")) => {
            Ok(PageScriptValue::Returned(Value::Null))
        }
        _ => Err(script_error(BAD_RESULT)),
    }
}

fn check_size(text: &str) -> Result<()> {
    if text.encode_utf16().take(MAX_JSON_UNITS + 1).count() > MAX_JSON_UNITS {
        return Err(script_error(TOO_LARGE));
    }
    Ok(())
}

struct ObjectGroup<'a> {
    cdp: &'a Arc<cdp::Cdp>,
    session: &'a str,
    name: String,
    slot: Option<String>,
}

impl ObjectGroup<'_> {
    async fn request(&self, method: &str, mut params: Value, timeout: Duration) -> Result<Value> {
        params["objectGroup"] = json!(self.name);
        let late_cdp = Arc::downgrade(self.cdp);
        let late_session = self.session.to_owned();
        let late_group = self.name.clone();
        self.cdp
            .call_creating_within(
                Some(self.session),
                method,
                params,
                Box::new(move |_| {
                    // Awaited code can finish after the first group release.
                    if let Some(cdp) = late_cdp.upgrade() {
                        release(&cdp, &late_session, &late_group);
                    }
                }),
                timeout,
            )
            .await
            .map_err(call_error)
    }

    async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let reply = self.request(method, params, timeout).await?;
        if reply.get("exceptionDetails").is_some() {
            return Err(script_error("could not return a result"));
        }
        Ok(reply)
    }
}

impl Drop for ObjectGroup<'_> {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            let mut clear = internal_eval(
                format!("if (typeof {slot} !== 'undefined') {slot} = void 0"),
                false,
                false,
            );
            clear["objectGroup"] = json!(self.name);
            self.cdp
                .send_and_forget(Some(self.session), "Runtime.evaluate", clear);
        }
        release(self.cdp, self.session, &self.name);
    }
}

fn internal_eval(expression: String, await_promise: bool, repl: bool) -> Value {
    json!({
        "expression": format!("{expression}\n//# sourceURL={SOURCE_URL}"),
        "awaitPromise": await_promise,
        "returnByValue": true,
        "silent": true,
        "replMode": repl,
        "allowUnsafeEvalBlockedByCSP": false,
    })
}

fn release(cdp: &cdp::Cdp, session: &str, group: &str) {
    cdp.send_and_forget(
        Some(session),
        "Runtime.releaseObjectGroup",
        json!({"objectGroup": group}),
    );
}

fn call_error(error: cdp::CdpError) -> EngineError {
    // CDP errors and exception details can contain the evaluated source.
    if error.timed_out {
        timed_out()
    } else if error.exited {
        EngineError::Crashed("browser exited during page script".into())
    } else if error.crashed {
        EngineError::PageCrashed
    } else if error.stuck {
        EngineError::Timeout(error.message)
    } else if error.detached || error.message == "Execution context was destroyed." {
        navigated()
    } else {
        script_error("could not run")
    }
}

/// Ends a script that keeps the page's renderer busy, and waits until nothing
/// sent before is left to run. False if the page stays stuck, or once `may`
/// no longer allows it.
pub(super) async fn free_renderer(
    engine: &Shared,
    tab: &Tab,
    revision: u64,
    within: Duration,
    may: impl Fn() -> bool,
) -> bool {
    let cdp = &engine.cdp;
    let session = Some(tab.session.as_str());
    let deadline = Instant::now() + within;
    let mut asked = false;
    // A page that commits another document or shows a dialog is not stuck, and
    // nothing runs in one that crashed.
    let over = || {
        tab.revision.get() != revision
            || tab.revision.dialog().borrow().is_some()
            || cdp.crashed(&tab.session)
    };
    loop {
        if over() {
            return true;
        }
        // A pending promise alone leaves the renderer able to answer. While
        // another document loads, Chromium holds this probe back.
        let loading = tab.revision.opening();
        if !loading
            && cdp
                .call_within(session, "Runtime.evaluate", probe(), PROBE_TIME)
                .await
                .is_ok()
        {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        // Asked once in any case: with a page in an endless loop, this process
        // can get no time to run for longer than `within`.
        if (asked && left.is_zero()) || !may() {
            return false;
        }
        asked = true;
        // The command would end a script of the document that came meanwhile.
        if over() {
            return true;
        }
        // Chromium passes this on also during a load, and answers once it
        // has ended the code that runs. It never does while it formats a
        // thrown error whose getter does not return.
        let ended = cdp
            .call_within(
                session,
                "Runtime.terminateExecution",
                json!({}),
                left.max(ANSWER_TIME),
            )
            .await;
        if loading && ended.is_ok() {
            return true;
        }
        // Refused while a document commits.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether the page's renderer takes a call `within` that time.
pub(super) async fn answers(engine: &Shared, tab: &Tab, within: Duration) -> bool {
    let session = Some(tab.session.as_str());
    let asked = engine
        .cdp
        .call_within(session, "Runtime.evaluate", probe(), within);
    !asked.await.is_err_and(|e| e.timed_out)
}

/// Crashes the renderer of the page `stuck`, which a popup or opener can share.
async fn end_renderer(engine: &Shared, tab: &Tab, stuck: &StuckPage) {
    let crash = |tab: &Tab| {
        engine
            .cdp
            .send_and_forget(Some(&tab.session), "Page.crash", json!({}));
    };
    let same = || tab.revision.get() == stuck.revision;
    crash(tab);
    if crash_reported(engine, tab).await {
        return;
    }
    // Chromium holds the command back once the page's next document waits for
    // the renderer (#687). A page that shares it still takes the command.
    for (beside, shown) in engine.sharing_renderer(tab, &stuck.url).await {
        if !answers(engine, &beside, CRASH_TIME).await && same() && beside.revision.get() == shown {
            crash(&beside);
            if crash_reported(engine, tab).await {
                return;
            }
            // Its crash can be reported late.
            let same = || beside.revision.get() == shown;
            engine.cdp.hold_stuck(&beside.session, same);
        }
    }
    engine.cdp.hold_stuck(&tab.session, same);
}

async fn crash_reported(engine: &Shared, tab: &Tab) -> bool {
    let deadline = Instant::now() + CRASH_TIME;
    while !engine.cdp.crashed(&tab.session) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

impl Shared {
    /// The other loaded tabs whose page has `url`'s origin and can reach, or
    /// be reached by, `tab`'s page as its popup or opener: Chromium keeps such
    /// pages in one renderer. A popup loaded again after an unload cannot, and
    /// has its own. With the revision each had before it was looked at.
    async fn sharing_renderer(&self, tab: &Tab, url: &str) -> Vec<(InUse, u64)> {
        let registry = self.tabs.lock().await;
        let live = registry.values().filter_map(|slot| match slot {
            Slot::Live(other) => Some((other.clone(), other.revision.get())),
            Slot::Unloaded(_) => None,
        });
        let mut live: Vec<_> = live.collect();
        drop(registry);
        let pages = json!({"filter":[{"type":"page"}]});
        let (Some(origin), Ok(targets)) = (
            site_data::origin(url),
            self.cdp.call(None, "Target.getTargets", pages).await,
        ) else {
            return Vec::new();
        };
        let targets = targets["targetInfos"].as_array().map_or(&[][..], |t| t);
        let linked = || {
            targets
                .iter()
                .filter(|t| t["canAccessOpener"] == true)
                .filter_map(|t| Some([t["targetId"].as_str()?, t["openerId"].as_str()?]))
        };
        let mut family = HashSet::from([tab.target.as_str()]);
        loop {
            let known = family.len();
            for pair in linked() {
                if pair.iter().any(|t| family.contains(t)) {
                    family.extend(pair);
                }
            }
            if family.len() == known {
                break;
            }
        }
        family.remove(tab.target.as_str());
        let same_origin = |t: &&Value| {
            let shown = t["url"].as_str().and_then(site_data::origin);
            shown.as_ref() == Some(&origin)
        };
        let shares: HashSet<_> = targets
            .iter()
            .filter(same_origin)
            .filter_map(|t| t["targetId"].as_str())
            .filter(|t| family.contains(t))
            .collect();
        // The others are not in use: that would put off their unload.
        live.retain(|(other, _)| shares.contains(other.target.as_str()));
        live.into_iter()
            .map(|(other, shown)| (InUse(other), shown))
            .collect()
    }
}

/// A page that a script left stuck.
#[derive(Clone)]
pub(super) struct StuckPage {
    pub(super) revision: u64,
    /// Where the script ran.
    pub(super) url: String,
}

enum Discard {
    Unloaded,
    /// The tab closed or shows another document.
    Moved,
    /// Something else uses the tab.
    Held,
}

/// Unloads a tab whose page is `stuck`: its next use loads it again. Another
/// call can hold the tab for a moment.
async fn discard(engine: &Arc<Shared>, id: &TabId, target: &str, stuck: &StuckPage) -> Discard {
    let deadline = Instant::now() + DISCARD_TIME;
    loop {
        match try_discard(engine, id, target, stuck).await {
            Discard::Held if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            end => return end,
        }
    }
}

async fn try_discard(engine: &Arc<Shared>, id: &TabId, target: &str, stuck: &StuckPage) -> Discard {
    let shows = matches!(engine.tabs.lock().await.get(&id.0), Some(Slot::Live(tab))
        if tab.target == target && tab.revision.get() == stuck.revision);
    if !shows {
        return Discard::Moved;
    }
    let unload = engine.unload(&id.0, target, Duration::ZERO, false, Some(stuck));
    match unload.await {
        Some(true) => Discard::Unloaded,
        _ => Discard::Held,
    }
}

/// [`discard`] once what holds the tab ends.
async fn discard_later(engine: Weak<Shared>, id: TabId, target: String, stuck: StuckPage) {
    loop {
        tokio::time::sleep(RETRY_DISCARD).await;
        // Not kept while it waits: the context can go away.
        let Some(engine) = engine.upgrade() else {
            return;
        };
        let end = try_discard(&engine, &id, &target, &stuck).await;
        if !matches!(end, Discard::Held) {
            return;
        }
    }
}

/// The page that a page script left stuck.
fn stuck(tab: &InUse) -> std::sync::MutexGuard<'_, Option<StuckPage>> {
    tab.page_script_stuck
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn probe() -> Value {
    json!({
        "expression": "0",
        "silent": true,
        "allowUnsafeEvalBlockedByCSP": false,
    })
}

fn timed_out() -> EngineError {
    EngineError::Timeout("page script".into())
}

fn never_ran() -> EngineError {
    EngineError::Timeout(
        "page script; the page was busy and the script did not run: try again, or navigate or \
         close the tab if it stays busy"
            .into(),
    )
}

fn unstoppable(end: Discard) -> EngineError {
    EngineError::Timeout(
        match end {
            Discard::Held => {
                "page script; the page could not be stopped, and a recording, trace, live view \
                 or other call keeps it from being unloaded: end that and the next command \
                 loads the page again, or close the tab"
            }
            Discard::Unloaded | Discard::Moved => {
                "page script; the page could not be stopped and was unloaded, so its state is \
                 lost and the next command loads it again"
            }
        }
        .into(),
    )
}

fn navigated() -> EngineError {
    EngineError::Interrupted("page navigated during script".into())
}

fn script_error(reason: &str) -> EngineError {
    EngineError::Engine(format!("page script {reason}"))
}
