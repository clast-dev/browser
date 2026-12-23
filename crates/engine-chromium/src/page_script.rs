use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{EngineError, PageScriptValue, Result, StartCheck};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{InUse, Shared};

const MAX_JSON_UNITS: usize = 16 << 10;
const PROBE_TIME: Duration = Duration::from_millis(100);
const CLEANUP_TIME: Duration = Duration::from_secs(1);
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
    let revision = tab.revision.get();
    let mut events = engine.cdp.subscribe();
    let committed = async {
        while tab.revision.get() == revision {
            if matches!(
                events.recv().await,
                Err(tokio::sync::broadcast::error::RecvError::Closed)
            ) {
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
    if tab.revision.get() == revision && tab.revision.dialog().borrow().is_none() {
        stop_busy_renderer(&engine, &tab, revision).await;
    }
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
    let source = serde_json::to_string(source).expect("a string serializes");
    let source_url = serde_json::to_string(SOURCE_URL).expect("a string serializes");
    let wrapper = include_str!("page_script.js");
    let command = json!({
        "expression": format!("({wrapper})({source}, {MAX_JSON_UNITS}, {source_url})\n//# sourceURL={SOURCE_URL}"),
        "awaitPromise": true,
        "returnByValue": true,
        "silent": true,
        // CDP normally disables eval restrictions while it runs, including
        // for the page's own synchronous callbacks.
        "allowUnsafeEvalBlockedByCSP": false,
        // Chromium can report this fallback as "Internal error". Let the
        // wall deadline classify it first.
        "timeout": (timeout + Duration::from_millis(500)).as_millis() as u64,
    });
    let reply = engine
        .cdp
        .call_within(Some(session), "Runtime.evaluate", command, timeout)
        .await
        .map_err(|error| {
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
        })?;
    let output = reply.pointer("/result/value").and_then(Value::as_str);
    match output {
        Some("undefined") => Ok(PageScriptValue::Undefined),
        Some("policy") => Err(script_error(
            "blocked by the page's script policy (CSP or Trusted Types)",
        )),
        Some("invalid") => Err(script_error("result is not JSON-serializable")),
        Some("large") => Err(script_error("result is too large")),
        Some(value) if value.starts_with('!') => Ok(PageScriptValue::Threw(value[1..].to_owned())),
        Some(value) if value.starts_with('?') => {
            Ok(PageScriptValue::Rejected(value[1..].to_owned()))
        }
        Some(value) if value.starts_with('=') => clast_browser_engine::from_page_json(&value[1..])
            .map(PageScriptValue::Returned)
            .map_err(|_| script_error("result is not JSON-serializable")),
        _ => Err(script_error("could not return a result")),
    }
}

async fn stop_busy_renderer(engine: &Shared, tab: &InUse, revision: u64) {
    // Terminating an idle isolate can interrupt its next evaluation. A
    // pending promise alone leaves the renderer able to answer this probe.
    let cdp = &engine.cdp;
    let session = Some(tab.session.as_str());
    let probe = json!({"expression": "0", "silent": true});
    if cdp
        .call_within(session, "Runtime.evaluate", probe, PROBE_TIME)
        .await
        .is_err_and(|error| error.timed_out)
        && tab.revision.get() == revision
        && tab.revision.dialog().borrow().is_none()
    {
        let _ = cdp
            .call_within(
                session,
                "Runtime.terminateExecution",
                json!({}),
                CLEANUP_TIME,
            )
            .await;
    }
}

fn timed_out() -> EngineError {
    EngineError::Timeout("page script".into())
}

fn navigated() -> EngineError {
    EngineError::Interrupted("page navigated during script".into())
}

fn script_error(reason: &str) -> EngineError {
    EngineError::Engine(format!("page script {reason}"))
}
