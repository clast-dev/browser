//! The app as the host of WebKit workspaces nobody watches (#23). The
//! service hands each one's host token over the one-instance socket
//! ([`Request::Host`](crate::instance::Request::Host)); the app attaches and
//! parks every view in its backstage window, so the pages keep running with
//! no window the person sees. The host lasts until the service ends the
//! workspace.

use clast_browser_sdk::{Endpoint, Error};
use clast_browser_view::{AppKitHost, ViewEvent};
use gpui::App;
use objc2::MainThreadMarker;
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;

/// Hosts the WebKit workspace whose host token is `token`.
pub(super) fn host(cx: &mut App, runtime: &Handle, endpoint: Result<Endpoint, Error>, token: &str) {
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("clast-browser-shell: cannot host a WebKit workspace: {error}");
            return;
        }
    };
    let mtm = MainThreadMarker::new().expect("the shell app runs on the main thread");
    let connect = runtime.spawn(AppKitHost::connect_with_state_dir(
        mtm,
        &endpoint.socket,
        token,
        endpoint.state_dir.as_deref(),
    ));
    cx.spawn(async move |_| {
        let mut host = match connect.await {
            Ok(Ok(host)) => host,
            Ok(Err(error)) => {
                eprintln!("clast-browser-shell: cannot host a WebKit workspace: {error}");
                return;
            }
            Err(_) => return,
        };
        let Some(mut events) = host.take_view_events() else {
            return;
        };
        loop {
            match events.recv().await {
                Ok(ViewEvent::Ready(tab)) => {
                    if let Err(error) = host.park(&tab) {
                        eprintln!("clast-browser-shell: cannot park tab {}: {error}", tab.0);
                    }
                }
                // Missed `Ready` events: park whatever view they named.
                Err(RecvError::Lagged(_)) => {
                    if let Err(error) = host.park_unmounted() {
                        eprintln!("clast-browser-shell: cannot park missed tabs: {error}");
                    }
                }
                Ok(_) => {}
                // The service ended the workspace; dropping the host
                // disposes of its views.
                Err(RecvError::Closed) => break,
            }
        }
    })
    .detach();
}
