//! Self-signed certificates in private test workspaces (#621), over the SDK.

use clast_browser_sdk::{
    Client, Error, ErrorCode, NetworkFilter, WorkspaceEngine, WorkspaceOptions,
};

use super::Service;

#[path = "../../../../tests/support/https.rs"]
pub(super) mod https;

const REFUSED: &str = "ERR_CERT_AUTHORITY_INVALID";

pub(super) async fn private(service: &Service) -> Client {
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test();
    let grant = owner.create_workspace_on(options).await.unwrap();
    Client::connect(&service.socket, &grant.token)
        .await
        .unwrap()
}

fn code(error: Error) -> ErrorCode {
    match error {
        Error::Service(body) => body.code,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_private_test_workspace_accepts_one_local_hosts_certificate() {
    let (service, port, other_port) = (
        Service::start().await,
        https::serve().await,
        https::serve().await,
    );
    let ours = format!("https://localhost:{port}/");
    let other = format!("https://127.0.0.1:{other_port}/");
    let mut ws = private(&service).await;
    let mut beside = private(&service).await;
    let tab = ws.open_tab(None).await.unwrap();
    for url in [&ours, &other] {
        let why = ws.navigate(&tab, url).await.unwrap_err().to_string();
        assert!(why.contains(REFUSED), "{why}");
    }

    let added = ws.automation().add_certificate_host("localhost").await;
    assert_eq!(added.unwrap().hosts, ["localhost"]);
    ws.navigate(&tab, &ours).await.unwrap();
    assert_eq!(ws.tab_info(&tab).await.unwrap().title.text, "Secure");
    let redirect = format!("{ours}to?{other}");
    let why = ws.navigate(&tab, &redirect).await.unwrap_err().to_string();
    assert!(why.contains(REFUSED), "{why}");
    let log = ws
        .inspect()
        .network(&tab, NetworkFilter::default())
        .await
        .unwrap();
    let last = log.requests.last().unwrap();
    assert_eq!(last.url, other);
    assert!(last.failure.as_deref().unwrap().contains(REFUSED));

    for host in ["*", "*.localhost", "192.168.1.4", "https://localhost"] {
        let refused = ws.automation().add_certificate_host(host).await;
        assert_eq!(code(refused.unwrap_err()), ErrorCode::BadRequest, "{host}");
    }

    let mut later = private(&service).await;
    for client in [&mut beside, &mut later] {
        let hosts = client.automation().list_certificate_hosts().await.unwrap();
        assert!(hosts.hosts.is_empty());
        let why = client.open_tab(Some(&ours)).await.unwrap_err().to_string();
        assert!(why.contains(REFUSED), "{why}");
    }

    let left = ws.automation().remove_certificate_hosts(None).await;
    assert!(left.unwrap().hosts.is_empty());
    let why = ws.navigate(&tab, &ours).await.unwrap_err().to_string();
    assert!(why.contains(REFUSED), "{why}");
}

#[tokio::test]
async fn an_ordinary_workspace_accepts_no_certificates() {
    let service = Service::start().await;
    let mut ws = service.workspace().await;
    let refusals = [
        ws.automation().add_certificate_host("localhost").await,
        ws.automation().remove_certificate_hosts(None).await,
        ws.automation().list_certificate_hosts().await,
    ];
    for refusal in refusals {
        assert_eq!(code(refusal.unwrap_err()), ErrorCode::Forbidden);
    }
}
