//! Passes what the pages of an agent's workspace want to save and to read to
//! the service, whose attached apps answer (#533). What the tabs' password
//! fields held stays here: the texts are sent without it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, TabId,
};
use clast_browser_engine_webkit::hide_in_request;
use clast_browser_sdk::host::{HostEvent, HostSender};
use tokio::sync::{mpsc, oneshot, watch};

use crate::hosted::HostedViews;
use crate::personal::files::Actors;

/// Numbers the requests of every host in this process.
static NEXT: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Relay {
    attached: watch::Sender<AppState>,
    state: Mutex<State>,
    events: mpsc::UnboundedSender<(TabId, HostEvent)>,
}

#[derive(Default)]
struct State {
    /// The service knows these events. An older one hangs up on them.
    heard: bool,
    /// The questions without an answer.
    open: HashMap<u64, Open>,
    actors: Actors<TabId>,
}

struct Open {
    page: TabId,
    /// The file picker of an agent's action.
    agents_picker: bool,
    answer: oneshot::Sender<AppAnswer>,
}

pub(crate) type Asked = mpsc::UnboundedReceiver<(TabId, HostEvent)>;

impl Relay {
    pub(crate) fn new() -> (Arc<Self>, Asked) {
        let (events, asked) = mpsc::unbounded_channel();
        let relay = Self {
            attached: watch::Sender::new(AppState::Detached),
            state: Mutex::default(),
            events,
        };
        (Arc::new(relay), asked)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tell(&self, state: &State, page: &TabId, event: HostEvent) {
        if state.heard {
            let _ = self.events.send((page.clone(), event));
        }
    }

    pub(crate) fn set_attached(&self, attached: bool) {
        self.state().heard = true;
        self.attached.send_replace(match attached {
            true => AppState::Attached,
            false => AppState::Detached,
        });
    }

    pub(crate) fn answer(&self, request: u64, answer: AppAnswer) {
        // It may be over.
        if let Some(open) = self.state().open.remove(&request) {
            let _ = open.answer.send(answer);
        }
    }

    fn is_open(&self, request: u64) -> bool {
        self.state().open.contains_key(&request)
    }

    /// An agent put files in an input of `page`: the question that its click
    /// on it opened is over, also one still on its way to the service.
    pub(crate) fn uploaded(&self, page: &TabId) {
        let its = |open: &Open| open.agents_picker && open.page == *page;
        self.state().open.retain(|_, open| !its(open));
    }

    pub(crate) fn closed(&self, page: &TabId) {
        let mut state = self.state();
        state.actors.closed(page);
        state.open.retain(|_, open| open.page != *page);
    }

    /// An agent acts in `page` until the guard goes, one action at a time.
    pub(crate) fn acting(self: &Arc<Self>, page: &TabId) -> Acting {
        self.state().actors.begin(page.clone());
        Acting(self.clone(), page.clone())
    }
}

/// An agent's action in a page ([`Relay::acting`]).
pub(crate) struct Acting(Arc<Relay>, TabId);

impl Drop for Acting {
    fn drop(&mut self) {
        self.0.state().actors.end(&self.1);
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
        hide_in_request(passwords, &mut origin, &mut want);
        let mut state = relay.state();
        if !state.heard {
            return None;
        }
        let request = NEXT.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        let by_agent = state.actors.by_agent(tab);
        let picker = want.activity() == FileActivity::FilePicker;
        let open = Open {
            page: tab.clone(),
            agents_picker: by_agent && picker,
            answer,
        };
        state.open.insert(request, open);
        let asks = HostEvent::AppRequested {
            request,
            origin,
            want,
            by_person: !by_agent,
        };
        relay.tell(&state, tab, asks);
        drop(state);
        let (relay, tab) = (relay.clone(), tab.clone());
        Some(AppDecision::new(request, answered, move || {
            let mut state = relay.state();
            let open = state.open.remove(&request).is_some();
            // What became of a download follows, and ends its question.
            if open && picker {
                relay.tell(&state, &tab, HostEvent::AppRequestWithdrawn { request });
            }
            open
        }))
    }

    /// The service ends the questions of a tab as it hears of the commit.
    fn cancel(&self, tab: Option<&TabId>) {
        let of_tab = |open: &Open| tab.is_none_or(|tab| open.page == *tab);
        self.0.state().open.retain(|_, open| !of_tab(open));
    }

    fn person_acts(&self, tab: &TabId) {
        self.0.state().actors.person(tab);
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
        self.0.tell(&self.0.state(), tab, event);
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

/// Sends what the pages ask under the ids of their service tabs.
pub(crate) async fn send(
    mut asked: Asked,
    relay: Arc<Relay>,
    views: Weak<HostedViews>,
    sender: HostSender,
) {
    while let Some((page, event)) = asked.recv().await {
        let sent = if let HostEvent::AppRequested { request, .. } = event {
            if !relay.is_open(request) {
                continue;
            }
            let Some(tab) = HostedViews::named(&views, &page).await else {
                relay.answer(request, AppAnswer::Refuse);
                continue;
            };
            let Some(views) = views.upgrade() else { return };
            let open = || relay.is_open(request);
            views.send_question(&tab, event, &sender, open).await
        } else {
            let Some(views) = views.upgrade() else { return };
            // The number names the request of a tab that closed.
            let tab = views.service_tab(&page).unwrap_or_default();
            sender.event(&tab, event).await
        };
        if sent.is_err() {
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

    #[tokio::test]
    async fn a_question_that_is_over_is_not_sent_any_more() {
        let (relay, mut asked) = Relay::new();
        let sink = Sink(relay.clone());
        relay.set_attached(true);
        let page = TabId("1".into());
        let mut next = || match asked.try_recv() {
            Ok((
                _,
                HostEvent::AppRequested {
                    request, by_person, ..
                },
            )) => (request, by_person),
            other => panic!("expected a request, got {other:?}"),
        };

        // The page asks for the agent's click, also once the person has the
        // tab, and the agent's upload answers it.
        let acting = relay.acting(&page);
        sink.person_acts(&page);
        let mut agents = picker(&sink).unwrap();
        drop(acting);
        let (request, by_person) = next();
        assert!(!by_person && relay.is_open(request));
        sink.person_acts(&page);
        let persons = picker(&sink).unwrap();
        let (its, by_person) = next();
        assert!(by_person);
        relay.uploaded(&page);
        assert!(!relay.is_open(request) && relay.is_open(its));
        assert_eq!(agents.wait().await, None);
        drop(persons);

        // Another document came.
        let want = AppWant::Download {
            url: "https://shop.example/a".into(),
            filename: "a".into(),
        };
        let ask = || sink.request(&page, "null".into(), want.clone(), &[]);
        let mut left = ask().unwrap();
        sink.cancel(Some(&TabId("2".into())));
        assert!(relay.is_open(left.request()));
        sink.cancel(Some(&page));
        assert!(!relay.is_open(left.request()));
        assert_eq!(left.wait().await, None);
        assert!(!left.withdraw());

        // One that broke off is told once, as what became of it.
        while asked.try_recv().is_ok() {}
        let mut broken = ask().unwrap();
        assert!(broken.withdraw());
        assert!(asked.try_recv().is_ok());
        assert!(asked.try_recv().is_err());
    }
}
