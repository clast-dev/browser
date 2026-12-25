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

/// The commands Firefox answers also when the page crashes under them.
const ANSWERED_AT_A_CRASH: [&str; 4] = [
    "browsingContext.close",
    "browsingContext.navigate",
    "browsingContext.reload",
    "browsingContext.traverseHistory",
];

#[derive(Default)]
struct State {
    pending: HashMap<u64, Waiting>,
    /// The browsing contexts whose page crashed and that loaded none since.
    crashed: HashSet<String>,
    /// Those that show one of Firefox's own pages, which refuse most commands.
    firefoxs_own: HashSet<String>,
    /// The browsing contexts that are or were tabs. Any other is a frame's.
    tabs: HashSet<String>,
    /// The frames, also those gone since their tab's last document: a command
    /// under way can still name them.
    frames: HashMap<String, Frame>,
}

struct Frame {
    tab: String,
    gone: bool,
}

impl State {
    /// The tab of `context`, a frame's or its own.
    fn top<'a>(&'a self, context: &'a str) -> &'a str {
        self.frames.get(context).map_or(context, |frame| &frame.tab)
    }

    /// Whether the page `context` belongs to crashed, and the tab has loaded
    /// none since.
    fn crashed(&self, context: &str) -> bool {
        self.crashed.contains(self.top(context))
    }
}

/// A command without its answer.
struct Waiting {
    /// Whose crash ends it.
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
        lock(&self.state).crashed(context)
    }

    /// [`Self::crashed`], within a moment.
    pub(crate) async fn tells_of_crash(&self, context: &str) -> bool {
        let told = async {
            while !self.crashed(context) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let within = Duration::from_millis(500);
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
        let ends_with_page = !ANSWERED_AT_A_CRASH.contains(&method);
        let waiting = Waiting {
            context: context.clone().filter(|_| ends_with_page),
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
        let answer = tokio::time::timeout(timeout, answer).await;
        if let (Ok(Ok(Err(EngineError::Engine(m)))), Some(context)) = (&answer, &context) {
            // The frames of the page before are gone with it.
            let frame_went = m.starts_with("no such frame") && self.crashed(context);
            // Firefox has many answers for a page that crashed, also in the
            // moment before it tells of the crash. A load can fail on its own.
            let refused = !loads_nowhere(m)
                && (m.starts_with("unsupported operation")
                    || m.starts_with("unknown error") && ends_with_page
                    || m.contains("tabcrashed"));
            let may_tell = refused && !lock(&self.state).firefoxs_own.contains(context);
            if frame_went || (may_tell && self.tells_of_crash(context).await) {
                return Err(EngineError::PageCrashed);
            }
        }
        match answer {
            // The tab closed after the caller looked it up. The id is the
            // browsing context's; the context names it for its caller. A frame
            // can go while its tab stays.
            Ok(Ok(Err(EngineError::Engine(m)))) if m.starts_with("no such frame") => {
                let context = context.unwrap_or_default();
                match lock(&self.state).tabs.contains(&context) {
                    true => Err(EngineError::UnknownTab(context)),
                    false => Err(EngineError::Engine(m)),
                }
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

/// Keeps track of the crashed pages. Firefox never answers most commands that
/// were under way in one, so those end here.
fn note_crash(state: &mut State, method: &str, params: &Value) {
    let Some(context) = params["context"].as_str() else {
        return;
    };
    let url = params["url"].as_str().unwrap_or_default();
    match method {
        "browsingContext.contextCreated" => {
            if let Some(parent) = params["parent"].as_str() {
                let tab = state.top(parent).to_owned();
                let frame = Frame { tab, gone: false };
                state.frames.insert(context.to_owned(), frame);
            } else {
                state.tabs.insert(context.to_owned());
            }
        }
        "browsingContext.navigationCommitted" if url.starts_with(CRASHED) => {
            state.crashed.insert(context.to_owned());
            state.firefoxs_own.remove(context);
            let mut pending = std::mem::take(&mut state.pending);
            let within = |waiting: &Waiting| {
                let asked = waiting.context.as_deref();
                asked.is_some_and(|asked| state.top(asked) == context)
            };
            for (_, waiting) in pending.extract_if(|_, waiting| within(waiting)) {
                let _ = waiting.reply.send(Err(EngineError::PageCrashed));
            }
            state.pending = pending;
        }
        "browsingContext.navigationCommitted" => {
            state.crashed.remove(context);
            match url.starts_with("about:") && !url.starts_with("about:blank") {
                true => state.firefoxs_own.insert(context.to_owned()),
                false => state.firefoxs_own.remove(context),
            };
            // A frame of the new document can be told of before it.
            let stays = |frame: &Frame| frame.tab != context || !frame.gone;
            state.frames.retain(|_, frame| stays(frame));
        }
        "browsingContext.contextDestroyed" => {
            if let Some(frame) = state.frames.get_mut(context) {
                frame.gone = true;
            } else {
                state.crashed.remove(context);
                state.firefoxs_own.remove(context);
                state.frames.retain(|_, frame| frame.tab != context);
            }
        }
        _ => {}
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `answer` refuses an address that Firefox loads in no tab, whatever it
/// shows. One that would inherit the rights of the page before is refused only
/// after a crash, as Firefox shows a page of its own then.
fn loads_nowhere(answer: &str) -> bool {
    let inherits = |url: &str| url.starts_with("data:") || url.starts_with("javascript:");
    answer
        .strip_prefix("unsupported operation: Navigation to \"")
        .is_some_and(|url| !inherits(url))
}

fn gone() -> EngineError {
    EngineError::Crashed("the Firefox connection closed".into())
}

pub(crate) fn engine(message: impl Into<String>) -> EngineError {
    EngineError::Engine(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that names a frame its page has left behind fails; one that
    /// names a tab says that the tab is gone.
    #[tokio::test]
    async fn a_missing_frame_is_no_missing_tab() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let event = |method: &str, params: Value| {
                let event = json!({ "type": "event", "method": method, "params": params });
                Message::text(event.to_string())
            };
            let created = "browsingContext.contextCreated";
            for (method, params) in [
                (created, json!({ "context": "tab", "parent": null })),
                (created, json!({ "context": "frame", "parent": "tab" })),
                (
                    "browsingContext.contextDestroyed",
                    json!({ "context": "frame", "parent": "tab" }),
                ),
                (
                    "browsingContext.navigationCommitted",
                    json!({ "context": "tab", "url": "http://a.test/" }),
                ),
            ] {
                socket.send(event(method, params)).await.unwrap();
            }
            while let Some(Ok(Message::Text(command))) = socket.next().await {
                let command: Value = serde_json::from_str(&command).unwrap();
                let answer =
                    json!({ "type": "error", "id": command["id"], "error": "no such frame" });
                socket
                    .send(Message::text(answer.to_string()))
                    .await
                    .unwrap();
            }
        });
        let bidi = Bidi::connect(&ws, Box::new(|_, _| {})).await.unwrap();
        let ask = |context| {
            let params = json!({ "context": context });
            bidi.call("browsingContext.activate", params, Duration::from_secs(5))
        };
        let frame = ask("frame").await.unwrap_err();
        assert!(matches!(frame, EngineError::Engine(_)), "{frame}");
        let tab = ask("tab").await.unwrap_err();
        assert!(
            matches!(tab, EngineError::UnknownTab(ref id) if id == "tab"),
            "{tab}"
        );
    }

    #[test]
    fn a_crash_ends_the_commands_of_the_tab_and_its_frames() {
        let state = Mutex::new(State::default());
        let event = |method: &str, params: Value| {
            let event = json!({ "type": "event", "method": method, "params": params });
            dispatch(
                &event,
                &state,
                &(Box::new(|_: &str, _: &Value| {}) as OnEvent),
            );
        };
        let created = |context, parent| json!({ "context": context, "parent": parent });
        event("browsingContext.contextCreated", created("frame", "tab"));
        event("browsingContext.contextCreated", created("inner", "frame"));
        let mut answers = Vec::new();
        for (id, context) in ["tab", "frame", "inner", "other"].into_iter().enumerate() {
            let (reply, answer) = oneshot::channel();
            let context = Some(context.to_owned());
            let waiting = Waiting { context, reply };
            lock(&state).pending.insert(id as u64, waiting);
            answers.push(answer);
        }
        // Firefox takes the frames away before it tells of the crash.
        let commit = |url| json!({ "context": "tab", "url": url });
        event("browsingContext.contextDestroyed", created("frame", "tab"));
        let method = "browsingContext.navigationCommitted";
        event(
            method,
            commit("about:tabcrashed?e=tabcrashed&u=http%3A//a.test/"),
        );
        for answer in &mut answers[..3] {
            let ended = answer.try_recv().unwrap();
            assert!(matches!(ended, Err(EngineError::PageCrashed)), "{ended:?}");
        }
        assert!(
            answers[3].try_recv().is_err(),
            "another tab's command goes on"
        );
        assert!(lock(&state).crashed("inner") && !lock(&state).crashed("other"));
        // A frame of the next document, told of before it.
        event("browsingContext.contextCreated", created("next", "tab"));
        event(method, commit("http://a.test/"));
        assert!(!lock(&state).crashed("tab"));
        assert_eq!(lock(&state).top("next"), "tab");
        assert_eq!(lock(&state).top("frame"), "frame", "it is forgotten");
        event("browsingContext.contextDestroyed", created("tab", ""));
        assert_eq!(lock(&state).top("next"), "next");
    }
}
