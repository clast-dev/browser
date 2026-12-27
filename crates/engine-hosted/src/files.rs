//! What the pages of a hosted workspace want to save and to read (#533). The
//! host names each request with a number of its own, and the workspace's
//! apps answer it as they do for a browser of the service.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use clast_browser_engine::{AppDecision, AppRequests, AppState, Capability, Moment, TabId};
use clast_browser_protocol as wire;
use tokio::sync::oneshot;

use crate::{HostSession, Shared, Waiter};

enum Open {
    /// Ends it before its answer: with what became of the download, or with
    /// nothing for a file picker.
    Asked(oneshot::Sender<Option<Word>>),
    /// An app said where the download goes, in the broker's request `asked`.
    Saving { tab: TabId, asked: u64 },
}

type Word = (wire::FileActivity, wire::FileOutcome);

/// One host's requests. Its loss ends them.
pub(crate) struct Files {
    requests: Arc<dyn AppRequests>,
    open: Arc<Mutex<HashMap<u64, Open>>>,
    host: Host,
    /// Tells the host whether an app answers.
    attached: tokio::task::AbortHandle,
}

#[derive(Clone)]
struct Host {
    shared: Arc<Shared>,
    generation: u64,
}

impl Host {
    /// False once the host is gone.
    fn tell(&self, op: wire::HostOp) -> bool {
        let mut st = self.shared.lock();
        let live = st.host.as_ref().map(|host| host.generation);
        live == Some(self.generation)
            && (self.shared)
                .enqueue_tabless(&mut st, op, Waiter::Cleanup)
                .is_ok()
    }

    fn answer(&self, request: u64, answer: wire::AppAnswer) {
        self.tell(wire::HostOp::AnswerAppRequest { request, answer });
    }
}

fn lock(open: &Mutex<HashMap<u64, Open>>) -> MutexGuard<'_, HashMap<u64, Open>> {
    open.lock().unwrap_or_else(|e| e.into_inner())
}

impl HostSession {
    /// Has `requests` decide on the downloads and file pickers of a host that
    /// asks about them. Call it once, inside the Tokio runtime.
    pub fn ask_apps(&self, requests: Arc<dyn AppRequests>) {
        let asks = {
            let st = self.shared.lock();
            st.host.as_ref().is_some_and(|host| {
                host.capabilities.contains(&Capability::Downloads)
                    || host.capabilities.contains(&Capability::FilePicker)
            })
        };
        if !asks {
            return;
        }
        let host = Host {
            shared: self.shared.clone(),
            generation: self.generation,
        };
        let mut states = requests.attached();
        let tells = host.clone();
        let attached = tokio::spawn(async move {
            let mut told = None;
            loop {
                let attached = *states.borrow_and_update() == AppState::Attached;
                if told != Some(attached) && !tells.tell(wire::HostOp::AppsAttached { attached }) {
                    return;
                }
                told = Some(attached);
                if states.changed().await.is_err() {
                    return;
                }
            }
        });
        let files = Files {
            requests,
            open: Arc::default(),
            host,
            attached: attached.abort_handle(),
        };
        let _ = self.files.set(files);
    }
}

impl Files {
    /// `known` says whether the workspace has `tab`.
    pub(crate) fn event(&self, tab: TabId, known: bool, event: wire::HostEvent) {
        match event {
            wire::HostEvent::AppRequested {
                request,
                origin,
                want,
                by_person,
            } => {
                let asked = (known && want != wire::AppWant::Unknown)
                    .then(|| {
                        // The person may have taken the tab since.
                        let now = self.requests.moment(&tab);
                        let by_person = by_person && now.by_person;
                        let moment = Moment { by_person, ..now };
                        (self.requests).request_since(moment, &tab, origin, want, &[])
                    })
                    .flatten();
                match asked {
                    Some(decision) => self.wait(request, tab, decision),
                    None => self.host.answer(request, wire::AppAnswer::Refuse),
                }
            }
            wire::HostEvent::AppRequestWithdrawn { request } => self.end(request, None),
            wire::HostEvent::FileActivity {
                activity,
                outcome,
                request: Some(request),
            } if lock(&self.open).contains_key(&request) => {
                self.end(request, Some((activity, outcome)));
            }
            wire::HostEvent::FileActivity {
                activity, outcome, ..
            } if known => self.requests.report(&tab, activity, outcome, None),
            _ => {}
        }
    }

    /// The host is done with `request`. Its tab may have closed since.
    fn end(&self, request: u64, word: Option<Word>) {
        let open = lock(&self.open).remove(&request);
        match open {
            Some(Open::Asked(gone)) => drop(gone.send(word)),
            Some(Open::Saving { tab, asked }) => {
                let (activity, outcome) = word.unwrap_or(FAILED);
                (self.requests).report(&tab, activity, outcome, Some(asked));
            }
            None => {}
        }
    }

    fn wait(&self, request: u64, tab: TabId, mut decision: AppDecision) {
        let (gone, mut ended) = oneshot::channel();
        lock(&self.open).insert(request, Open::Asked(gone));
        let (open, host) = (self.open.clone(), self.host.clone());
        let requests = self.requests.clone();
        tokio::spawn(async move {
            let asked = decision.request();
            let answer = tokio::select! {
                answer = decision.wait() => {
                    let mut open = lock(&open);
                    // Otherwise the host ended it at the same time.
                    if open.remove(&request).is_some() {
                        let answer = answer.unwrap_or(wire::AppAnswer::Refuse);
                        if matches!(answer, wire::AppAnswer::Save { .. }) {
                            open.insert(request, Open::Saving { tab, asked });
                        }
                        drop(open);
                        return host.answer(request, answer);
                    }
                    answer
                }
                word = &mut ended => {
                    let word = word.ok().flatten();
                    if decision.withdraw() {
                        if let Some((activity, outcome)) = word {
                            requests.report(&tab, activity, outcome, None);
                        }
                        return;
                    }
                    let answer = decision.wait().await;
                    return crossed(&*requests, &tab, asked, answer, word);
                }
            };
            let word = ended.await.ok().flatten();
            crossed(&*requests, &tab, asked, answer, word);
        });
    }

    /// `tab` shows another document, or none: what its page asked is over.
    pub(crate) fn document_gone(&self, tab: &TabId) {
        self.requests.cancel(Some(tab));
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.attached.abort();
        for (_, open) in lock(&self.open).drain() {
            // The host's downloads end with it.
            if let Open::Saving { tab, asked } = open {
                let (activity, outcome) = FAILED;
                (self.requests).report(&tab, activity, outcome, Some(asked));
            }
        }
    }
}

const FAILED: Word = (wire::FileActivity::Download, wire::FileOutcome::Failed);

/// The host ended the broker's request `asked` just as its answer came. The
/// app that said yes hears how the download ended. Any other end was told
/// with the answer.
fn crossed(
    requests: &dyn AppRequests,
    tab: &TabId,
    asked: u64,
    answer: Option<wire::AppAnswer>,
    word: Option<Word>,
) {
    if matches!(answer, Some(wire::AppAnswer::Save { .. })) {
        let (activity, outcome) = word.unwrap_or(FAILED);
        requests.report(tab, activity, outcome, Some(asked));
    }
}
