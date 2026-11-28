//! The app as the host of WebKit workspaces nobody watches (#23). The
//! service hands each one's host token over the one-instance socket
//! ([`Request::Host`](crate::instance::Request::Host)); the app attaches and
//! parks every view in its backstage window, so the pages keep running with
//! no window the person sees. The host lasts until the service ends the
//! workspace.
//!
//! A workspace's cookies and site storage live in the persistent WebKit
//! store the service names with it, so the next app to host it, after this
//! one quit, finds them. The store goes when the service ends the
//! workspace: here once the host connection closes, or by
//! [`Request::Forget`](crate::instance::Request::Forget) when no app hosted
//! it then.

use clast_browser_sdk::{Endpoint, Error};
use clast_browser_view::{AppKitHost, StoreId, ViewEvent};
use gpui::App;
use objc2::MainThreadMarker;
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;

/// Hosts the WebKit workspace whose host token is `token`, with its site
/// data in persistent store `store` when given.
pub(super) fn host(
    cx: &mut App,
    runtime: &Handle,
    endpoint: Result<Endpoint, Error>,
    token: &str,
    store: Option<&str>,
) {
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("clast-browser-shell: cannot host a WebKit workspace: {error}");
            return;
        }
    };
    let store = store.and_then(StoreId::parse);
    let mtm = MainThreadMarker::new().expect("the shell app runs on the main thread");
    let connect = runtime.spawn(AppKitHost::connect_in_store(
        mtm,
        &endpoint.socket,
        token,
        endpoint.state_dir.as_deref(),
        store,
    ));
    let runtime = runtime.clone();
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
                // disposes of its views, and then its store goes.
                Err(RecvError::Closed) => break,
            }
        }
        drop(host);
        if let Some(store) = store {
            remove(&runtime, mtm, store).await;
        }
    })
    .detach();
}

/// Deletes persistent store `store`, whose workspace the service ended.
pub(super) fn forget(cx: &mut App, runtime: &Handle, store: &str) {
    let Some(store) = StoreId::parse(store) else {
        return;
    };
    let runtime = runtime.clone();
    let mtm = MainThreadMarker::new().expect("the shell app runs on the main thread");
    cx.spawn(async move |_| remove(&runtime, mtm, store).await)
        .detach();
}

async fn remove(runtime: &Handle, mtm: MainThreadMarker, store: StoreId) {
    match runtime.spawn(AppKitHost::remove_store(mtm, store)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            eprintln!("clast-browser-shell: cannot delete a WebKit workspace's data: {error}");
        }
        Err(_) => {}
    }
}
