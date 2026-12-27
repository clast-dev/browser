//! Passes what the pages of an agent's workspace want to save and to read to
//! the service, whose attached apps answer (#533). What the tabs' password
//! fields held stays here: the texts are sent without it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, TabId,
};
use clast_browser_engine_webkit::hide_in_request;
use clast_browser_sdk::host::{HostEvent, HostSender};
use tokio::sync::{mpsc, oneshot, watch};

use crate::hosted::HostedViews;

/// Numbers the requests of every host in this process.
static NEXT: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Relay {
    attached: watch::Sender<AppState>,
    /// The service knows these events. An older one hangs up on them.
    heard: AtomicBool,
    open: Mutex<HashMap<u64, oneshot::Sender<AppAnswer>>>,
    events: mpsc::UnboundedSender<(TabId, HostEvent)>,
}

pub(crate) type Asked = mpsc::UnboundedReceiver<(TabId, HostEvent)>;

impl Relay {
    pub(crate) fn new() -> (Arc<Self>, Asked) {
        let (events, asked) = mpsc::unbounded_channel();
        let relay = Self {
            attached: watch::Sender::new(AppState::Detached),
            heard: AtomicBool::new(false),
            open: Mutex::default(),
            events,
        };
        (Arc::new(relay), asked)
    }

    fn open(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<AppAnswer>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tell(&self, page: &TabId, event: HostEvent) {
        if self.heard.load(Ordering::Acquire) {
            let _ = self.events.send((page.clone(), event));
        }
    }

    pub(crate) fn set_attached(&self, attached: bool) {
        self.heard.store(true, Ordering::Release);
        self.attached.send_replace(match attached {
            true => AppState::Attached,
            false => AppState::Detached,
        });
    }

    pub(crate) fn answer(&self, request: u64, answer: AppAnswer) {
        // It may be over.
        if let Some(open) = self.open().remove(&request) {
            let _ = open.send(answer);
        }
    }
}

/// The [`AppRequests`] of a WebKit context.
pub(crate) struct Sink(pub(crate) Arc<Relay>);

impl AppRequests for Sink {
    fn attached(&self) -> watch::Receiver<AppState> {
        self.0.attached.subscribe()
    }

    fn request(
        &self,
        tab: &TabId,
        mut origin: String,
        mut want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision> {
        let relay = &self.0;
        if !relay.heard.load(Ordering::Acquire) {
            return None;
        }
        hide_in_request(passwords, &mut origin, &mut want);
        let request = NEXT.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        relay.open().insert(request, answer);
        let asks = HostEvent::AppRequested {
            request,
            origin,
            want,
        };
        relay.tell(tab, asks);
        let (relay, tab) = (relay.clone(), tab.clone());
        Some(AppDecision::new(request, answered, move || {
            let open = relay.open().remove(&request).is_some();
            if open {
                relay.tell(&tab, HostEvent::AppRequestWithdrawn { request });
            }
            open
        }))
    }

    fn cancel(&self, tab: Option<&TabId>) {
        // The context goes, and its host with it.
        if tab.is_none() {
            self.0.open().clear();
        }
    }

    fn report(
        &self,
        tab: &TabId,
        activity: FileActivity,
        outcome: FileOutcome,
        request: Option<u64>,
    ) {
        let event = HostEvent::FileActivity {
            activity,
            outcome,
            request,
        };
        self.0.tell(tab, event);
    }
}

/// The task of [`send`]. It has an end of the host's connection, which stays
/// open until the task goes.
pub(crate) struct Sending(pub(crate) tokio::task::AbortHandle);

impl Drop for Sending {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sends what the pages ask under the ids of their service tabs, each after
/// what the service must know of its tab first.
pub(crate) async fn send(
    mut asked: Asked,
    relay: Arc<Relay>,
    views: Weak<HostedViews>,
    sender: HostSender,
) {
    // A download goes on without its tab.
    let mut names = HashMap::<u64, String>::new();
    while let Some((page, event)) = asked.recv().await {
        let request = match &event {
            HostEvent::AppRequested { request, .. }
            | HostEvent::AppRequestWithdrawn { request }
            | HostEvent::FileActivity {
                request: Some(request),
                ..
            } => Some(*request),
            _ => None,
        };
        let known = request.and_then(|request| names.get(&request).cloned());
        let tab = match known {
            Some(tab) => tab,
            None => {
                let Some(tab) = HostedViews::named(&views, &page).await else {
                    if let HostEvent::AppRequested { request, .. } = event {
                        relay.answer(request, AppAnswer::Refuse);
                    }
                    continue;
                };
                tab
            }
        };
        match (&event, request) {
            (HostEvent::AppRequested { .. }, Some(request)) => {
                names.insert(request, tab.clone());
                // Its document's commit goes first, which ends what the
                // document before it asked.
                let Some(views) = views.upgrade() else { return };
                if views.flush_updates(&sender).await.is_err() {
                    return;
                }
            }
            (HostEvent::FileActivity { .. }, Some(request)) => drop(names.remove(&request)),
            _ => {}
        }
        if sender.event(&tab, event).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(sink: &Sink) -> Option<AppDecision> {
        let want = AppWant::Files { multiple: false };
        sink.request(&TabId("1".into()), "null".into(), want, &[])
    }

    #[tokio::test]
    async fn an_older_service_hears_nothing_of_files() {
        let (relay, mut asked) = Relay::new();
        let sink = Sink(relay.clone());
        let refused = (FileActivity::Download, FileOutcome::Refused);
        assert!(picker(&sink).is_none());
        sink.report(&TabId("1".into()), refused.0, refused.1, None);
        assert!(asked.try_recv().is_err());

        // One that knows of them says so first, also that nobody answers.
        relay.set_attached(false);
        assert!(*sink.attached().borrow() == AppState::Detached);
        assert!(picker(&sink).is_some());
        assert!(matches!(
            asked.try_recv(),
            Ok((_, HostEvent::AppRequested { .. }))
        ));
    }

    #[tokio::test]
    async fn a_request_ends_once() {
        let (relay, mut asked) = Relay::new();
        let sink = Sink(relay.clone());
        relay.set_attached(true);
        let mut number = || match asked.try_recv() {
            Ok((_, HostEvent::AppRequested { request, .. })) => request,
            other => panic!("expected a request, got {other:?}"),
        };

        let mut answered = picker(&sink).unwrap();
        relay.answer(number(), AppAnswer::Refuse);
        assert_eq!(answered.wait().await, Some(AppAnswer::Refuse));
        assert!(!answered.withdraw());
        drop(answered);

        let gone = picker(&sink).unwrap();
        let request = number();
        drop(gone);
        let withdrawn = asked.try_recv().unwrap().1;
        assert_eq!(withdrawn, HostEvent::AppRequestWithdrawn { request });
        relay.answer(request, AppAnswer::Refuse);
        assert!(asked.try_recv().is_err());

        let mut open = picker(&sink).unwrap();
        sink.cancel(None);
        assert_eq!(open.wait().await, None, "the context went");
    }
}
