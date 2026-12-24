use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use clast_browser_kit::sleep::KeepAwake;
use clast_browser_kit::tabs::{HostFuture, Load, MaySleep, PageHost};
use clast_browser_sdk::{Client, Endpoint, Result, Tab};
use clast_browser_view::{AppKitHost, ViewNavigation};
use dispatch2::{
    _dispatch_source_type_memorypressure, DispatchObject, DispatchQueue, DispatchRetained,
    DispatchSource, dispatch_source_memorypressure_flags_t as Pressure,
};
use tokio::sync::Notify;

use crate::notes::has_open_note;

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

/// Keeps a tab with an open note awake, on a connection of its own.
pub(super) struct OpenNotes {
    socket: PathBuf,
    token: String,
    client: Option<Client>,
}

impl OpenNotes {
    pub(super) fn new(endpoint: &Endpoint) -> Self {
        Self {
            socket: endpoint.socket.clone(),
            token: endpoint.host_token.clone().unwrap_or_default(),
            client: None,
        }
    }
}

impl KeepAwake for OpenNotes {
    async fn keeps(&mut self, tab: &Tab) -> Result<bool> {
        let client = match &mut self.client {
            Some(client) => client,
            none => none.insert(Client::connect(&self.socket, &self.token).await?),
        };
        // Drafts do not emit NoteChanged, so this reads the service's
        // current notes, including drafts.
        Ok(has_open_note(&client.notes().list_notes(true).await?, tab))
    }
}

/// The window's WebKit views, as the kit drives them.
pub(super) struct NativePages(pub(super) Arc<AppKitHost>);

impl PageHost for NativePages {
    fn asleep(&self, tab: &Tab) -> bool {
        self.0.last_look(tab).is_some()
    }

    fn navigate<'a>(
        &'a self,
        tab: &'a Tab,
        load: Load,
    ) -> HostFuture<'a, std::result::Result<(), String>> {
        let action = match load {
            Load::Address(url) => ViewNavigation::Address(url),
            Load::Back => ViewNavigation::Back,
            Load::Forward => ViewNavigation::Forward,
            Load::Reload => ViewNavigation::Reload,
        };
        Box::pin(async move {
            self.0
                .navigate_view(tab, action)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn sleep_if_idle<'a>(
        &'a self,
        tab: &'a Tab,
        found_idle: Instant,
        may_sleep: MaySleep,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.0.sleep_if_idle(tab, found_idle, may_sleep).await;
        })
    }
}
