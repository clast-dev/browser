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
    Asked {
        /// The broker's request.
        asked: u64,
        /// None once the page that asked went.
        withdraw: Option<Withdraw>,
        /// What became of the download just as an app answered.
        ended: oneshot::Sender<Word>,
    },
    /// An app said where the download goes, in the broker's request `asked`.
    Saving { tab: TabId, asked: u64 },
}

type Withdraw = Box<dyn FnOnce() -> bool + Send>;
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
            wire::HostEvent::AppRequestWithdrawn { request } => {
                let asked = match lock(&self.open).get_mut(&request) {
                    Some(Open::Asked {
                        asked, withdraw, ..
                    }) => withdraw.take().map(|withdraw| (*asked, withdraw)),
                    _ => None,
                };
                if let Some((asked, withdraw)) = asked {
                    self.requests.page_went(asked);
                    withdraw();
                }
            }
            wire::HostEvent::FileActivity {
                activity,
                outcome,
                request: Some(request),
            } => {
                let open = lock(&self.open).remove(&request);
                match open {
                    Some(Open::Asked {
                        asked,
                        withdraw,
                        ended,
                    }) => {
                        if withdraw.is_some_and(|withdraw| withdraw()) {
                            self.requests.report(&tab, activity, outcome, Some(asked));
                        } else {
                            let _ = ended.send((activity, outcome));
                        }
                    }
                    // Its tab may have closed since.
                    Some(Open::Saving { tab, asked }) => {
                        (self.requests).report(&tab, activity, outcome, Some(asked));
                    }
                    // The answer it crossed said how it ended.
                    None => {}
                }
            }
            wire::HostEvent::FileActivity {
                activity, outcome, ..
            } if known => self.requests.report(&tab, activity, outcome, None),
            _ => {}
        }
    }

    fn wait(&self, request: u64, tab: TabId, mut decision: AppDecision) {
        let (ended, end) = oneshot::channel();
        let withdraw = decision.take_withdraw();
        let asked = decision.request();
        let open = Open::Asked {
            asked,
            withdraw,
            ended,
        };
        lock(&self.open).insert(request, open);
        let (open, host) = (self.open.clone(), self.host.clone());
        let requests = self.requests.clone();
        tokio::spawn(async move {
            let answer = decision.wait().await.unwrap_or(wire::AppAnswer::Refuse);
            let saves = matches!(answer, wire::AppAnswer::Save { .. });
            let waits = {
                let mut open = lock(&open);
                let waits = open.remove(&request).is_some();
                if waits && saves {
                    let tab = tab.clone();
                    open.insert(request, Open::Saving { tab, asked });
                }
                waits
            };
            if waits {
                host.answer(request, answer);
            } else if saves {
                // The download, or its host, ended just as the yes came.
                let (activity, outcome) = end.await.unwrap_or(FAILED);
                requests.report(&tab, activity, outcome, Some(asked));
            }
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
        let open = std::mem::take(&mut *lock(&self.open));
        for open in open.into_values() {
            match open {
                Open::Asked { withdraw, .. } => {
                    if let Some(withdraw) = withdraw {
                        withdraw();
                    }
                }
                // The host's downloads end with it.
                Open::Saving { tab, asked } => {
                    let (activity, outcome) = FAILED;
                    (self.requests).report(&tab, activity, outcome, Some(asked));
                }
            }
        }
    }
}

const FAILED: Word = (wire::FileActivity::Download, wire::FileOutcome::Failed);
