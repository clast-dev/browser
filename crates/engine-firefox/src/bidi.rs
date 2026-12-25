//! A WebDriver BiDi session over Firefox's WebSocket: one command at a
//! time per caller, answered by id, and events handed to one callback in
//! the order Firefox sent them. An event that precedes a command's answer
//! is handled before that answer is delivered.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{EngineError, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

pub(crate) type OnEvent = Box<dyn Fn(&str, &Value) + Send + Sync>;

type Pending = Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>;

pub(crate) struct Bidi {
    out: mpsc::UnboundedSender<Message>,
    pending: Arc<Pending>,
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

        let pending: Arc<Pending> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let (reader_pending, reader_closed) = (pending.clone(), closed.clone());
        tokio::spawn(async move {
            while let Some(Ok(message)) = source.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                dispatch(&value, &reader_pending, &on_event);
            }
            reader_closed.store(true, Ordering::SeqCst);
            // Every caller still waiting learns the browser is gone.
            reader_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        });

        Ok(Self {
            out,
            pending,
            next: AtomicU64::new(1),
            closed,
        })
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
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
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, reply);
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
        let mut pending = self.0.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.remove(&self.1);
    }
}

fn dispatch(value: &Value, pending: &Pending, on_event: &OnEvent) {
    match value["type"].as_str() {
        Some("event") => {
            if let Some(method) = value["method"].as_str() {
                on_event(method, &value["params"]);
            }
        }
        Some(kind @ ("success" | "error")) => {
            let Some(id) = value["id"].as_u64() else {
                return;
            };
            let reply = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(reply) = reply {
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

fn gone() -> EngineError {
    EngineError::Crashed("the Firefox connection closed".into())
}

pub(crate) fn engine(message: impl Into<String>) -> EngineError {
    EngineError::Engine(message.into())
}
