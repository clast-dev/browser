use std::ptr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_sdk::{Client, Endpoint, Tab};
use clast_browser_view::AppKitHost;
use dispatch2::{
    _dispatch_source_type_memorypressure, DispatchObject, DispatchQueue, DispatchRetained,
    DispatchSource, dispatch_source_memorypressure_flags_t as Pressure,
};
use tokio::{sync::Notify, task::JoinHandle};

use crate::sleep::{has_open_note, local};

pub(super) fn timeout() -> Duration {
    let seconds = std::env::var("CLAST_BROWSER_TAB_IDLE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(660);
    Duration::from_secs(seconds)
}

pub(super) struct MemoryPressure(DispatchRetained<DispatchSource>);

impl MemoryPressure {
    pub(super) fn new(signal: Arc<Notify>) -> Self {
        let mask = (Pressure::DISPATCH_MEMORYPRESSURE_WARN.0
            | Pressure::DISPATCH_MEMORYPRESSURE_CRITICAL.0) as usize;
        let handler = RcBlock::new(move || signal.notify_one());
        // SAFETY: This source type requires handle 0. Dispatch copies the
        // block, whose only capture is a thread-safe notification.
        let source = unsafe {
            let source = DispatchSource::new(
                ptr::addr_of!(_dispatch_source_type_memorypressure).cast_mut(),
                0,
                mask,
                Some(DispatchQueue::main()),
            );
            source.set_event_handler_with_block(RcBlock::as_ptr(&handler));
            source.activate();
            source
        };
        Self(source)
    }
}

impl Drop for MemoryPressure {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) struct Sweep {
    cancelled: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Sweep {
    pub(super) fn start(
        endpoint: &Endpoint,
        token: &str,
        host: &Arc<AppKitHost>,
        candidates: Vec<Tab>,
        found_idle: Instant,
    ) -> Option<Self> {
        let host = host.clone();
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|tab| host.last_look(tab).is_none())
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let socket = endpoint.socket.clone();
        let token = token.to_owned();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopped = cancelled.clone();
        let task = tokio::spawn(async move {
            let Ok(mut client) = Client::connect(socket, &token).await else {
                return;
            };
            for tab in candidates {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                // Drafts do not emit NoteChanged. Read the service's current
                // notes before each attempt, including drafts.
                let Ok(notes) = client.notes().list_notes(true).await else {
                    break;
                };
                if !has_open_note(&notes, &tab) {
                    let stopped = stopped.clone();
                    let _ = host
                        .sleep_if_idle(&tab, found_idle, move |url| {
                            !local(url) && !stopped.load(Ordering::Relaxed)
                        })
                        .await;
                }
            }
        });
        Some(Self { cancelled, task })
    }

    pub(super) async fn wait(sweep: Option<&mut Self>) {
        if let Some(sweep) = sweep {
            let _ = (&mut sweep.task).await;
        }
    }
}

impl Drop for Sweep {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}
