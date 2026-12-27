//! What the pages of a hosted workspace want to save and to read (#533). The
//! host names each request with a number of its own, and the workspace's
//! apps answer it as they do for a browser of the service.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use clast_browser_engine::{AppDecision, AppRequests, AppState, Capability, Moment, TabId};
use clast_browser_protocol as wire;
use tokio::sync::mpsc;

use crate::{HostSession, Shared, Waiter};

enum Open {
    Asked(mpsc::UnboundedSender<End>),
    /// An app said where the download goes, in the broker's request `asked`.
    Saving {
        tab: TabId,
        asked: u64,
    },
}

/// What a host says of a request before it has the answer.
enum End {
    /// Its page went.
    Left,
    /// What became of the download.
    Word(Word),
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
            wire::HostEvent::AppRequestWithdrawn { request } => {
                if let Some(Open::Asked(ends)) = lock(&self.open).get(&request) {
                    let _ = ends.send(End::Left);
                }
            }
            wire::HostEvent::FileActivity {
                activity,
                outcome,
                request: Some(request),
            } => {
                let open = lock(&self.open).remove(&request);
                match open {
                    Some(Open::Asked(ends)) => {
                        let _ = ends.send(End::Word((activity, outcome)));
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
        let (ends, mut ended) = mpsc::unbounded_channel();
        lock(&self.open).insert(request, Open::Asked(ends));
        let (open, host) = (self.open.clone(), self.host.clone());
        let requests = self.requests.clone();
        tokio::spawn(async move {
            let asked = decision.request();
            let word = loop {
                tokio::select! {
                    answer = decision.wait() => {
                        let answer = answer.unwrap_or(wire::AppAnswer::Refuse);
                        let saves = matches!(answer, wire::AppAnswer::Save { .. });
                        {
                            let mut open = lock(&open);
                            if open.remove(&request).is_some() {
                                if saves {
                                    open.insert(request, Open::Saving { tab, asked });
                                }
                                drop(open);
                                return host.answer(request, answer);
                            }
                        }
                        if !saves {
                            return;
                        }
                        // The host ended it just as the yes came.
                        break loop {
                            match ended.recv().await {
                                Some(End::Left) => {}
                                Some(End::Word(word)) => break word,
                                None => break FAILED,
                            }
                        };
                    }
                    end = ended.recv() => {
                        let withdrawn = decision.withdraw();
                        let word = match end {
                            // A question without an answer is now a no.
                            Some(End::Left) => continue,
                            Some(End::Word(word)) => Some(word),
                            // The host is gone.
                            None => None,
                        };
                        if withdrawn {
                            if let Some((activity, outcome)) = word {
                                requests.report(&tab, activity, outcome, None);
                            }
                            return;
                        }
                        let answer = decision.wait().await;
                        if !matches!(answer, Some(wire::AppAnswer::Save { .. })) {
                            return;
                        }
                        break word.unwrap_or(FAILED);
                    }
                }
            };
            // The app that said yes hears how the download ended.
            let (activity, outcome) = word;
            requests.report(&tab, activity, outcome, Some(asked));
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
