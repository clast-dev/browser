use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use clast_browser_engine::{EngineError, PageScriptValue, Result, StartCheck};
use serde_json::{Value, json};
use tokio::sync::{broadcast::error::RecvError, oneshot};
use tokio::time::Instant;

use crate::{InUse, Shared, cdp, evidence::cut};

const MAX_JSON_UNITS: usize = 16 << 10;
const MAX_EXCEPTION_BYTES: usize = 2 << 10;
const NO_DETAIL: &str = "[exception detail unavailable]";
const TOO_LARGE: &str =
    "result or thrown value is too large; the limit is 16384 UTF-16 code units of JSON";
const BAD_RESULT: &str = "result is not JSON-serializable";
const PROBE_TIME: Duration = Duration::from_millis(100);
const CLEANUP_TIME: Duration = Duration::from_secs(1);
const CRASH_TIME: Duration = Duration::from_secs(5);
pub(super) const SOURCE_URL: &str = "clast-internal://run-page-script";

pub(super) async fn run(
    engine: Arc<Shared>,
    tab: InUse,
    source: String,
    timeout: Duration,
    check: StartCheck,
    mut reply: oneshot::Sender<Result<(String, PageScriptValue)>>,
) {
    let _turn = tokio::select! {
        () = reply.closed() => return,
        turn = tab.page_script.lock() => turn,
    };
    let deadline = Instant::now() + timeout;
    if tab.revision.opening() {
        let parsed = tokio::select! {
            () = reply.closed() => return,
            parsed = tokio::time::timeout_at(deadline, next_document(&engine, &tab)) => parsed,
        };
        if parsed.is_err() {
            let _ = reply.send(Err(EngineError::Timeout(
                "page script; the page is still loading another document".into(),
            )));
            return;
        }
    }
    let timeout = deadline.saturating_duration_since(Instant::now());
    let revision = tab.revision.get();
    let mut events = engine.cdp.subscribe();
    let committed = async {
        while tab.revision.get() == revision {
            if matches!(events.recv().await, Err(RecvError::Closed)) {
                std::future::pending::<()>().await;
            }
        }
    };
    let evaluate = async {
        let (url, _) = engine.target_info(&tab.target).await?;
        if tab.revision.get() != revision || tab.revision.opening() {
            return Err(navigated());
        }
        check.run()?;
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
    let crashed = stop_busy_renderer(&engine, &tab, revision).await;
    if let Some(result) = result {
        let _ = reply.send(if crashed { Err(unstoppable()) } else { result });
    }
}

/// Waits for the document the tab is loading, and until it is parsed.
/// Chromium holds back every command to the page before that document shows.
async fn next_document(engine: &Shared, tab: &InUse) {
    const PARSED: &str = "document.readyState === 'loading' && new Promise((done) => \
         document.addEventListener('DOMContentLoaded', () => done(), { once: true }))";
    tab.revision.settled().await;
    let session = Some(tab.session.as_str());
    let wait = internal_eval(PARSED.to_owned(), true, false);
    // A document that goes away meanwhile is for the evaluation to report.
    let _ = engine.cdp.call(session, "Runtime.evaluate", wait).await;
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
    } else if error.detached || error.message == "Execution context was destroyed." {
        navigated()
    } else {
        script_error("could not run")
    }
}

/// Ends a script that keeps the page's renderer busy. True if only a crash of
/// that renderer could: the tab then has no page until it loads one.
async fn stop_busy_renderer(engine: &Shared, tab: &InUse, revision: u64) -> bool {
    let cdp = &engine.cdp;
    let session = Some(tab.session.as_str());
    let here = || {
        tab.revision.get() == revision
            // No answer is no sign of a busy page while another one loads.
            && !tab.revision.opening()
            && tab.revision.dialog().borrow().is_none()
    };
    // A pending promise alone leaves the renderer able to answer this probe.
    let busy = async |within| {
        let probe = json!({
            "expression": "0",
            "silent": true,
            "allowUnsafeEvalBlockedByCSP": false,
        });
        here()
            && cdp
                .call_within(session, "Runtime.evaluate", probe, within)
                .await
                .is_err_and(|error| error.timed_out)
            && here()
    };
    // Terminating an idle isolate can interrupt its next evaluation.
    if !busy(PROBE_TIME).await {
        return false;
    }
    let _ = cdp
        .call_within(
            session,
            "Runtime.terminateExecution",
            json!({}),
            CLEANUP_TIME,
        )
        .await;
    // Chromium ignores a termination while it formats a thrown error, which
    // can run a getter of that error that never returns.
    if !busy(CLEANUP_TIME).await {
        return false;
    }
    // The crash has no reply. Chromium drops a load that starts before it is
    // over, so wait for its event.
    let mut events = cdp.subscribe();
    cdp.send_and_forget(session, "Page.crash", json!({}));
    let crashed = async {
        loop {
            match events.recv().await {
                Ok(event)
                    if event.method == "Inspector.targetCrashed"
                        && event.session.as_deref() == session =>
                {
                    break;
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => std::future::pending().await,
            }
        }
    };
    tokio::time::timeout(CRASH_TIME, crashed).await.is_ok()
}

fn timed_out() -> EngineError {
    EngineError::Timeout("page script".into())
}

fn unstoppable() -> EngineError {
    EngineError::Timeout(
        "page script; the page could not be stopped, so it and any page sharing its process, \
         such as a popup, was closed; navigate to load it again"
            .into(),
    )
}

fn navigated() -> EngineError {
    EngineError::Interrupted("page navigated during script".into())
}

fn script_error(reason: &str) -> EngineError {
    EngineError::Engine(format!("page script {reason}"))
}
