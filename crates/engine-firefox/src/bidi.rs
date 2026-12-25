//! A WebDriver BiDi session over Firefox's WebSocket: one command at a
//! time per caller, answered by id, and events handed to one callback in
//! the order Firefox sent them. An event that precedes a command's answer
//! is handled before that answer is delivered.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use clast_browser_engine::{EngineError, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

pub(crate) type OnEvent = Box<dyn Fn(&str, &Value) + Send + Sync>;

/// The address Firefox gives a tab whose page's process ended.
pub(crate) const CRASHED: &str = "about:tabcrashed";

#[derive(Default)]
struct State {
    pending: HashMap<u64, Waiting>,
    /// The browsing contexts whose page crashed and that loaded none since.
    crashed: HashSet<String>,
}

/// A command without its answer.
struct Waiting {
    context: Option<String>,
    reply: oneshot::Sender<Result<Value>>,
}

pub(crate) struct Bidi {
    out: mpsc::UnboundedSender<Message>,
    state: Arc<Mutex<State>>,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
}

impl Bidi {
    /// Opens a session on the BiDi server at `ws` (`ws://host:port`).
    pub(crate) async fn connect(ws: &str, on_event: OnEvent) -> Result<Self> {
        let address = ws
            .strip_prefix("ws://")
            .ok_or_else(|| engine(format!("unexpected BiDi address {ws}")))?;
        let stream = TcpStream::connect(address)
            .await
            .map_err(|e| engine(format!("connect to Firefox: {e}")))?;
        // No size limit: one over it would end the reader and so the engine.
        // A page's huge console message or a tall screenshot arrives whole.
        let config = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let (socket, _) = tokio_tungstenite::client_async_with_config(
            format!("{ws}/session"),
            stream,
            Some(config),
        )
        .await
        .map_err(|e| engine(format!("WebSocket handshake with Firefox: {e}")))?;
        let (mut sink, mut source) = socket.split();

        let (out, mut outgoing) = mpsc::unbounded_channel::<Message>();
        tokio::spawn(async move {
            while let Some(message) = outgoing.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        });

        let state: Arc<Mutex<State>> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let (reader_state, reader_closed) = (state.clone(), closed.clone());
        tokio::spawn(async move {
            while let Some(Ok(message)) = source.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                dispatch(&value, &reader_state, &on_event);
            }
            reader_closed.store(true, Ordering::SeqCst);
            // Every caller still waiting learns the browser is gone.
            lock(&reader_state).pending.clear();
        });

        Ok(Self {
            out,
            state,
            next: AtomicU64::new(1),
            closed,
        })
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Whether the page of `context` crashed and it has loaded none since.
    pub(crate) fn crashed(&self, context: &str) -> bool {
        lock(&self.state).crashed.contains(context)
    }

    /// [`Self::crashed`], within a moment.
    pub(crate) async fn tells_of_crash(&self, context: &str) -> bool {
        let told = async {
            while !self.crashed(context) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let within = Duration::from_millis(250);
        tokio::time::timeout(within, told).await.is_ok()
    }

    /// Sends `method`, whose result nobody needs. Works in a drop, also outside
    /// a runtime.
    pub(crate) fn tell(&self, method: &str, params: Value) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let command = json!({ "id": id, "method": method, "params": params });
        let _ = self.out.send(Message::text(command.to_string()));
    }

    /// Sends `method` and waits up to `timeout` for its result.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let context = params["context"]
            .as_str()
            .or_else(|| params["target"]["context"].as_str())
            .map(str::to_owned);
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        let waiting = Waiting {
            context: context.clone(),
            reply,
        };
        lock(&self.state).pending.insert(id, waiting);
        let _asked = Asked(self, id);
        if self.closed() {
            return Err(gone());
        }
        let command = json!({ "id": id, "method": method, "params": params });
        if self.out.send(Message::text(command.to_string())).is_err() {
            return Err(gone());
        }
        match tokio::time::timeout(timeout, answer).await {
            // The tab closed after the caller looked it up. The id is the
            // browsing context's; the context names it for its caller.
            Ok(Ok(Err(EngineError::Engine(m)))) if m.starts_with("no such frame") => {
                Err(EngineError::UnknownTab(context.unwrap_or_default()))
            }
            // The page Firefox shows for a crashed one is closed to clients.
            Ok(Ok(Err(EngineError::Engine(m))))
                if m.starts_with("unsupported operation")
                    && context.is_some_and(|context| self.crashed(&context)) =>
            {
                Err(EngineError::PageCrashed)
            }
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(gone()),
            Err(_) => Err(EngineError::Timeout(format!(
                "{method} took over {timeout:?}"
            ))),
        }
    }
}

/// Forgets a command once nobody waits for its answer, also when the caller
/// stopped waiting on its own.
struct Asked<'a>(&'a Bidi, u64);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).pending.remove(&self.1);
    }
}

fn dispatch(value: &Value, state: &Mutex<State>, on_event: &OnEvent) {
    match value["type"].as_str() {
        Some("event") => {
            if let Some(method) = value["method"].as_str() {
                note_crash(&mut lock(state), method, &value["params"]);
                on_event(method, &value["params"]);
            }
        }
        Some(kind @ ("success" | "error")) => {
            let Some(id) = value["id"].as_u64() else {
                return;
            };
            let waiting = lock(state).pending.remove(&id);
            if let Some(Waiting { reply, .. }) = waiting {
                let result = if kind == "success" {
                    Ok(value["result"].clone())
                } else {
                    // An error answer's code and message; callers that
                    // know better (navigate) map it to their own error.
                    let code = value["error"].as_str().unwrap_or("unknown error");
                    let message = value["message"].as_str().unwrap_or_default();
                    Err(engine(format!("{code}: {message}")))
                };
                let _ = reply.send(result);
            }
        }
        _ => {}
    }
}

/// Keeps track of the crashed pages. Firefox never answers a command that was
/// under way in one, so those end here.
fn note_crash(state: &mut State, method: &str, params: &Value) {
    let Some(context) = params["context"].as_str() else {
        return;
    };
    let url = params["url"].as_str().unwrap_or_default();
    match method {
        "browsingContext.navigationCommitted" if url.starts_with(CRASHED) => {
            state.crashed.insert(context.to_owned());
            let within = |waiting: &Waiting| waiting.context.as_deref() == Some(context);
            for (_, waiting) in state.pending.extract_if(|_, waiting| within(waiting)) {
                let _ = waiting.reply.send(Err(EngineError::PageCrashed));
            }
        }
        "browsingContext.navigationCommitted" | "browsingContext.contextDestroyed" => {
            state.crashed.remove(context);
        }
        _ => {}
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn gone() -> EngineError {
    EngineError::Crashed("the Firefox connection closed".into())
}

pub(crate) fn engine(message: impl Into<String>) -> EngineError {
    EngineError::Engine(message.into())
}
