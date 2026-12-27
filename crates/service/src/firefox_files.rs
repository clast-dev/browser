//! Passes what the pages of a Firefox workspace want to save and to read from
//! its host to the service, whose attached apps answer (#533). What the tabs'
//! password fields held stays in the host: the texts are sent without it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, Moment,
    TabId,
};
use clast_browser_sdk::host::HostEvent;
use tokio::sync::{mpsc, oneshot, watch};

use crate::secrets::Redactor;
use crate::{app_requests, lock};

/// What the service is to hear, in order, with the Firefox tab it is about.
pub(crate) type Told = mpsc::UnboundedReceiver<(TabId, HostEvent)>;

pub(crate) struct Relay {
    attached: watch::Sender<AppState>,
    state: Mutex<State>,
    events: mpsc::UnboundedSender<(TabId, HostEvent)>,
}

#[derive(Default)]
struct State {
    /// The number of the last question.
    last: u64,
    /// The questions without an answer.
    open: HashMap<u64, Open>,
    /// The downloads that broke off before the service heard of them.
    unheard: HashSet<u64>,
    /// The tabs in which a person acted last, and not an agent.
    people: HashSet<TabId>,
}

struct Open {
    tab: TabId,
    /// The service has it, so an app may have said yes by now.
    sent: bool,
    answer: oneshot::Sender<AppAnswer>,
}

impl Relay {
    pub(crate) fn new() -> (Arc<Self>, Told) {
        let (events, told) = mpsc::unbounded_channel();
        let relay = Self {
            attached: watch::Sender::new(AppState::Detached),
            state: Mutex::default(),
            events,
        };
        (Arc::new(relay), told)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn tell(&self, tab: &TabId, event: HostEvent) {
        let _ = self.events.send((tab.clone(), event));
    }

    pub(crate) fn set_attached(&self, attached: bool) {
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

    /// Whether the question is still open.
    pub(crate) fn is_open(&self, request: u64) -> bool {
        self.state().open.contains_key(&request)
    }

    /// [`Self::is_open`]. It goes to the service now.
    pub(crate) fn sends(&self, request: u64) -> bool {
        let mut state = self.state();
        let open = state.open.get_mut(&request);
        open.map(|open| open.sent = true).is_some()
    }

    /// A person, or an agent, acts in `tab`.
    pub(crate) fn acts(&self, tab: &TabId, person: bool) {
        let mut state = self.state();
        match person {
            true => state.people.insert(tab.clone()),
            false => state.people.remove(tab),
        };
    }

    pub(crate) fn closed(&self, tab: &TabId) {
        self.state().people.remove(tab);
    }
}

/// The [`AppRequests`] of the host's Firefox context.
pub(crate) struct Sink(pub(crate) Arc<Relay>);

impl AppRequests for Sink {
    fn attached(&self) -> watch::Receiver<AppState> {
        self.0.attached.subscribe()
    }

    fn moment(&self, tab: &TabId) -> Moment {
        let by_person = self.0.state().people.contains(tab);
        Moment {
            by_person,
            uploads: 0,
        }
    }

    fn request(
        &self,
        tab: &TabId,
        origin: String,
        want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision> {
        self.request_since(self.moment(tab), tab, origin, want, passwords)
    }

    fn request_since(
        &self,
        moment: Moment,
        tab: &TabId,
        mut origin: String,
        mut want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision> {
        let activity = want.activity();
        if *self.0.attached.borrow() != AppState::Attached {
            self.report(tab, activity, FileOutcome::NoApp, None);
            return None;
        }
        let known = Redactor::passwords(passwords).map(Redactor::and_hosts);
        app_requests::hide(known, &mut origin, &mut want);
        let picker = activity == FileActivity::FilePicker;
        let (answer, answered) = oneshot::channel();
        let mut state = self.0.state();
        state.last += 1;
        let request = state.last;
        let open = Open {
            tab: tab.clone(),
            sent: false,
            answer,
        };
        state.open.insert(request, open);
        let asks = HostEvent::AppRequested {
            request,
            origin,
            want,
            by_person: moment.by_person,
        };
        self.0.tell(tab, asks);
        drop(state);
        let (relay, tab) = (self.0.clone(), tab.clone());
        Some(AppDecision::new(request, answered, move || {
            let mut state = relay.state();
            let Some(open) = state.open.remove(&request) else {
                return false;
            };
            // What became of a download follows, and ends its question.
            match (picker, open.sent) {
                (true, true) => relay.tell(&tab, HostEvent::AppRequestWithdrawn { request }),
                (false, false) => drop(state.unheard.insert(request)),
                _ => {}
            }
            true
        }))
    }

    fn cancel(&self, tab: Option<&TabId>) {
        let mut state = self.0.state();
        let Some(tab) = tab else {
            // The host goes too.
            return state.open.clear();
        };
        // The service answers those it has, as an app may have said yes.
        state.open.retain(|_, open| open.tab != *tab || open.sent);
        for (&request, open) in &state.open {
            if open.tab == *tab {
                self.0.tell(tab, HostEvent::AppRequestWithdrawn { request });
            }
        }
    }

    fn report(
        &self,
        tab: &TabId,
        activity: FileActivity,
        outcome: FileOutcome,
        request: Option<u64>,
    ) {
        let request = request.filter(|request| {
            // The answer ended the question of a picker.
            activity == FileActivity::Download && !self.0.state().unheard.remove(request)
        });
        let event = HostEvent::FileActivity {
            activity,
            outcome,
            request,
        };
        self.0.tell(tab, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(relay: &Arc<Relay>, want: AppWant) -> Option<AppDecision> {
        let tab = TabId("t1".into());
        let passwords = ["hunter2-secret".to_owned()];
        Sink(relay.clone()).request(&tab, "https://a.test".into(), want, &passwords)
    }

    fn download() -> AppWant {
        AppWant::Download {
            url: "https://a.test/f?p=hunter2-secret".into(),
            filename: "hunter2-secret.txt".into(),
        }
    }

    #[tokio::test]
    async fn a_question_tells_no_password_and_ends_once() {
        let (relay, mut told) = Relay::new();
        assert!(asked(&relay, download()).is_none(), "asked without an app");
        let no_app = HostEvent::FileActivity {
            activity: FileActivity::Download,
            outcome: FileOutcome::NoApp,
            request: None,
        };
        assert_eq!(told.try_recv().unwrap().1, no_app);

        relay.set_attached(true);
        let mut decision = asked(&relay, download()).unwrap();
        let question = told.try_recv().unwrap().1;
        assert!(!format!("{question:?}").contains("hunter2"));
        let HostEvent::AppRequested { request, .. } = question else {
            panic!("no question");
        };
        assert!(relay.sends(request));
        // Its page goes, and the yes that crossed that still counts.
        Sink(relay.clone()).cancel(Some(&TabId("t1".into())));
        let withdrawn = HostEvent::AppRequestWithdrawn { request };
        assert_eq!(told.try_recv().unwrap().1, withdrawn);
        relay.answer(request, AppAnswer::Refuse);
        assert_eq!(decision.wait().await, Some(AppAnswer::Refuse));
        assert!(!decision.withdraw());
        assert!(told.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_download_that_breaks_off_unheard_is_told_without_its_number() {
        let (relay, mut told) = Relay::new();
        relay.set_attached(true);
        for sent in [false, true] {
            let mut decision = asked(&relay, download()).unwrap();
            told.try_recv().unwrap();
            if sent {
                assert!(relay.sends(decision.request()));
            }
            assert!(decision.withdraw());
            let (tab, failed) = (TabId("t1".into()), FileOutcome::Failed);
            let request = decision.request();
            Sink(relay.clone()).report(&tab, FileActivity::Download, failed, Some(request));
            let ended = HostEvent::FileActivity {
                activity: FileActivity::Download,
                outcome: failed,
                request: sent.then_some(request),
            };
            assert_eq!(told.try_recv().unwrap().1, ended);
            assert!(told.try_recv().is_err());
        }
    }
}
