//! The app as the host of WebKit workspaces nobody watches (#23). The
//! service hands each one's host token over the one-instance socket
//! ([`Request::Host`](crate::instance::Request::Host)); the app attaches and
//! parks every view in its backstage window, so the pages keep running with
//! no window the person sees. The host lasts until the service ends the
//! workspace. A window that watches one of the tabs mounts its live view
//! in the page area and parks it again afterwards (`show`).
//!
//! A workspace's cookies and site storage live in the persistent WebKit
//! store the service names with it, so the next app to host it, after this
//! one quit, finds them. The store goes only when the service ends the
//! workspace and says so
//! ([`Request::Forget`](crate::instance::Request::Forget)): a closed host
//! connection may also be a host the service dropped for missing a
//! deadline, whose workspace it hands to an app again.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use clast_browser_sdk::{Endpoint, Error};
use clast_browser_view::{AppKitHost, StoreId, ViewEvent};
use gpui::App;
use objc2::MainThreadMarker;
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;

use crate::instance::Removal;

/// Hosts the WebKit workspace whose host token is `token`, with its site
/// data in persistent store `store` when given: what the app does with the
/// service's [`Request::Host`](crate::instance::Request::Host).
pub fn host(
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
    let connect = runtime.spawn(AppKitHost::connect_for_agents(
        mtm,
        &endpoint.socket,
        token,
        endpoint.state_dir.as_deref(),
        store,
    ));
    let (socket, token, runtime) = (endpoint.socket, token.to_owned(), runtime.clone());
    cx.spawn(async move |cx| {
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
        let workspace = host.workspace().map(str::to_owned);
        let backstage = Rc::new(Backstage {
            host: Rc::new(host),
            socket,
            token,
            runtime,
        });
        if let Some(id) = &workspace {
            cx.update(|cx| {
                cx.default_global::<Backstaged>()
                    .0
                    .insert(id.clone(), backstage.clone());
                cx.refresh_windows();
            });
        }
        loop {
            match events.recv().await {
                // A window showing the tab mounts the new view on refresh.
                Ok(ViewEvent::Ready(tab)) => {
                    if let Err(error) = backstage.host.park(&tab) {
                        eprintln!("clast-browser-shell: cannot park tab {}: {error}", tab.0);
                    }
                    cx.update(|cx| cx.refresh_windows());
                }
                // Missed `Ready` events: park whatever view they named.
                Err(RecvError::Lagged(_)) => {
                    if let Err(error) = backstage.host.park_unmounted() {
                        eprintln!("clast-browser-shell: cannot park missed tabs: {error}");
                    }
                }
                Ok(_) => {}
                // The service ended the workspace or dropped this host;
                // dropping the host disposes of its views.
                Err(RecvError::Closed) => break,
            }
        }
        if let Some(id) = workspace {
            cx.update(|cx| {
                let hosts = &mut cx.default_global::<Backstaged>().0;
                if hosts
                    .get(&id)
                    .is_some_and(|known| Rc::ptr_eq(known, &backstage))
                {
                    hosts.remove(&id);
                }
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

/// The workspaces this app hosts out of sight, by id, which is their
/// session's: the sessions section offers their tabs, and watching one
/// mounts its live view in the window (`show`).
#[derive(Default)]
pub(super) struct Backstaged(HashMap<String, Rc<Backstage>>);

impl gpui::Global for Backstaged {}

pub(super) struct Backstage {
    pub(super) host: Rc<AppKitHost>,
    pub(super) socket: PathBuf,
    pub(super) token: String,
    pub(super) runtime: Handle,
}

/// The host of workspace `id`, when this app hosts it out of sight.
pub(super) fn backstaged(cx: &App, id: &str) -> Option<Rc<Backstage>> {
    cx.try_global::<Backstaged>()?.0.get(id).cloned()
}

/// Deletes persistent store `store`, whose workspace the service ended,
/// and reports through `removal` whether it is gone.
pub(super) fn forget(cx: &mut App, runtime: &Handle, store: &str, removal: Removal) {
    let Some(store) = StoreId::parse(store) else {
        return;
    };
    // Only the person's "Clear browsing data" removes the profile's data.
    if super::profile::is_profile_store(&store) {
        return;
    }
    let runtime = runtime.clone();
    let mtm = MainThreadMarker::new().expect("the shell app runs on the main thread");
    cx.spawn(async move |_| removal.done(remove(&runtime, mtm, store).await))
        .detach();
}

/// Whether the store is gone.
async fn remove(runtime: &Handle, mtm: MainThreadMarker, store: StoreId) -> bool {
    match runtime.spawn(AppKitHost::remove_store(mtm, store)).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            eprintln!("clast-browser-shell: cannot delete a WebKit workspace's data: {error}");
            false
        }
        Err(_) => false,
    }
}
