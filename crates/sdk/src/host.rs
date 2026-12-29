//! The host role (`docs/view-hosting.md`): how an app that shows a tab's page
//! view serves a hosted workspace. The service forwards each engine call on
//! the workspace's tabs as a [`HostCall`]; the app runs it on its view,
//! answers with [`HostSender::reply`] and reports what the view does with
//! [`HostSender::event`].
//!
//! ```no_run
//! # async fn demo(socket: &str, token: &str) -> Result<(), clast_browser_sdk::Error> {
//! use clast_browser_sdk::host::{Host, HostResult};
//! let (mut calls, sender) = Host::connect(socket, token, "webkit", &["open", "navigate"]).await?;
//! while let Some(call) = calls.next_call().await? {
//!     // Run `call.call` on the view for `call.tab`, then answer it.
//!     sender.reply(call.id, 1, Ok(HostResult::Done)).await?;
//! }
//! # Ok(()) }
//! ```
//!
//! The workspace is made hosted by an owner connection
//! (choose [`WorkspaceEngine::Hosted`](crate::WorkspaceEngine::Hosted)
//! with [`Client::create_workspace_on`](crate::Client::create_workspace_on));
//! agents and the app's own client reach its tabs with the same token on
//! ordinary connections. One host at a time: a second gets
//! [`ErrorCode::HostTaken`](crate::ErrorCode::HostTaken).
//!
//! # Be the visible browser
//!
//! Clast Browser is the app the service opens when an agent wants a window
//! the person can see, and the app that hosts WebKit workspaces. Another app
//! takes its place once the person registered it, with
//! `clast-browser app set --socket SOCKET PROGRAM [ARG...]` or with a button
//! in the app that calls [`Browser::set_app`](crate::Browser::set_app)
//! (feature `browser`). The service then starts that program when nothing
//! answers on its socket, with `CLAST_BROWSER_SOCKET` and
//! `CLAST_BROWSER_STATE_DIR` set as [`Endpoint`](crate::Endpoint) reads them,
//! and sends its requests there:
//!
//! ```no_run
//! # async fn demo(socket: &str, service: &str) -> Result<(), clast_browser_sdk::Error> {
//! use clast_browser_sdk::host::{AppListener, AppRequest, Host};
//! let mut requests = AppListener::bind(socket)?;
//! loop {
//!     let call = requests.next().await;
//!     match call.request.clone() {
//!         // Open a window with a workspace agents may ask to join.
//!         AppRequest::Open => call.accept().await?,
//!         AppRequest::Host { token, store } => {
//!             call.accept().await?;
//!             // Keep the site data in `store`, and serve these calls.
//!             let (calls, sender) = Host::connect(service, &token, "webkit", &["open"]).await?;
//! #           let _ = (calls, sender, store);
//!         }
//!         // Say that the data is gone only once it is.
//!         AppRequest::Forget { store } => call.refuse().await?,
//!         _ => call.refuse().await?,
//!     }
//! }
//! # }
//! ```

mod app;

pub use app::{AppCall, AppListener, AppRequest, BrowserApp, UnknownRequest};

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clast_browser_os::local::{ReadHalf, Stream, WriteHalf};
pub use clast_browser_protocol::GRANT_ENDED;
pub use clast_browser_protocol::{
    AppAnswer, AppWant, DialogKind, FileActivity, FileOutcome, HostBriefRequest,
    HostConsoleMessage, HostDialog, HostElementShot, HostEvent, HostFile, HostHeld, HostOp,
    HostRequestDetails, HostRequestStep, HostResponseBody, HostResult, HostSentBody, HostText,
    HostTrafficPoint, LoginField, MarkerTarget, MouseEvent, OverlayItem, OverlayPlacement,
    SiteCookieKey, ViewState,
};
use clast_browser_protocol::{
    ClientMessage, HostOutcome, POPUP_REFUSED, PROTOCOL_VERSION, Role, ServerMessage,
    monotonic_now_ms,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::{Error, ErrorBody, Result};

/// One engine call for the host to run on `tab`'s view. The host handles a
/// tab's calls in the order they arrive.
#[derive(Debug, Clone)]
pub struct HostCall {
    pub id: u64,
    pub tab: String,
    /// The page revision the caller expects, in the host's own numbering:
    /// answer [`ErrorCode::StaleRevision`](crate::ErrorCode::StaleRevision)
    /// instead of acting on a newer page.
    pub revision: Option<u64>,
    /// When the service stops waiting for the answer, in milliseconds since
    /// the Unix epoch on this machine's clock.
    pub deadline_unix_ms: u64,
    /// The same wait, as a duration from the service's write, and when this
    /// side received the call: the monotonic bound, which a wall clock that
    /// steps back cannot defeat.
    pub remaining_ms: u64,
    pub received: Instant,
    /// The deadline on the machine-wide monotonic clock
    /// ([`monotonic_now_ms`]); `None` from a service without one.
    pub deadline_mono_ms: Option<u64>,
    /// The grant of the agent the call runs for, until
    /// [`HostOp::GrantEnded`] names it. `None` for everyone else, such as an
    /// agent with the workspace token.
    pub grant: Option<String>,
    pub call: HostOp,
}

impl HostCall {
    /// The service has stopped waiting; running the call now is pointless.
    /// Time the call spent unread in the socket counts, by the shared
    /// monotonic clock and the wall clock; the time since receipt counts
    /// too. Any one bound passing expires the call, so a wall clock that
    /// steps back cannot revive it.
    pub fn expired(&self) -> bool {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.expired_at(wall, monotonic_now_ms())
    }

    /// How long the service still waits, by the monotonic bounds: the time
    /// the call spent unread counts where the service sent one.
    pub fn left(&self) -> Duration {
        self.left_at(monotonic_now_ms())
    }

    fn left_at(&self, mono_ms: Option<u64>) -> Duration {
        let left = Duration::from_millis(self.remaining_ms).saturating_sub(self.received.elapsed());
        match (self.deadline_mono_ms, mono_ms) {
            (Some(deadline), Some(now)) => {
                left.min(Duration::from_millis(deadline.saturating_sub(now)))
            }
            _ => left,
        }
    }

    fn expired_at(&self, wall_ms: u64, mono_ms: Option<u64>) -> bool {
        let mono_passed = match (self.deadline_mono_ms, mono_ms) {
            (Some(deadline), Some(now)) => now >= deadline,
            _ => false,
        };
        mono_passed
            || wall_ms >= self.deadline_unix_ms
            || self.received.elapsed() >= Duration::from_millis(self.remaining_ms)
    }
}

pub struct Host;

impl Host {
    /// Connects as the host of the hosted workspace `token` reaches.
    /// `engine` names what drives the views; `capabilities` are the engine
    /// abilities the host implements (`open`, `navigate`, `history`,
    /// `snapshot`, `input`, `screenshot`, `console`, `network`, `pick`).
    /// The service sends one `open_tab` per tab it already knows first, when
    /// a host takes over a workspace that has had one before.
    pub async fn connect(
        socket: impl AsRef<Path>,
        token: &str,
        engine: &str,
        capabilities: &[&str],
    ) -> Result<(HostCalls, HostSender)> {
        let (read, writer) = Stream::connect(socket).await?.into_split();
        let mut reader = BufReader::new(read);
        let hello = ClientMessage::HostHello {
            protocol: PROTOCOL_VERSION,
            token: token.to_owned(),
            engine: engine.to_owned(),
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        };
        let mut sender = HostSender {
            writer: Arc::new(Mutex::new(writer)),
            popup_refused: false,
        };
        sender.send(&hello).await?;
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Err(Error::Protocol("service closed the connection".into()));
        }
        let mut ends_grants = false;
        let workspace = match serde_json::from_str(&line) {
            Ok(ServerMessage::Welcome {
                role: Role::Host { workspace, events },
            }) => {
                sender.popup_refused = events.iter().any(|event| event == POPUP_REFUSED);
                ends_grants = events.iter().any(|event| event == GRANT_ENDED);
                Some(workspace)
            }
            Ok(ServerMessage::Welcome { .. }) => None,
            Ok(ServerMessage::Rejected { error }) => return Err(Error::Rejected(error)),
            Ok(other) => return Err(Error::Protocol(format!("expected welcome, got {other:?}"))),
            Err(e) => return Err(Error::Protocol(format!("{e}: {line}"))),
        };
        let calls = HostCalls {
            reader,
            partial: Vec::new(),
            workspace,
            ends_grants,
        };
        Ok((calls, sender))
    }
}

/// The calls the service forwards to this host.
pub struct HostCalls {
    reader: BufReader<ReadHalf>,
    /// The part of the next line read so far, kept so a cancelled
    /// [`HostCalls::next_call`] loses nothing.
    partial: Vec<u8>,
    workspace: Option<String>,
    ends_grants: bool,
}

impl HostCalls {
    /// The id of the workspace this connection hosts, as the service's
    /// welcome named it.
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    /// Whether the service names the grant of a call ([`HostCall::grant`])
    /// and sends [`HostOp::GrantEnded`]. An older one does neither.
    pub fn ends_grants(&self) -> bool {
        self.ends_grants
    }

    /// The next call; `None` once the service closed the connection (the
    /// host was dropped as unresponsive, or the service ended). Cancellation
    /// safe.
    pub async fn next_call(&mut self) -> Result<Option<HostCall>> {
        if self.reader.read_until(b'\n', &mut self.partial).await? == 0 && self.partial.is_empty() {
            return Ok(None);
        }
        let line = std::mem::take(&mut self.partial);
        let message = serde_json::from_slice(&line).map_err(|e| {
            let line = String::from_utf8_lossy(&line);
            Error::Protocol(format!("{e}: {line}"))
        })?;
        match message {
            ServerMessage::HostCall {
                id,
                tab,
                revision,
                deadline_unix_ms,
                remaining_ms,
                deadline_mono_ms,
                grant,
                call,
            } => Ok(Some(HostCall {
                id,
                tab,
                revision,
                deadline_unix_ms,
                remaining_ms,
                received: Instant::now(),
                deadline_mono_ms,
                grant,
                call,
            })),
            ServerMessage::Rejected { error } => Err(Error::Rejected(error)),
            other => Err(Error::Protocol(format!(
                "expected a host call, got {other:?}"
            ))),
        }
    }
}

/// Answers and events to the service; clone it for each task that has some.
#[derive(Clone)]
pub struct HostSender {
    writer: Arc<Mutex<WriteHalf>>,
    /// The service reads [`HostEvent::PopupRefused`].
    popup_refused: bool,
}

impl HostSender {
    /// Answers call `id`. `revision` is the host's revision of the tab's
    /// page after the call; a failure is an [`ErrorBody`] whose code the
    /// agent sees (`stale_ref`, `navigation_failed`, ...).
    pub async fn reply(
        &self,
        id: u64,
        revision: u64,
        result: std::result::Result<HostResult, ErrorBody>,
    ) -> Result<()> {
        let outcome = match result {
            Ok(r) => HostOutcome::Result(r),
            Err(e) => HostOutcome::Error(e),
        };
        self.send(&ClientMessage::HostReply {
            id,
            revision,
            refused: false,
            outcome,
        })
        .await
    }

    /// Answers call `id` that did not run because the tab has a dialog
    /// open, also one that opened after the call came. `error`'s code is
    /// `dialog_open`; [`Self::reply`] with it says that the call ran and
    /// opened the dialog.
    pub async fn refuse(&self, id: u64, revision: u64, error: ErrorBody) -> Result<()> {
        self.send(&ClientMessage::HostReply {
            id,
            revision,
            refused: true,
            outcome: HostOutcome::Error(error),
        })
        .await
    }

    /// Reports what happened in `tab`'s view: a new document, a title, the
    /// view sleeping, the person closing the tab, a pick's result. An event
    /// that this service is too old to read is left out.
    pub async fn event(&self, tab: &str, event: HostEvent) -> Result<()> {
        if event == HostEvent::PopupRefused && !self.popup_refused {
            return Ok(());
        }
        self.send(&ClientMessage::HostEvent {
            tab: tab.to_owned(),
            event,
        })
        .await
    }

    async fn send(&self, msg: &ClientMessage) -> Result<()> {
        let mut line = serde_json::to_vec(msg).map_err(|e| Error::Protocol(e.to_string()))?;
        line.push(b'\n');
        // Written by a task of its own: a caller that gives up mid-write
        // cannot leave half a line for the next message to run into.
        let writer = self.writer.clone();
        tokio::spawn(async move { writer.lock().await.write_all(&line).await })
            .await
            .map_err(|e| Error::Protocol(e.to_string()))??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(deadline_unix_ms: u64, remaining_ms: u64, received: Instant) -> HostCall {
        HostCall {
            id: 1,
            tab: "t1".into(),
            revision: None,
            deadline_unix_ms,
            remaining_ms,
            received,
            deadline_mono_ms: None,
            grant: None,
            call: HostOp::Snapshot {
                root: None,
                show_revealed_passwords: None,
            },
        }
    }

    /// A wall clock stepped back leaves the absolute deadline in the future;
    /// the time since receipt still expires the call.
    #[test]
    fn a_call_expires_by_either_clock() {
        let now = Instant::now();
        let far = u64::MAX;
        assert!(!call(far, 60_000, now).expired());
        let long_ago = now - Duration::from_secs(5);
        assert!(call(far, 1_000, long_ago).expired(), "monotonic bound");
        assert!(call(0, 60_000, now).expired(), "wall-clock deadline");
    }

    /// Time spent unread in the socket expires the call by the monotonic
    /// deadline, even after the wall clock stepped back a minute (#704).
    #[test]
    fn the_monotonic_deadline_holds_when_the_wall_clock_steps_back() {
        let sent_wall = 1_700_000_000_000;
        let sent_mono = 5_000_000;
        let budget = 150;
        let mut c = call(sent_wall + budget, 60_000, Instant::now());
        c.deadline_mono_ms = Some(sent_mono + budget);
        // Read 301 ms after it was written, with the wall clock 60 s behind.
        let wall = sent_wall + 301 - 60_000;
        assert!(c.expired_at(wall, Some(sent_mono + 301)));
        assert!(!c.expired_at(wall, Some(sent_mono + 100)), "still in time");
        let left = |since| c.left_at(Some(sent_mono + since));
        assert_eq!(left(100), Duration::from_millis(50), "unread time counts");
        assert_eq!(left(301), Duration::ZERO);
        // A host without the clock falls back to the other bounds.
        assert!(!c.expired_at(wall, None));
        c.deadline_mono_ms = None;
        assert!(!c.expired_at(wall, Some(sent_mono + 301)), "older service");
    }

    #[test]
    fn the_monotonic_clock_reads_on_this_machine() {
        let a = monotonic_now_ms().expect("a monotonic clock");
        assert!(monotonic_now_ms().unwrap() >= a);
    }

    /// #596: a service ends the connection of a host whose event it cannot
    /// read, so one that does not name `popup_refused` gets none.
    #[tokio::test]
    async fn a_refused_popup_goes_only_to_a_service_that_reads_it() {
        for reads in [false, true] {
            let (ours, theirs) = crate::tests::pair().await;
            let (_read, write) = ours.into_split();
            let sender = HostSender {
                writer: Arc::new(Mutex::new(write)),
                popup_refused: reads,
            };
            sender.event("t1", HostEvent::PopupRefused).await.unwrap();
            sender.event("t1", HostEvent::Closed).await.unwrap();
            let mut lines = BufReader::new(theirs).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let first = if reads {
                HostEvent::PopupRefused
            } else {
                HostEvent::Closed
            };
            assert_eq!(
                serde_json::from_str::<ClientMessage>(&line).unwrap(),
                ClientMessage::HostEvent {
                    tab: "t1".into(),
                    event: first
                }
            );
        }
    }

    /// A send given up mid-write still finishes its line, so the next
    /// message starts on a line of its own.
    #[tokio::test]
    async fn a_cancelled_send_leaves_whole_lines() {
        let (ours, theirs) = crate::tests::pair().await;
        let (_read, write) = ours.into_split();
        let sender = HostSender {
            writer: Arc::new(Mutex::new(write)),
            popup_refused: false,
        };
        let big = "x".repeat(4 << 20);
        let event = HostEvent::Title {
            url: "http://a/".into(),
            title: big,
        };
        // Nobody reads yet, so the write blocks and the caller gives up.
        let gave_up =
            tokio::time::timeout(Duration::from_millis(50), sender.event("t1", event)).await;
        assert!(gave_up.is_err(), "the 4 MiB write did not block");
        let reading = tokio::spawn(async move {
            let mut lines = BufReader::new(theirs).lines();
            let mut got = Vec::new();
            for _ in 0..2 {
                got.push(lines.next_line().await.unwrap().unwrap());
            }
            got
        });
        sender.event("t1", HostEvent::Closed).await.unwrap();
        let lines = tokio::time::timeout(Duration::from_secs(10), reading)
            .await
            .expect("two whole lines");
        for line in lines.unwrap() {
            serde_json::from_str::<ClientMessage>(&line).expect("a whole message");
        }
    }
}
