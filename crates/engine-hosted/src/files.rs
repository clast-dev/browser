//! What the pages of a hosted workspace want to save and to read (#533). The
//! host names each request with a number of its own, and the workspace's
//! apps answer it as they do for a browser of the service.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use clast_browser_engine::{AppDecision, AppRequests, AppState, Capability, TabId};
use clast_browser_protocol as wire;
use tokio::sync::oneshot;

use crate::{HostSession, Shared, Waiter};

enum Open {
    /// Dropped to withdraw it.
    Asked { _gone: oneshot::Sender<()> },
    /// An app said where the download goes, in the broker's request `asked`.
    Saving { tab: TabId, asked: u64 },
}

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
            } => {
                let asked = (known && want != wire::AppWant::Unknown)
                    .then(|| self.requests.request(&tab, origin, want, &[]))
                    .flatten();
                match asked {
                    Some(decision) => self.wait(request, tab, decision),
                    None => self.host.answer(request, wire::AppAnswer::Refuse),
                }
            }
            wire::HostEvent::AppRequestWithdrawn { request } => {
                let open = lock(&self.open).remove(&request);
                // It crossed with the answer.
                if let Some(Open::Saving { tab, asked }) = open {
                    failed(&*self.requests, &tab, asked);
                }
            }
            wire::HostEvent::FileActivity {
                activity,
                outcome,
                request,
            } => {
                let open = request.and_then(|request| lock(&self.open).remove(&request));
                match open {
                    // Its tab may have closed since.
                    Some(Open::Saving { tab, asked }) => {
                        (self.requests).report(&tab, activity, outcome, Some(asked));
                    }
                    _ if known => self.requests.report(&tab, activity, outcome, None),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn wait(&self, request: u64, tab: TabId, mut decision: AppDecision) {
        let (_gone, mut gone) = oneshot::channel();
        lock(&self.open).insert(request, Open::Asked { _gone });
        let (open, host) = (self.open.clone(), self.host.clone());
        let requests = self.requests.clone();
        tokio::spawn(async move {
            let answer = tokio::select! {
                answer = decision.wait() => answer,
                // An answer may have come just before.
                _ = &mut gone => match decision.withdraw() {
                    true => None,
                    false => decision.wait().await,
                },
            };
            let answer = answer.unwrap_or(wire::AppAnswer::Refuse);
            let saves = matches!(answer, wire::AppAnswer::Save { .. });
            let asked = decision.request();
            {
                let mut open = lock(&open);
                if open.remove(&request).is_none() {
                    drop(open);
                    if saves {
                        failed(&*requests, &tab, asked);
                    }
                    return;
                }
                if saves {
                    open.insert(request, Open::Saving { tab, asked });
                }
            }
            host.answer(request, answer);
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
                failed(&*self.requests, &tab, asked);
            }
        }
    }
}

/// The download an app said yes to in the broker's `request` is not where it wanted it.
fn failed(requests: &dyn AppRequests, tab: &TabId, request: u64) {
    let (activity, outcome) = (wire::FileActivity::Download, wire::FileOutcome::Failed);
    requests.report(tab, activity, outcome, Some(request));
}
