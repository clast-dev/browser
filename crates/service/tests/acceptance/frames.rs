//! A page's frames through the service: what a scope keeps of them, and who
//! may act in them.

use clast_browser_sdk::{
    Client, ErrorCode, SnapshotScope, Target, WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, ref_of};

/// Serves a page with a field and the same field in a frame of another site.
/// Answers the port.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let field = "<label>Name <input id=name></label>";
                let body = match request[..read].starts_with(b"GET /frame") {
                    true => format!("<title>Frame</title><h1>In a frame</h1>{field}"),
                    false => format!(
                        "<title>Page</title>{field}\
                         <iframe title=Ad srcdoc='<p>No control</p>'></iframe>\
                         <iframe title=Pay src='http://localhost:{port}/frame'></iframe>"
                    ),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn frames_follow_the_scope_and_the_tabs_access() {
    let (service, port) = (Service::start().await, serve().await);
    let connect = |token| Client::connect(&service.socket, token);
    let owner = service.owner_token();
    let grant = connect(&owner)
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = connect(&grant.token).await.unwrap();
    let tab = agent
        .open_tab(Some(&format!("http://127.0.0.1:{port}/")))
        .await
        .unwrap();
    let full = agent.snapshot(&tab).await.unwrap().content.text;
    let total = full.lines().count() as u64;

    let interactive = SnapshotScope {
        interactive: true,
        ..Default::default()
    };
    let controls = agent.snapshot_scoped(&tab, interactive).await.unwrap();
    let text = &controls.content.text;
    let page_field = ref_of(text, "- textbox \"Name\"");
    let framed_field = ref_of(text, "  - textbox \"Name\"");
    assert_eq!(
        *text,
        format!(
            "- textbox \"Name\" [ref={page_field}]\n- Iframe \"Pay\" [frame=http://localhost:{port}]\n  \
             - textbox \"Name\" [ref={framed_field}]\n"
        )
    );
    assert_eq!(controls.omitted, total - 3);

    let depth = |depth| SnapshotScope {
        depth: Some(depth),
        ..Default::default()
    };
    let shallow = agent.snapshot_scoped(&tab, depth(1)).await.unwrap();
    let text = &shallow.content.text;
    assert!(
        !text.contains("In a frame") && text.contains("- Iframe \"Pay\""),
        "{text}"
    );
    assert_eq!(shallow.omitted, total - text.lines().count() as u64);
    let first = SnapshotScope {
        max_items: Some(2),
        ..Default::default()
    };
    let first = agent.snapshot_scoped(&tab, first).await.unwrap();
    assert_eq!(first.content.text.lines().count(), 2);
    assert_eq!(first.omitted, total - 2);

    let target = || Target::Ref(framed_field.clone());
    let found = agent
        .inspect()
        .element(&tab, target(), None, None)
        .await
        .unwrap();
    assert!(found.html.contains("id=\"name\""), "{}", found.html);

    // A session without the tab, then the tab's own while a person drives.
    let mut other = service.workspace().await;
    let refused = [
        other.snapshot(&tab).await.map(drop),
        other
            .inspect()
            .element(&tab, target(), None, None)
            .await
            .map(drop),
        other.click(&tab, &framed_field).await,
        other.fill(&tab, &framed_field, "x").await.map(drop),
    ];
    for refused in refused {
        let code = refused.unwrap_err().code();
        assert_eq!(code, Some(ErrorCode::UnknownTab));
    }
    let mut person = connect(&grant.host_token).await.unwrap();
    person.browser().take_over(&tab).await.unwrap();
    for refused in [
        agent.click(&tab, &framed_field).await,
        agent.fill(&tab, &framed_field, "x").await.map(drop),
    ] {
        let code = refused.unwrap_err().code();
        assert_eq!(code, Some(ErrorCode::UnderHumanControl));
    }
    person.browser().hand_back(&tab).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(!text.contains(": \"x\""), "{text}");
}
