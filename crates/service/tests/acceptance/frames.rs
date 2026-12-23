//! A page's frames through the service: what a scope keeps of them, and who
//! may act in them.

use clast_browser_sdk::{
    Client, ErrorCode, SnapshotScope, Step, Target, WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, journaling, journaling_service, ref_of};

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
                    true => format!(
                        "<title>Frame</title><h1>In a frame</h1><form class=framed>{field}</form>\
                         <button data-testid=go>Pay now</button>"
                    ),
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
    let pay = ref_of(text, "- button \"Pay now\"");
    assert_eq!(
        *text,
        format!(
            "- textbox \"Name\" [ref={page_field}]\n- Iframe \"Pay\" [frame=http://localhost:{port}]\n  \
             - textbox \"Name\" [ref={framed_field}]\n  - button \"Pay now\" [ref={pay}]\n"
        )
    );
    assert_eq!(controls.omitted, total - 4);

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
    assert!(
        found.path.iter().any(|p| p == "form.framed"),
        "{:?}",
        found.path
    );

    // Marked as the frame's content, not the page's.
    assert_eq!(found.origin, format!("http://localhost:{port}"));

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

/// A saved step names no frame: it finds the page's own elements only, and
/// one recorded in a frame does not save.
#[tokio::test]
async fn an_extract_names_the_document_it_read() {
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
    let (page, frame) = (
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
    );
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let extract = |target| Step::Extract { target };
    let report = agent
        .automation()
        .workflow(
            &tab,
            vec![
                extract(Target::Ref(ref_of(&text, "\"Pay now\""))),
                extract(Target::Selector("body".into())),
            ],
        )
        .await
        .unwrap();
    let read: Vec<_> = (report.extracted.iter())
        .map(|x| (x.text.origin.as_str(), x.text.text.as_str()))
        .collect();
    assert_eq!(read[0], (frame.as_str(), "Pay now"), "{report:?}");
    // The page's own text, without that of its frames.
    let (origin, own) = read[1];
    assert_eq!(origin, page);
    assert!(own.contains("Name") && !own.contains("Pay now"), "{own}");
}

#[tokio::test]
async fn a_saved_workflow_never_acts_in_a_frame() {
    let (service, port) = (journaling_service().await, serve().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let tab = agent
        .open_tab(Some(&format!("http://127.0.0.1:{port}/")))
        .await
        .unwrap();
    let file = serde_json::json!({
        "version": 1, "name": "pay",
        "source": {"session": "w1", "from": "a", "to": "b"},
        "variables": [], "secrets": [],
        "steps": [{"step": "click", "candidates": [{"role": "button", "name": "Pay now"}]}]
    });
    let dir = service.state.path().join("state/workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pay.json"), serde_json::to_vec(&file).unwrap()).unwrap();
    let report = owner
        .automation()
        .run_saved(
            &session,
            Some(&tab),
            "pay",
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    let failed = report.failed.clone().unwrap();
    assert_eq!(failed.error.code, ErrorCode::NoMatch, "{report:?}");

    // Through a part of the snapshot too, which has no frame element.
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let pay = ref_of(&text, "\"Pay now\"");
    let part = SnapshotScope {
        root: Some(Target::Ref(pay.clone())),
        ..Default::default()
    };
    let part = agent
        .snapshot_scoped(&tab, part)
        .await
        .unwrap()
        .content
        .text;
    let top = format!("- button \"Pay now\" [in frame=http://localhost:{port}]");
    assert!(part.starts_with(&top), "{part}");
    agent.click(&tab, &pay).await.unwrap();
    // The journal writes a moment later.
    let click = loop {
        let (events, _) = owner
            .automation()
            .journal_show(&session, None)
            .await
            .unwrap();
        if let Some(click) = events.into_iter().find(|e| e.op == "click") {
            break click;
        }
    };
    let target = click.target.unwrap();
    assert_eq!(target.name.as_deref(), Some("Pay now"));
    assert_eq!(target.frame, Some(format!("http://localhost:{port}")));
    let saved = owner
        .automation()
        .journal_save(&session, &click.id, &click.id, "framed", false)
        .await
        .unwrap_err();
    assert!(saved.to_string().contains("inside a frame"), "{saved}");
}
