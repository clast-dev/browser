//! The profile host role: the app whose windows share the person's one
//! browser profile registers once with the owner token (`attach_profile`)
//! and holds the role for its connection's lifetime. The SDK against a
//! running service with the fake engine.

use std::path::PathBuf;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_sdk::{Client, ErrorCode, ProfileHost};
use clast_browser_service::Service;
use tokio::time::timeout;

struct Running {
    socket: PathBuf,
    owner: String,
    files: PathBuf,
    _dir: tempfile::TempDir,
}

async fn start() -> Running {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let files = dir.path().join("files");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, files.clone());
    tokio::spawn(service.serve(listener));
    Running {
        socket,
        owner,
        files,
        _dir: dir,
    }
}

impl Running {
    async fn owner(&self) -> Client {
        Client::connect(&self.socket, &self.owner).await.unwrap()
    }
}

#[tokio::test]
async fn the_owner_attaches_once_and_a_second_attach_is_refused() {
    let service = start().await;
    let host = ProfileHost::attach(service.owner().await).await.unwrap();
    assert_eq!(host.store().len(), 32);

    let second = ProfileHost::attach(service.owner().await)
        .await
        .err()
        .unwrap();
    assert_eq!(second.code(), Some(ErrorCode::HostTaken), "{second}");
    assert!(second.to_string().contains("profile"), "{second}");
}

#[tokio::test]
async fn a_workspace_token_cannot_attach() {
    let service = start().await;
    let grant = service.owner().await.create_workspace().await.unwrap();
    let workspace = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let denied = ProfileHost::attach(workspace).await.err().unwrap();
    assert_eq!(denied.code(), Some(ErrorCode::Forbidden), "{denied}");

    // The refusal registered nothing: the owner still attaches.
    ProfileHost::attach(service.owner().await).await.unwrap();
}

#[tokio::test]
async fn the_role_frees_when_the_host_connection_closes() {
    let service = start().await;
    let host = ProfileHost::attach(service.owner().await).await.unwrap();
    drop(host);
    // The service notices the hang up on its own schedule.
    timeout(Duration::from_secs(5), async {
        loop {
            match ProfileHost::attach(service.owner().await).await {
                Ok(_) => break,
                Err(e) => {
                    assert_eq!(e.code(), Some(ErrorCode::HostTaken), "{e}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    })
    .await
    .expect("a closed profile host frees the role");
}

#[tokio::test]
async fn the_profile_store_keeps_its_name_across_registrations() {
    let service = start().await;
    let first = ProfileHost::attach(service.owner().await).await.unwrap();
    let store = first.store().to_owned();
    drop(first);
    assert_eq!(
        std::fs::read_to_string(service.files.join("profile-store"))
            .unwrap()
            .trim(),
        store
    );
    let again = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(host) = ProfileHost::attach(service.owner().await).await {
                break host;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(again.store(), store);
}

#[tokio::test]
async fn a_registered_host_stays_registered_while_workspaces_come_and_go() {
    let service = start().await;
    let _host = ProfileHost::attach(service.owner().await).await.unwrap();
    // Workspaces ending, or none existing, never release the role.
    let mut owner = service.owner().await;
    let grant = owner.create_workspace().await.unwrap();
    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    ws.open_tab(None).await.unwrap();
    for session in owner.browser().list_sessions().await.unwrap() {
        owner.browser().end_session(&session.id).await.unwrap();
    }
    let refused = ProfileHost::attach(service.owner().await)
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code(), Some(ErrorCode::HostTaken), "{refused}");
}

/// Concurrent first attaches: the one that becomes the host is the one whose
/// store name is kept, and a refused attach writes no name of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_attaches_keep_the_winners_store_name() {
    for _ in 0..20 {
        let service = start().await;
        let mut attaches = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let client = service.owner().await;
            attaches.spawn(async move { ProfileHost::attach(client).await });
        }
        let results = attaches.join_all().await;
        let mut hosts = results.into_iter().filter_map(Result::ok);
        let host = hosts.next().expect("one attach wins");
        assert!(hosts.next().is_none(), "only one host");
        let kept = std::fs::read_to_string(service.files.join("profile-store")).unwrap();
        assert_eq!(kept.trim(), host.store());
    }
}
