//! #618 acceptance: SDK → socket → service → engine with the in-memory fake
//! engine, so the protocol, tokens and workspaces are tested without a
//! browser.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::DynEngine;
use clast_browser_engine_fake::{FAKE_BLOCKING_URL, FAKE_SNAPSHOT, FAKE_TITLE, FakeEngine};
use clast_browser_protocol::PROTOCOL_VERSION;
use clast_browser_sdk::{
    AnchorLookup, AppAnswer, AppHost, AppRequestEnd, AppWant, Bounds, BrowserMode, Client,
    CloseReason, ErrorCode, Event, Evidence, EvidenceKind, JoinRole, LoadState, NoteStatus, Notice,
    Op, ReceiptState, Role, SecretValue, Subscription, Tab, Target, Untrusted, WorkflowStep,
};
use clast_browser_service::Service;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

struct Running {
    socket: PathBuf,
    owner: String,
    _dir: tempfile::TempDir,
}

async fn start() -> Running {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner): (Arc<Service>, String) =
        Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.serve(listener));
    Running {
        socket,
        owner,
        _dir: dir,
    }
}

impl Running {
    async fn workspace(&self) -> Client {
        let grant = Client::connect(&self.socket, &self.owner)
            .await
            .unwrap()
            .create_workspace()
            .await
            .unwrap();
        Client::connect(&self.socket, &grant.token).await.unwrap()
    }
}

#[tokio::test]
async fn file_picker_without_an_app_tells_the_caller_and_leaves_the_tab_usable() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        ws.navigate(&tab, "http://fixture.test/file-picker")
            .await
            .unwrap();
        let notice = match ws.take_notice() {
            Some(notice) => notice,
            None => {
                ws.snapshot(&tab).await.unwrap();
                ws.take_notice().expect("file-picker refusal notice")
            }
        };
        assert!(clast_browser_sdk::describe_notice(&notice).contains("no app"));
        ws.snapshot(&tab).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn app_requests_are_scoped_and_only_the_first_valid_answer_wins() {
    let service = start().await;
    let socket = &service.socket;
    let mut owner = Client::connect(socket, &service.owner).await.unwrap();
    let ws = owner.create_workspace().await.unwrap();
    let other = owner.create_workspace().await.unwrap();
    let feature = owner
        .browser()
        .issue_grant(&ws.workspace, "Feature", JoinRole::Feature)
        .await
        .unwrap();
    let grant = owner
        .browser()
        .issue_grant(&ws.workspace, "App", JoinRole::App)
        .await
        .unwrap();
    let make = |token| Client::connect_negotiated(socket, token);
    for (token, session) in [
        (ws.token.as_str(), None),
        (feature.token.as_str(), None),
        (grant.token.as_str(), Some(other.workspace.as_str())),
        (service.owner.as_str(), None),
    ] {
        let error = AppHost::attach(make(token).await.unwrap(), session)
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), Some(ErrorCode::Forbidden), "{error}");
    }

    let mut agent = Client::connect(socket, &ws.token).await.unwrap();
    let primary = Client::connect(socket, &ws.host_token).await.unwrap();
    let mux = make(&grant.token).await.unwrap();
    let raw = mux.multiplex().expect("v4").clone();
    let mut primary = AppHost::attach(primary, None).await.unwrap();
    let mut competing = AppHost::attach(mux, Some(&ws.workspace)).await.unwrap();
    let mut stranger = AppHost::attach(make(&service.owner).await.unwrap(), Some(&other.workspace))
        .await
        .unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    let picker = "http://fixture.test/file-picker";
    agent.navigate(&tab, picker).await.unwrap();
    let read = |event| match event {
        Some(Event::AppRequested {
            request,
            tab: id,
            origin,
            want: AppWant::Files { multiple: false },
            ..
        }) => {
            assert_eq!(id, tab.0);
            assert_eq!(origin, "http://fixture.test");
            request
        }
        other => panic!("expected a file request, got {other:?}"),
    };
    let request = read(primary.next().await.unwrap());
    assert_eq!(read(competing.next().await.unwrap()), request);
    assert_eq!(
        stranger
            .answer(request, AppAnswer::Refuse)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::UnknownRequest)
    );
    let refused = raw.request(Op::ListTabs).await.unwrap().result.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden));
    let raw_agent = make(&ws.token).await.unwrap();
    let refused = raw_agent
        .multiplex()
        .unwrap()
        .request(Op::AnswerAppRequest {
            request,
            answer: AppAnswer::Refuse,
        })
        .await
        .unwrap()
        .result
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden));

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("chosen.txt");
    std::fs::write(&file, "chosen").unwrap();
    let chosen = SecretValue(file.to_str().unwrap().to_owned());
    for invalid in [
        AppAnswer::Save {
            path: chosen.clone(),
            replace: false,
        },
        AppAnswer::Files {
            paths: vec![SecretValue("relative.txt".into())],
        },
        AppAnswer::Files {
            paths: vec![SecretValue(dir.path().display().to_string())],
        },
        AppAnswer::Files {
            paths: vec![SecretValue(
                dir.path().join("missing.txt").display().to_string(),
            )],
        },
        AppAnswer::Files {
            paths: vec![chosen.clone(), chosen.clone()],
        },
    ] {
        let rejected = primary.answer(request, invalid).await.unwrap_err();
        assert_eq!(rejected.code(), Some(ErrorCode::BadRequest));
        assert!(!rejected.to_string().contains(dir.path().to_str().unwrap()));
    }
    // Nothing waits for the person, even while the answer is outstanding.
    agent.snapshot(&tab).await.unwrap();
    competing
        .answer(
            request,
            AppAnswer::Files {
                paths: vec![chosen],
            },
        )
        .await
        .unwrap();
    assert_eq!(
        primary
            .answer(request, AppAnswer::Refuse)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::UnknownRequest)
    );
    assert_eq!(
        primary.next().await.unwrap(),
        Some(Event::AppRequestEnded {
            request,
            reason: AppRequestEnd::Answered
        })
    );
    assert_eq!(
        competing.next().await.unwrap(),
        Some(Event::AppRequestEnded {
            request,
            reason: AppRequestEnd::Answered
        })
    );

    agent.navigate(&tab, picker).await.unwrap();
    let late = read(primary.next().await.unwrap());
    agent
        .navigate(&tab, "http://fixture.test/other")
        .await
        .unwrap();
    assert_eq!(
        primary.next().await.unwrap(),
        Some(Event::AppRequestEnded {
            request: late,
            reason: AppRequestEnd::Cancelled
        })
    );
    assert_eq!(
        primary
            .answer(late, AppAnswer::Refuse)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::UnknownRequest)
    );

    agent.navigate(&tab, picker).await.unwrap();
    let revoked = read(primary.next().await.unwrap());
    owner
        .browser()
        .revoke_grant(Some(&ws.workspace), &grant.grant)
        .await
        .unwrap();
    assert_eq!(
        primary.next().await.unwrap(),
        Some(Event::AppRequestEnded {
            request: revoked,
            reason: AppRequestEnd::Cancelled
        })
    );
    assert_eq!(
        primary
            .answer(revoked, AppAnswer::Refuse)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::UnknownRequest)
    );
}

#[tokio::test]
async fn app_download_metadata_is_safe_to_show() {
    let service = start().await;
    let mut owner = Client::connect(&service.socket, &service.owner)
        .await
        .unwrap();
    let ws = owner.create_workspace().await.unwrap();
    let mut app = AppHost::attach(owner, Some(&ws.workspace)).await.unwrap();
    let mut agent = Client::connect(&service.socket, &ws.token).await.unwrap();
    let tab = agent.open_tab(None).await.unwrap();
    agent
        .navigate(&tab, "http://fixture.test/download")
        .await
        .unwrap();
    let Some(Event::AppRequested {
        request,
        want: AppWant::Download {
            url,
            filename,
            size,
        },
        ..
    }) = app.next().await.unwrap()
    else {
        panic!("expected a download request");
    };
    assert!(!url.contains("example-secret"), "{url}");
    assert_eq!(filename, "..example.txt");
    assert_eq!(size, Some(5));
    app.answer(request, AppAnswer::Refuse).await.unwrap();
    agent.snapshot(&tab).await.unwrap();
    assert!(matches!(
        agent.take_notice(),
        Some(Notice::FileActivity {
            outcome: clast_browser_sdk::FileOutcome::Refused,
            ..
        })
    ));
}
#[tokio::test]
async fn a_valid_token_opens_a_tab_and_reads_its_snapshot() {
    let service = start().await;
    let mut ws = service.workspace().await;

    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    assert_eq!(snap.url, "http://fixture.test/a");
    assert_eq!(snap.content.text, FAKE_SNAPSHOT);
    assert_eq!(snap.content.origin, "http://fixture.test");
    assert_eq!(ws.tab_info(&tab).await.unwrap().title.text, FAKE_TITLE);
}

#[tokio::test]
async fn connections_without_a_valid_token_are_rejected() {
    let service = start().await;

    let err = Client::connect(&service.socket, "not-a-token")
        .await
        .err()
        .expect("wrong token connects");
    assert_eq!(err.code(), Some(ErrorCode::Unauthorized), "{err}");

    let err = Client::connect(&service.socket, "").await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::Unauthorized), "{err}");

    // A request without hello is refused and the connection closed.
    let mut raw = clast_browser_os::local::Stream::connect(&service.socket)
        .await
        .unwrap();
    raw.write_all(b"{\"type\":\"request\",\"id\":1,\"op\":{\"op\":\"create_workspace\"}}\n")
        .await
        .unwrap();
    let mut reply = String::new();
    raw.read_to_string(&mut reply).await.unwrap();
    assert!(reply.contains(r#""code":"unauthorized""#), "{reply}");
}

#[tokio::test]
async fn tokens_are_scoped_to_their_role() {
    let service = start().await;
    let mut owner = Client::connect(&service.socket, &service.owner)
        .await
        .unwrap();
    assert_eq!(owner.role(), &Role::Owner);
    let err = owner.open_tab(None).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");

    let mut ws = service.workspace().await;
    let err = ws.create_workspace().await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");
}

#[tokio::test]
async fn two_clients_get_separate_workspaces() {
    let service = start().await;
    let mut first = service.workspace().await;
    let mut second = service.workspace().await;
    assert!(matches!(first.role(), Role::Workspace { .. }));
    assert_ne!(first.role(), second.role());

    let tab = first.open_tab(Some("http://fixture.test/a")).await.unwrap();
    // The same tab id means nothing in the other workspace.
    let err = second.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab), "{err}");

    // The first client still reaches its own tab.
    first.snapshot(&tab).await.unwrap();
}

#[tokio::test]
async fn operations_the_engine_lacks_are_unsupported() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();
    let err = ws.click(&tab, "e1").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws.press(&tab, None, "Enter").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws.fill(&tab, "e1", "x").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws.inspect().console(&tab, None).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws
        .inspect()
        .request_details(&tab, "r1", None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let all = clast_browser_sdk::MessageFilter::default();
    let err = ws
        .inspect()
        .network_messages(&tab, "r1", all)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws
        .inspect()
        .scripts(&tab, Default::default())
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let target = Target::Selector("button".into());
    let err = ws
        .inspect()
        .element(&tab, target, None, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    // An engine-specific (`chromium.*`) operation on another engine.
    let err = ws.recording().chromium_trace_start(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws.recording().chromium_trace_stop(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws
        .recording()
        .chromium_record_start(&tab)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let err = ws.recording().chromium_record_stop(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
}

// #659: history and the page revision, through the whole SDK path.

#[tokio::test]
async fn every_committed_navigation_gets_a_new_revision() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let first = ws.tab_info(&tab).await.unwrap();
    assert!(!first.can_go_back && !first.can_go_forward, "{first:?}");
    assert_eq!(ws.snapshot(&tab).await.unwrap().revision, first.revision);

    ws.navigate(&tab, "http://fixture.test/b").await.unwrap();
    let second = ws.tab_info(&tab).await.unwrap();
    assert_ne!(second.revision, first.revision);
    assert!(second.can_go_back && !second.can_go_forward, "{second:?}");

    ws.back(&tab).await.unwrap();
    let back = ws.tab_info(&tab).await.unwrap();
    assert_eq!(back.url, "http://fixture.test/a");
    assert!(!back.can_go_back && back.can_go_forward, "{back:?}");
    let seen = [first.revision, second.revision];
    assert!(
        !seen.contains(&back.revision),
        "going back to a page is a new revision, never an old one"
    );

    ws.forward(&tab).await.unwrap();
    let forward = ws.tab_info(&tab).await.unwrap();
    assert_eq!(forward.url, "http://fixture.test/b");
    assert!(![first.revision, second.revision, back.revision].contains(&forward.revision));

    ws.reload(&tab).await.unwrap();
    let reloaded = ws.tab_info(&tab).await.unwrap();
    assert_eq!(reloaded.url, "http://fixture.test/b");
    assert_ne!(reloaded.revision, forward.revision);

    // Nothing is loading: stop changes nothing.
    ws.stop(&tab).await.unwrap();
    assert_eq!(ws.tab_info(&tab).await.unwrap().revision, reloaded.revision);
}

#[tokio::test]
async fn back_or_forward_without_a_page_there_fails_and_keeps_the_revision() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let before = ws.tab_info(&tab).await.unwrap().revision;

    let err = ws.back(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NavigationFailed), "{err}");
    let err = ws.forward(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NavigationFailed), "{err}");
    assert_eq!(ws.tab_info(&tab).await.unwrap().revision, before);
}

#[tokio::test]
async fn revisions_belong_to_their_tab() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let a = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let b = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let before = ws.tab_info(&b).await.unwrap().revision;
    ws.navigate(&a, "http://fixture.test/b").await.unwrap();
    assert_eq!(
        ws.tab_info(&b).await.unwrap().revision,
        before,
        "a navigation in one tab leaves another tab's revision alone"
    );
}

// Unauthenticated peers are bounded (review finding on 8a04322).

#[tokio::test]
async fn a_silent_peer_is_closed_after_the_handshake_deadline() {
    let service = start().await;
    let mut raw = clast_browser_os::local::Stream::connect(&service.socket)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let mut reply = String::new();
    raw.read_to_string(&mut reply).await.unwrap();
    assert!(reply.contains(r#""code":"unauthorized""#), "{reply}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[tokio::test]
async fn an_oversized_hello_is_refused_without_buffering_it() {
    let service = start().await;
    let mut raw = clast_browser_os::local::Stream::connect(&service.socket)
        .await
        .unwrap();
    // Exactly the 8 KiB cap without a newline: the service reads it all, so
    // closing leaves nothing unread (Linux resets a Unix socket that does).
    raw.write_all(&vec![b'x'; 8 << 10]).await.unwrap();
    let mut reply = String::new();
    let _ = raw.read_to_string(&mut reply).await;
    assert!(reply.contains(r#""code":"bad_request""#), "{reply}");
}

#[tokio::test]
async fn peers_beyond_the_handshake_limit_are_dropped() {
    let service = start().await;
    let mut idle = Vec::new();
    for _ in 0..64 {
        idle.push(
            clast_browser_os::local::Stream::connect(&service.socket)
                .await
                .unwrap(),
        );
    }
    // Give the accept loop time to admit all 64.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let mut extra = clast_browser_os::local::Stream::connect(&service.socket)
        .await
        .unwrap();
    let mut buf = Vec::new();
    let n = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        extra.read_to_end(&mut buf),
    )
    .await
    .expect("closed at once, not after the deadline")
    .unwrap_or(0);
    assert_eq!(n, 0, "the 65th peer gets nothing");

    // Once the idle peers go, valid clients get in again.
    drop(idle);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    service.workspace().await;
}

#[tokio::test]
async fn a_busy_workspace_does_not_hold_up_another() {
    let service = start().await;
    let mut busy = service.workspace().await;
    let mut other = service.workspace().await;

    let tab = busy.open_tab(None).await.unwrap();
    // Never finishes: workspace A stays inside an operation.
    let stuck = tokio::spawn(async move { busy.navigate(&tab, FAKE_BLOCKING_URL).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Workspace B is not behind A: no global operation lock.
    let progress = async {
        let tab = other.open_tab(Some("http://fixture.test/b")).await.unwrap();
        other.snapshot(&tab).await.unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), progress)
        .await
        .expect("workspace B waited for workspace A");
    assert!(!stuck.is_finished());
    stuck.abort();
}

#[tokio::test]
async fn a_cancelled_request_retires_the_connection() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();

    // The caller gives up on a request whose reply never comes.
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        ws.navigate(&tab, FAKE_BLOCKING_URL),
    )
    .await;
    assert!(cancelled.is_err());

    // The connection refuses to pair a later reply with the wrong request.
    // Without that, this call would read the cancelled reply, or wait for it.
    let err = tokio::time::timeout(std::time::Duration::from_secs(2), ws.snapshot(&tab))
        .await
        .expect("the client waited on the cancelled request's reply")
        .unwrap_err();
    assert!(err.to_string().contains("connect again"), "{err}");
}

#[tokio::test]
async fn a_request_ends_when_its_client_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut ws = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = ws.open_tab(None).await.unwrap();

    // Never finishes: the call stays in flight until something drops it.
    let stuck = tokio::time::timeout(
        Duration::from_millis(100),
        ws.navigate(&tab, FAKE_BLOCKING_URL),
    )
    .await;
    assert!(stuck.is_err());
    assert!(
        !service.exit_ignoring_sessions(Duration::ZERO).await,
        "call in flight"
    );

    drop(ws);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while !service.exit_ignoring_sessions(Duration::ZERO).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the call outlived its client"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A raw connection to a fresh service, authenticated as a new workspace.
async fn raw_workspace() -> (
    Arc<Service>,
    tokio::io::BufReader<clast_browser_os::local::Stream>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut raw = tokio::io::BufReader::new(
        clast_browser_os::local::Stream::connect(&socket)
            .await
            .unwrap(),
    );
    let hello = format!(
        "{{\"type\":\"hello\",\"protocol\":{PROTOCOL_VERSION},\"token\":\"{}\"}}\n",
        grant.token
    );
    raw.get_mut().write_all(hello.as_bytes()).await.unwrap();
    let mut welcome = String::new();
    raw.read_line(&mut welcome).await.unwrap();
    assert!(welcome.contains("welcome"), "{welcome}");
    (service, raw, dir)
}

#[tokio::test]
async fn pipelined_requests_are_answered_in_order() {
    let (_service, mut raw, _dir) = raw_workspace().await;
    let requests = concat!(
        r#"{"type":"request","id":1,"op":{"op":"open_tab","url":"http://fixture.test/a"}}"#,
        "\n",
        r#"{"type":"request","id":2,"op":{"op":"list_tabs"}}"#,
        "\n",
    );
    raw.get_mut().write_all(requests.as_bytes()).await.unwrap();
    for id in [1, 2] {
        let mut reply = String::new();
        raw.read_line(&mut reply).await.unwrap();
        assert!(reply.contains(&format!("\"id\":{id},")), "{reply}");
        assert!(!reply.contains("\"err\""), "{reply}");
    }
}

/// #820: an upload names file contents, never a path the service would
/// open: a request that gives a path instead is refused as malformed.
#[tokio::test]
async fn an_upload_with_a_path_instead_of_contents_is_refused() {
    let requests = [
        r#"{"type":"request","id":1,"op":{"op":"upload_start","path":"/etc/hosts","size":3}}"#,
        r#"{"type":"request","id":2,"op":{"op":"upload","tab":"t1","ref":"e1","path":"/etc/hosts"}}"#,
        r#"{"type":"request","id":3,"op":{"op":"upload","tab":"t1","ref":"e1","paths":["/etc/hosts"]}}"#,
    ];
    for request in requests {
        // A malformed request ends its connection.
        let (_service, mut raw, _dir) = raw_workspace().await;
        raw.get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        raw.read_line(&mut reply).await.unwrap();
        assert!(
            reply.contains(r#""code":"bad_request""#),
            "{request}: {reply}"
        );
    }
}

/// A byte of the next request does not end the watch for a hang-up (Codex
/// review on #639).
#[tokio::test]
async fn a_hang_up_after_pipelined_bytes_still_ends_the_request() {
    let (service, mut raw, _dir) = raw_workspace().await;
    let open = r#"{"type":"request","id":1,"op":{"op":"open_tab","url":null}}"#;
    raw.get_mut()
        .write_all(format!("{open}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    raw.read_line(&mut reply).await.unwrap();
    let block = format!(
        r#"{{"type":"request","id":2,"op":{{"op":"navigate","tab":"t1","url":"{FAKE_BLOCKING_URL}"}}}}"#
    );
    raw.get_mut()
        .write_all(format!("{block}\n{{").as_bytes())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !service.exit_ignoring_sessions(Duration::ZERO).await,
        "call in flight"
    );

    drop(raw);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while !service.exit_ignoring_sessions(Duration::ZERO).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the call outlived its client"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn tabs_are_listed_in_opening_order_and_closed_for_good() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let a = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let b = ws.open_tab(None).await.unwrap();

    let tabs = ws.list_tabs().await.unwrap();
    let listed: Vec<_> = tabs.iter().map(|t| (&t.tab, t.url.as_str())).collect();
    assert_eq!(listed, [(&a, "http://fixture.test/a"), (&b, "about:blank")]);
    assert_eq!(tabs[0].title.text, FAKE_TITLE);
    assert_eq!(tabs[0].title.origin, "http://fixture.test");

    ws.close_tab(&a).await.unwrap();
    let left: Vec<_> = ws
        .list_tabs()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.tab)
        .collect();
    assert_eq!(left, std::slice::from_ref(&b));
    for err in [
        ws.snapshot(&a).await.unwrap_err(),
        ws.close_tab(&a).await.unwrap_err(),
    ] {
        assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    }
    assert_eq!(ws.last_close_reason(), Some(CloseReason::Client));
    // A new tab never takes the closed tab's id.
    assert_ne!(ws.open_tab(None).await.unwrap(), a);
}

#[tokio::test]
async fn only_the_newest_64_closures_are_retained_in_close_order() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let mut open = Vec::new();
    for _ in 0..65 {
        let tab = ws.open_tab(None).await.unwrap();
        let identity = ws.last_identity().unwrap().clone();
        assert_eq!(identity.mode, BrowserMode::Headless);
        open.push((tab, identity));
    }
    for (tab, identity) in open.iter().rev() {
        ws.close_tab(tab).await.unwrap();
        assert_eq!(ws.last_identity(), Some(identity));
    }

    let oldest = &open.last().unwrap().0;
    let err = ws.tab_info(oldest).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab));
    assert_eq!(ws.last_close_reason(), None);
    assert_eq!(ws.last_identity().unwrap().incarnation, None);
    for (tab, identity) in &open[..64] {
        let err = ws.tab_info(tab).await.unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::TabClosed));
        assert_eq!(ws.last_close_reason(), Some(CloseReason::Client));
        assert_eq!(ws.last_identity(), Some(identity));
    }
}

#[tokio::test]
async fn a_workspace_cannot_list_or_close_another_workspaces_tabs() {
    let service = start().await;
    let mut first = service.workspace().await;
    let mut second = service.workspace().await;
    let tab = first.open_tab(None).await.unwrap();

    assert!(second.list_tabs().await.unwrap().is_empty());
    let err = second.close_tab(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab), "{err}");
    assert_eq!(first.list_tabs().await.unwrap().len(), 1);

    let mut owner = Client::connect(&service.socket, &service.owner)
        .await
        .unwrap();
    let err = owner.list_tabs().await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");
}

#[tokio::test]
async fn after_an_idle_exit_old_tab_ids_stay_retired() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = clast_browser_service::Config {
        files_dir: dir.path().join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(|| {
            Box::pin(async { Ok(DynEngine::new(FakeEngine)) })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    tokio::spawn(service.clone().serve(listener));
    let service_dir = Running {
        socket,
        owner,
        _dir: dir,
    };
    let mut ws = service_dir.workspace().await;
    let old = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();

    assert!(
        !service
            .exit_ignoring_sessions(Duration::from_secs(60))
            .await
    );
    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);
    assert!(
        !service.exit_ignoring_sessions(Duration::ZERO).await,
        "already gone"
    );

    let new = ws.open_tab(Some("http://fixture.test/b")).await.unwrap();
    assert_eq!(ws.take_notice(), Some(clast_browser_sdk::Notice::Restarted));
    assert_ne!(new, old, "the new browser's first tab has a new id");
    let err = ws.snapshot(&old).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    assert_eq!(ws.last_close_reason(), Some(CloseReason::BrowserExit));
    assert_eq!(
        ws.snapshot(&new).await.unwrap().url,
        "http://fixture.test/b"
    );

    // A second exit retires the second browser's ids too.
    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);
    let err = ws.snapshot(&new).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    assert_eq!(ws.last_close_reason(), Some(CloseReason::BrowserExit));
    assert_eq!(ws.take_notice(), Some(clast_browser_sdk::Notice::Restarted));
}

fn steps(json: serde_json::Value) -> Vec<WorkflowStep> {
    serde_json::from_value(json).unwrap()
}

/// #614: five steps in one call, then the evidence it captured.
#[tokio::test]
async fn a_workflow_runs_its_steps_in_one_call() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();

    let report = ws
        .automation()
        .workflow(
            &tab,
            steps(json!([
                { "step": "navigate", "url": "http://fixture.test/a" },
                { "step": "wait", "text": "Fake button" },
                { "step": "assert", "visible": { "selector": "button" } },
                { "step": "assert", "visible": { "ref": "e1" } },
                { "step": "assert", "text": "Fake page" },
            ])),
        )
        .await
        .unwrap();
    assert_eq!(report.passed, 5);
    assert_eq!(report.failed, None);
    assert_eq!(report.url.as_deref(), Some("http://fixture.test/a"));
    assert_eq!(report.title.unwrap().text, FAKE_TITLE);
    // The fake engine takes no screenshots, so a snapshot is all there is.
    let [handle] = &report.evidence[..] else {
        panic!("{:?}", report.evidence)
    };
    assert_eq!(handle.kind, EvidenceKind::Snapshot);
    match ws.automation().evidence(&handle.handle).await.unwrap() {
        Evidence::Snapshot(snap) => {
            assert_eq!(snap.url, "http://fixture.test/a");
            assert_eq!(snap.content.text, FAKE_SNAPSHOT);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_failing_step_stops_the_workflow_and_is_named() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();

    // Were the third step run, it would never finish.
    let report = ws
        .automation()
        .workflow(
            &tab,
            steps(json!([
                { "step": "assert", "text": "Fake button" },
                { "step": "assert", "text": "Not on the page" },
                { "step": "navigate", "url": FAKE_BLOCKING_URL },
            ])),
        )
        .await
        .unwrap();
    assert_eq!(report.passed, 1);
    let failed = report.failed.unwrap();
    assert_eq!(failed.step, 2);
    assert_eq!(failed.error.code, ErrorCode::AssertionFailed);
    assert!(
        failed.error.message.contains("Not on the page"),
        "{failed:?}"
    );
    assert_eq!(report.url.as_deref(), Some("http://fixture.test/a"));
    assert_eq!(
        report.evidence.len(),
        1,
        "evidence is captured on failure too"
    );

    let failed = |r: clast_browser_sdk::WorkflowReport| r.failed.unwrap().error.code;
    let wait = steps(json!([{ "step": "wait", "text": "never", "timeout_ms": 250 }]));
    let r = ws.automation().workflow(&tab, wait).await.unwrap();
    assert_eq!(failed(r), ErrorCode::Timeout);
    let hidden = steps(json!([{ "step": "assert", "visible": { "selector": "#none" } }]));
    let r = ws.automation().workflow(&tab, hidden).await.unwrap();
    assert_eq!(failed(r), ErrorCode::AssertionFailed);
    let broken = steps(json!([{ "step": "wait", "visible": { "selector": "a((" } }]));
    let r = ws.automation().workflow(&tab, broken).await.unwrap();
    assert_eq!(
        failed(r),
        ErrorCode::BadRequest,
        "a broken selector is no timeout"
    );
    // The fake engine cannot click: the step says so instead of the call.
    let click = steps(json!([{ "step": "click", "selector": "button" }]));
    let r = ws.automation().workflow(&tab, click).await.unwrap();
    assert_eq!(failed(r), ErrorCode::Unsupported);
}

/// #19: a running workflow keeps its session's tabs awake, even through a
/// sleep step; the fake engine reports every tab it is asked to freeze.
#[tokio::test]
async fn a_running_workflow_keeps_its_tabs_from_freezing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let running = Running {
        socket,
        owner,
        _dir: dir,
    };
    let mut ws = running.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();

    let sleep = steps(json!([{ "step": "sleep", "ms": 500 }]));
    let workflow =
        tokio::spawn(async move { ws.automation().workflow(&tab, sleep).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(service.freeze_idle_once(Duration::ZERO).await, 0);
    assert_eq!(workflow.await.unwrap().passed, 1);
    assert_eq!(service.freeze_idle_once(Duration::ZERO).await, 1);
}

#[tokio::test]
async fn a_malformed_workflow_runs_no_step() {
    let service = start().await;
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();

    let err = ws
        .automation()
        .workflow(&tab, steps(json!([])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
    let long = steps(json!([
        { "step": "navigate", "url": FAKE_BLOCKING_URL },
        { "step": "wait", "text": "x", "timeout_ms": 600_000 },
    ]));
    let err = ws.automation().workflow(&tab, long).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
    let err = ws
        .automation()
        .workflow(
            &Tab("t99".into()),
            steps(json!([{ "step": "assert", "text": "x" }])),
        )
        .await
        .unwrap();
    assert_eq!(err.failed.unwrap().error.code, ErrorCode::UnknownTab);
}

/// #614: evidence handles belong to one workspace and its browser context.
#[tokio::test]
async fn evidence_stays_in_its_workspace_and_expires_with_its_context() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = clast_browser_service::Config {
        files_dir: dir.path().join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(|| {
            Box::pin(async { Ok(DynEngine::new(FakeEngine)) })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    tokio::spawn(service.clone().serve(listener));
    let running = Running {
        socket,
        owner,
        _dir: dir,
    };
    let mut ws = running.workspace().await;
    let mut other = running.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let assert = steps(json!([{ "step": "assert", "text": "Fake" }]));
    let report = ws.automation().workflow(&tab, assert).await.unwrap();
    let handle = report.evidence[0].handle.clone();

    let err = other.automation().evidence(&handle).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownEvidence), "{err}");
    assert!(
        ws.automation().evidence(&handle).await.is_ok(),
        "the owner still has it"
    );

    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);
    let err = ws.automation().evidence(&handle).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownEvidence), "{err}");
    assert_eq!(ws.take_notice(), Some(clast_browser_sdk::Notice::Restarted));
}

// #658: event subscription.

/// A workspace's request connection and a subscribed one.
async fn subscribed(running: &Running) -> (Client, Subscription) {
    let grant = Client::connect(&running.socket, &running.owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let ws = Client::connect(&running.socket, &grant.token)
        .await
        .unwrap();
    let events = Client::connect(&running.socket, &grant.token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    (ws, events)
}

async fn next(events: &mut Subscription) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("an event in time")
        .unwrap()
        .expect("the stream is open")
}

/// The events of one fake page load, in order.
fn load(tab: &str, url: &str) -> Vec<Event> {
    let (tab, url) = (tab.to_owned(), url.to_owned());
    vec![
        Event::NavigationStarted {
            tab: tab.clone(),
            url: url.clone(),
        },
        Event::NavigationCommitted {
            tab: tab.clone(),
            url: url.clone(),
        },
        Event::LoadState {
            tab: tab.clone(),
            state: LoadState::Loading,
        },
        Event::TitleChanged {
            tab: tab.clone(),
            title: Untrusted {
                origin: "http://fixture.test".into(),
                nonce: String::new(),
                text: FAKE_TITLE.into(),
            },
            url,
        },
        Event::LoadState {
            tab: tab.clone(),
            state: LoadState::Interactive,
        },
        Event::LoadState {
            tab,
            state: LoadState::Complete,
        },
    ]
}

/// The nonce is the service's own; everything else is compared.
/// Also drops a tab open's session identity (#907), which every one carries.
fn without_nonce(mut e: Event) -> Event {
    if let Event::TitleChanged { title, .. } = &mut e {
        assert!(!title.nonce.is_empty());
        title.nonce.clear();
    }
    if let Event::TabOpened { identity, .. } = &mut e {
        assert!(identity.take().is_some(), "a tab open names its session");
    }
    e
}

#[tokio::test]
async fn a_subscriber_gets_its_tabs_events_in_order() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;

    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    ws.navigate(&tab, "http://fixture.test/b").await.unwrap();
    ws.close_tab(&tab).await.unwrap();

    let t = tab.0.as_str();
    let mut want = vec![Event::TabOpened {
        tab: t.into(),
        identity: None,
    }];
    want.extend(load(t, "http://fixture.test/a"));
    want.extend(load(t, "http://fixture.test/b"));
    want.push(Event::TabClosed { tab: t.into() });
    for want in want {
        assert_eq!(without_nonce(next(&mut events).await), want);
    }
}

/// #666: a pick's result is a tab event, in the workspace's own tab ids.
#[tokio::test]
async fn a_pick_ends_in_an_event_for_its_tab() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    for _ in 0..7 {
        next(&mut events).await;
    }

    ws.pick_start(&tab).await.unwrap();
    let want = Event::Picked {
        tab: tab.0.clone(),
        r#ref: "e1".into(),
        bounds: Bounds {
            x: 10.0,
            y: 20.0,
            width: 30.0,
            height: 40.0,
        },
        revision: snap.revision,
    };
    assert_eq!(next(&mut events).await, want);
    // Nothing runs now: a cancel sends nothing.
    ws.pick_cancel(&tab).await.unwrap();
}

#[tokio::test]
async fn a_saved_anchor_finds_a_current_ref_only_on_its_page() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;
    let tab = ws.open_tab(Some("http://FIXTURE.test:80")).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    assert_eq!(
        ws.anchors().picked(&tab, "e1").await.unwrap_err().code(),
        Some(ErrorCode::UnknownRef)
    );
    for _ in 0..7 {
        next(&mut events).await;
    }
    ws.pick_start(&tab).await.unwrap();
    let Event::Picked { r#ref, .. } = next(&mut events).await else {
        panic!("expected a pick");
    };
    let anchor = ws.anchors().picked(&tab, &r#ref).await.unwrap();

    let other = "http://fixture.test/?utm_source=other";
    ws.navigate(&tab, other).await.unwrap();
    assert_eq!(
        ws.anchors().lookup(&tab, &anchor).await.unwrap(),
        AnchorLookup::OtherPage { url: other.into() }
    );
    assert_eq!(
        ws.anchors().picked(&tab, &r#ref).await.unwrap_err().code(),
        Some(ErrorCode::UnknownRef)
    );

    ws.navigate(&tab, "http://fixture.test/#choices")
        .await
        .unwrap();
    let found = ws.anchors().lookup(&tab, &anchor).await.unwrap();
    let AnchorLookup::Found {
        r#ref: found_ref,
        revision,
    } = found
    else {
        panic!("expected a match, got {found:?}");
    };
    let now = ws.snapshot(&tab).await.unwrap();
    assert_ne!(found_ref, r#ref);
    assert!(now.content.text.contains(&format!("[ref={found_ref}]")));
    assert_eq!(revision, now.revision);
    assert_ne!(revision, snap.revision);
}

/// A cancel settles a running pick with an event, once; a start while one
/// runs is busy; a new document ends it too.
#[tokio::test]
async fn a_running_pick_settles_with_one_cancel_event() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;
    let tab = ws
        .open_tab(Some("http://fixture.test/pending"))
        .await
        .unwrap();
    for _ in 0..7 {
        next(&mut events).await;
    }
    let cancelled = Event::PickCancelled { tab: tab.0.clone() };

    ws.pick_start(&tab).await.unwrap();
    let busy = ws.pick_start(&tab).await.unwrap_err();
    assert_eq!(busy.code(), Some(ErrorCode::Busy), "{busy}");
    ws.pick_cancel(&tab).await.unwrap();
    ws.pick_cancel(&tab).await.unwrap();
    assert_eq!(next(&mut events).await, cancelled);

    ws.pick_start(&tab).await.unwrap();
    ws.navigate(&tab, "http://fixture.test/pending2")
        .await
        .unwrap();
    assert_eq!(next(&mut events).await, cancelled);
    // Nothing else was sent for the cancels in between.
    assert!(matches!(
        next(&mut events).await,
        Event::NavigationStarted { .. }
    ));
}

/// History moves send what the move was: a load of another document, or a
/// URL change within the shown one.
#[tokio::test]
async fn history_moves_send_load_or_url_events() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;
    let a = "http://fixture.test/a";
    let tab = ws.open_tab(Some(a)).await.unwrap();
    ws.navigate(&tab, &format!("{a}#x")).await.unwrap();
    ws.back(&tab).await.unwrap();
    ws.reload(&tab).await.unwrap();

    let t = tab.0.as_str();
    let mut want = vec![Event::TabOpened {
        tab: t.into(),
        identity: None,
    }];
    want.extend(load(t, a));
    for url in [format!("{a}#x"), a.to_owned()] {
        want.push(Event::UrlChanged { tab: t.into(), url });
    }
    want.extend(load(t, a));
    for want in want {
        assert_eq!(without_nonce(next(&mut events).await), want);
    }
}

#[tokio::test]
async fn events_never_cross_workspaces() {
    let running = start().await;
    let (mut first, mut first_events) = subscribed(&running).await;
    let (mut second, mut second_events) = subscribed(&running).await;

    first.open_tab(None).await.unwrap();
    let mine = second.open_tab(None).await.unwrap();
    // The second stream's first event is its own tab, not the first's.
    assert_eq!(
        without_nonce(next(&mut second_events).await),
        Event::TabOpened {
            tab: mine.0,
            identity: None
        }
    );
    assert!(matches!(
        next(&mut first_events).await,
        Event::TabOpened { .. }
    ));
    let quiet = tokio::time::timeout(Duration::from_millis(200), second_events.next()).await;
    assert!(quiet.is_err(), "nothing else reached the second workspace");

    let owner = Client::connect(&running.socket, &running.owner)
        .await
        .unwrap();
    let err = owner.subscribe().await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");
}

#[tokio::test]
async fn a_slow_subscriber_lags_without_stalling_the_service() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;
    let tab = ws.open_tab(None).await.unwrap();

    // Never read meanwhile: the socket fills, then the stream's buffer.
    // Every request still completes in time.
    for i in 0..3000 {
        let url = format!("http://fixture.test/{i}");
        tokio::time::timeout(Duration::from_secs(5), ws.navigate(&tab, &url))
            .await
            .expect("the service is not held up")
            .unwrap();
    }
    let mut lagged = None;
    for _ in 0..20_000 {
        if let Event::Lagged { missed } = next(&mut events).await {
            lagged = Some(missed);
            break;
        }
    }
    assert!(
        lagged.is_some_and(|m| m.is_some_and(|n| n > 0)),
        "the subscriber was told it lagged"
    );
    // After the lag it gets the newest events again.
    ws.close_tab(&tab).await.unwrap();
    loop {
        if next(&mut events).await == (Event::TabClosed { tab: tab.0.clone() }) {
            break;
        }
    }
}

#[tokio::test]
async fn notices_reach_the_stream_too() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = clast_browser_service::Config {
        files_dir: dir.path().join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(|| {
            Box::pin(async { Ok(DynEngine::new(FakeEngine)) })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    tokio::spawn(service.clone().serve(listener));
    let running = Running {
        socket,
        owner,
        _dir: dir,
    };
    let (mut ws, mut events) = subscribed(&running).await;
    // Only a workspace that used the browser has something to lose (#924).
    ws.open_tab(None).await.unwrap();

    // A subscriber hears of the exit when it happens, not at the next call.
    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);
    while next(&mut events).await != (Event::BrowserExited { crashed: false }) {}
    let tab = ws.open_tab(None).await.unwrap();
    assert_eq!(ws.take_notice(), Some(Notice::Restarted));
    assert!(tab.0.ends_with("@1"), "{tab:?}");
    // The new browser's events carry the new ids. The notice is sent with
    // the response, so it may come before or after the tab's own event.
    let got = [
        without_nonce(next(&mut events).await),
        without_nonce(next(&mut events).await),
    ];
    let opened = Event::TabOpened {
        tab: tab.0,
        identity: None,
    };
    let notice = Event::Notice {
        notice: Notice::Restarted,
    };
    assert!(got.contains(&opened) && got.contains(&notice), "{got:?}");
}

// #664: notes.

/// The next note event, skipping the tabs' own events.
async fn next_note(events: &mut Subscription) -> (String, NoteStatus) {
    loop {
        if let Event::NoteChanged { note, status, .. } = next(events).await {
            return (note, status);
        }
    }
}

/// #955: Send in the shell's Notes panel acts on the active tab only.
#[tokio::test]
async fn sending_one_tab_leaves_the_other_tabs_drafts() {
    let running = start().await;
    let (mut ws, _events) = subscribed(&running).await;
    let mut drafts = Vec::new();
    for url in ["http://fixture.test/a", "http://fixture.test/b"] {
        let tab = ws.open_tab(Some(url)).await.unwrap();
        let revision = ws.tab_info(&tab).await.unwrap().revision;
        let note = ws
            .notes()
            .create_note(&tab, "e1", revision, "make it blue", false)
            .await
            .unwrap();
        drafts.push((tab, note.note));
    }
    let sent = ws.notes().send_tab_notes(&drafts[1].0).await.unwrap();
    assert_eq!(
        sent.iter().map(|n| &n.note).collect::<Vec<_>>(),
        [&drafts[1].1]
    );
    let open = ws.notes().list_notes(false).await.unwrap();
    assert_eq!(open.len(), 1, "the first tab's draft stays with the person");
    let rest = ws.notes().send_notes().await.unwrap();
    assert_eq!(
        rest.iter().map(|n| &n.note).collect::<Vec<_>>(),
        [&drafts[0].1]
    );
}

#[tokio::test]
async fn legacy_delivery_locks_only_published_text_and_never_acknowledges_it() {
    let running = start().await;
    let grant = Client::connect(&running.socket, &running.owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&running.socket, &grant.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let page = person.snapshot(&tab).await.unwrap();
    let draft = person
        .notes()
        .create_note(&tab, "e1", page.revision, "original", false)
        .await
        .unwrap();
    let id = &draft.note;
    let edited = person
        .notes()
        .edit_note(id, draft.request_revision.unwrap(), "private edit")
        .await
        .unwrap();
    assert!(person.notes().list_notes(false).await.unwrap().is_empty());
    let published = person.notes().send_notes().await.unwrap().remove(0);
    let revision = published.request_revision.unwrap();
    assert_ne!(published.request_revision, edited.request_revision);
    assert!(
        person
            .notes()
            .edit_note(id, edited.request_revision.unwrap(), "late draft")
            .await
            .is_err()
    );
    assert!(!person.notes().list_notes(false).await.unwrap()[0].legacy_locked);
    assert!(person.notes().acknowledge_note(id).await.is_err());
    let mut host = tokio::io::BufReader::new(
        clast_browser_os::local::Stream::connect(&running.socket)
            .await
            .unwrap(),
    );
    let hello = json!({"type":"hello","protocol":PROTOCOL_VERSION,"token":grant.host_token});
    let refresh = json!({"type":"request","id":1,"op":{"op":"note_list","drafts":true}});
    host.get_mut()
        .write_all(format!("{hello}\n{refresh}\n").as_bytes())
        .await
        .unwrap();
    let mut replies = String::new();
    host.read_line(&mut replies).await.unwrap();
    host.read_line(&mut replies).await.unwrap();
    assert!(replies.contains("private edit"));
    assert!(!person.notes().list_notes(false).await.unwrap()[0].legacy_locked);
    let mut raw = tokio::io::BufReader::new(
        clast_browser_os::local::Stream::connect(&running.socket)
            .await
            .unwrap(),
    );
    let hello = json!({"type":"hello","protocol":PROTOCOL_VERSION,"token":grant.token});
    let list = json!({"type":"request","id":1,"op":{"op":"note_list"}});
    raw.get_mut()
        .write_all(format!("{hello}\n{list}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    raw.read_line(&mut line).await.unwrap();
    assert!(line.contains("welcome"));
    line.clear();
    raw.read_line(&mut line).await.unwrap();
    assert!(line.contains("private edit"), "{line}");
    let locked = person.notes().list_notes(false).await.unwrap().remove(0);
    assert!(locked.legacy_locked);
    assert_eq!(locked.status, NoteStatus::Open);
    assert!(
        person
            .notes()
            .edit_note(id, revision, "too late")
            .await
            .is_err()
    );
    assert!(
        person.notes().acknowledge_note(id).await.is_err(),
        "another reader did not receive this revision"
    );
    let ack = json!({"type":"request","id":2,"op":{"op":"note_ack","note":id}});
    raw.get_mut()
        .write_all(format!("{ack}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    raw.read_line(&mut line).await.unwrap();
    assert!(line.contains("acknowledged"), "{line}");
    person.notes().resolve_note(id).await.unwrap();
    person.notes().reopen_note(id).await.unwrap();
    let late = json!({"type":"request","id":3,"op":{"op":"note_ack","note":id}});
    raw.get_mut()
        .write_all(format!("{late}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    raw.read_line(&mut line).await.unwrap();
    assert!(line.contains("note_state"), "{line}");
    assert_eq!(
        person.notes().list_notes(false).await.unwrap()[0].status,
        NoteStatus::Open
    );
    let follow = person.notes().follow_up_note(id, "unsent").await.unwrap();
    assert_eq!(follow.status, NoteStatus::Draft);
    assert!(!follow.legacy_locked);
    assert_eq!(follow.tab, draft.tab);
    assert_eq!(person.notes().list_notes(false).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_save_notifies_once_and_pickup_freezes_the_exact_request() {
    let running = start().await;
    let (mut client, mut events) = subscribed(&running).await;
    let tab = client
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let page = client.snapshot(&tab).await.unwrap();
    let draft = client
        .notes()
        .create_note(&tab, "e1", page.revision, "a", false)
        .await
        .unwrap();
    let id = &draft.note;
    let sent = client.notes().send_notes().await.unwrap().remove(0);
    assert_eq!(next_note(&mut events).await, (id.clone(), NoteStatus::Open));
    let before = sent.request_revision.unwrap();
    let saved = client.notes().edit_note(id, before, "b").await.unwrap();
    assert_eq!(saved.revision, page.revision);
    let current = saved.request_revision.unwrap();
    assert_eq!(current, before + 1);
    assert_eq!(
        client.notes().edit_note(id, current, "b").await.unwrap(),
        saved
    );
    assert!(client.notes().edit_note(id, before, "c").await.is_err());
    assert!(
        client
            .notes()
            .acknowledge_note_at(id, before)
            .await
            .is_err()
    );
    client
        .notes()
        .acknowledge_note_at(id, current)
        .await
        .unwrap();
    assert!(client.notes().edit_note(id, current, "c").await.is_err());
    assert_eq!(next_note(&mut events).await, (id.clone(), NoteStatus::Open));
    assert_eq!(
        next_note(&mut events).await,
        (id.clone(), NoteStatus::Acknowledged)
    );
}

#[tokio::test]
async fn drafts_wake_no_agent_until_the_person_sends_them() {
    let running = start().await;
    let (mut ws, mut events) = subscribed(&running).await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let revision = ws.tab_info(&tab).await.unwrap().revision;

    let note = ws
        .notes()
        .create_note(&tab, "e1", revision, "make it blue", false)
        .await
        .unwrap();
    assert_eq!(note.status, NoteStatus::Draft);
    assert_eq!(note.element.text, "- button \"Fake button\"");
    assert_eq!(note.element.origin, "http://fixture.test");
    assert_eq!(ws.notes().list_notes(false).await.unwrap(), []);
    let err = ws.notes().acknowledge_note(&note.note).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NoteState), "{err}");

    let sent = ws.notes().send_notes().await.unwrap();
    assert_eq!(sent.len(), 1);
    // The first note event is the send: creating the draft sent none.
    assert_eq!(
        next_note(&mut events).await,
        (note.note.clone(), NoteStatus::Open)
    );
    let acked = ws
        .notes()
        .acknowledge_note_at(&note.note, sent[0].request_revision.unwrap())
        .await
        .unwrap();
    assert_eq!(acked.status, NoteStatus::Acknowledged);
    assert_eq!(
        next_note(&mut events).await,
        (note.note.clone(), NoteStatus::Acknowledged)
    );
    let resolved = ws.notes().resolve_note(&note.note).await.unwrap();
    assert_eq!(resolved.status, NoteStatus::Resolved);
    let err = ws.notes().resolve_note(&note.note).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NoteState), "{err}");

    // A ref of another revision, or one the page never had, pins nothing.
    let err = ws
        .notes()
        .create_note(&tab, "e1", revision + 1, "x", false)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let err = ws
        .notes()
        .create_note(&tab, "e9", revision, "x", false)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownRef), "{err}");
    // The fake engine takes no screenshots, so it cannot keep one.
    let err = ws
        .notes()
        .create_note(&tab, "e1", revision, "x", true)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
}

#[tokio::test]
async fn notes_stay_in_their_workspace_and_expire_with_its_context() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = clast_browser_service::Config {
        files_dir: dir.path().join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(|| {
            Box::pin(async { Ok(DynEngine::new(FakeEngine)) })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    tokio::spawn(service.clone().serve(listener));
    let running = Running {
        socket,
        owner,
        _dir: dir,
    };
    let mut ws = running.workspace().await;
    let mut other = running.workspace().await;
    let tab = ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let revision = ws.tab_info(&tab).await.unwrap().revision;
    let note = ws
        .notes()
        .create_note(&tab, "e1", revision, "fix", false)
        .await
        .unwrap();
    ws.notes().send_notes().await.unwrap();

    assert_eq!(other.notes().list_notes(true).await.unwrap(), []);
    let err = other
        .notes()
        .acknowledge_note(&note.note)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownNote), "{err}");
    assert_eq!(
        ws.notes().list_notes(false).await.unwrap().len(),
        1,
        "still the owner's"
    );

    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);
    assert_eq!(ws.notes().list_notes(true).await.unwrap(), []);
    assert_eq!(ws.take_notice(), Some(Notice::Restarted));
    let err = ws.notes().acknowledge_note(&note.note).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownNote), "{err}");
}

// #823: an agent claims a tab's notes.

#[tokio::test]
async fn one_connection_claims_a_tabs_notes_until_it_lets_go() {
    let running = start().await;
    let grant = Client::connect(&running.socket, &running.owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let connect = || Client::connect(&running.socket, &grant.token);
    let claims = async |holder: &str| {
        clast_browser_sdk::NoteClaims::open(connect().await.unwrap(), holder).await
    };
    let mut person = connect().await.unwrap();
    let (tab, other, kept) = (
        person
            .open_tab(Some("http://fixture.test/a"))
            .await
            .unwrap(),
        person
            .open_tab(Some("http://fixture.test/b"))
            .await
            .unwrap(),
        person
            .open_tab(Some("http://fixture.test/c"))
            .await
            .unwrap(),
    );

    let code = |e: clast_browser_sdk::Error| e.code();
    assert_eq!(
        code(claims(" ").await.err().unwrap()),
        Some(ErrorCode::BadRequest)
    );
    let (mut first, mut second) = (
        claims("agent one").await.unwrap(),
        claims("agent two").await.unwrap(),
    );
    let missing = first.claim(&Tab("t99".into())).await.unwrap_err();
    assert_eq!(code(missing), Some(ErrorCode::UnknownTab));

    first.claim(&tab).await.unwrap();
    first.claim(&kept).await.unwrap();
    let taken = second.claim(&tab).await.unwrap_err();
    assert!(taken.to_string().contains("agent one"), "{taken}");
    assert_eq!(code(taken), Some(ErrorCode::Claimed));
    assert_eq!(
        code(second.release(&tab).await.unwrap_err()),
        Some(ErrorCode::Claimed)
    );

    // Only the claimed tab's change reaches the claimant, with its tab.
    let mut pin = async |t: &Tab| {
        let revision = person.tab_info(t).await.unwrap().revision;
        person
            .notes()
            .create_note(t, "e1", revision, "make it blue", false)
            .await
            .unwrap()
    };
    pin(&other).await;
    let note = pin(&tab).await;
    person.notes().send_notes().await.unwrap();
    let heard = tokio::time::timeout(Duration::from_secs(5), first.next())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&heard, Some(Event::NoteChanged { note: n, tab: Some(t), .. }) if *n == note.note && *t == tab.0),
        "{heard:?}"
    );

    // Closing a claimed tab ends its claim, and the claimant hears it next.
    person.close_tab(&tab).await.unwrap();
    let heard = tokio::time::timeout(Duration::from_secs(5), first.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(heard, Some(Event::TabClosed { tab: tab.0.clone() }));

    // The other claims end with their connection.
    drop(first);
    let mut claimed = false;
    for _ in 0..50 {
        if second.claim(&kept).await.is_ok() {
            claimed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(claimed, "the closed connection's claim ended");
    second.release(&kept).await.unwrap();
    second.release(&kept).await.unwrap();
}

#[tokio::test]
async fn the_workspace_hears_who_claims_a_tabs_notes() {
    let running = start().await;
    let grant = Client::connect(&running.socket, &running.owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let connect = || Client::connect(&running.socket, &grant.token);
    let mut person = connect().await.unwrap();
    let tab = person.open_tab(None).await.unwrap();
    let mut events = connect().await.unwrap().subscribe().await.unwrap();
    let mut claims = clast_browser_sdk::NoteClaims::open(connect().await.unwrap(), "agent")
        .await
        .unwrap();
    let mut next_claim = async || loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Event::NotesClaimed { tab: t, holder } = event {
            assert_eq!(t, tab.0);
            return holder;
        }
    };
    let holders = async |person: &mut Client| {
        let tabs = person.list_tabs().await.unwrap();
        tabs.into_iter()
            .map(|t| t.notes_claimed_by)
            .collect::<Vec<_>>()
    };

    claims.claim(&tab).await.unwrap();
    assert_eq!(next_claim().await.as_deref(), Some("agent"));
    assert_eq!(holders(&mut person).await, [Some("agent".to_owned())]);
    claims.claim(&tab).await.unwrap();
    claims.release(&tab).await.unwrap();
    assert_eq!(next_claim().await, None, "claiming again sent nothing");
    assert_eq!(holders(&mut person).await, [None]);
    claims.release(&tab).await.unwrap();

    // A claim also ends, and says so, with its connection.
    claims.claim(&tab).await.unwrap();
    assert_eq!(next_claim().await.as_deref(), Some("agent"));
    drop(claims);
    assert_eq!(next_claim().await, None);
}

#[tokio::test]
async fn a_browser_exit_closes_each_claimed_tab_for_its_claimant() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let config = clast_browser_service::Config {
        files_dir: dir.path().join("files"),
        max_loaded_tabs: None,
        relaunch: Some(Box::new(|| {
            Box::pin(async { Ok(DynEngine::new(FakeEngine)) })
        })),
        settings: Vec::new(),
    };
    let (service, owner) = Service::with_config(FakeEngine, config);
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = person.open_tab(None).await.unwrap();
    let agent = Client::connect(&socket, &grant.token).await.unwrap();
    let mut claims = clast_browser_sdk::NoteClaims::open(agent, "agent")
        .await
        .unwrap();
    claims.claim(&tab).await.unwrap();

    assert!(service.exit_ignoring_sessions(Duration::ZERO).await);
    let heard = tokio::time::timeout(Duration::from_secs(5), claims.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(heard, Some(Event::TabClosed { tab: tab.0.clone() }));

    // The next browser's tab is claimable, and nothing old ends its claim.
    let fresh = person.open_tab(None).await.unwrap();
    claims.claim(&fresh).await.unwrap();
    let quiet = tokio::time::timeout(Duration::from_millis(200), claims.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");
}

#[tokio::test]
async fn a_change_before_a_close_reaches_the_claimant_before_the_close() {
    let running = start().await;
    let grant = Client::connect(&running.socket, &running.owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut person = Client::connect(&running.socket, &grant.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let agent = Client::connect(&running.socket, &grant.token)
        .await
        .unwrap();
    let mut claims = clast_browser_sdk::NoteClaims::open(agent, "agent")
        .await
        .unwrap();
    claims.claim(&tab).await.unwrap();

    // Neither is read until both happened.
    let revision = person.tab_info(&tab).await.unwrap().revision;
    let note = person
        .notes()
        .create_note(&tab, "e1", revision, "make it blue", false)
        .await
        .unwrap();
    person.notes().send_notes().await.unwrap();
    person.close_tab(&tab).await.unwrap();

    let mut heard = Vec::new();
    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), claims.next())
            .await
            .unwrap()
            .unwrap();
        heard.push(event);
    }
    assert!(
        matches!(&heard[0], Some(Event::NoteChanged { note: n, .. }) if *n == note.note),
        "{heard:?}"
    );
    assert_eq!(heard[1], Some(Event::TabClosed { tab: tab.0.clone() }));
}

/// #819 (#812 R17): a client that lost a reply asks the receipt of the
/// action id it chose, from another connection, instead of guessing.
#[tokio::test]
async fn a_lost_reply_is_answered_by_its_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut ws = Client::connect(&socket, &grant.token).await.unwrap();
    let mut other = Client::connect(&socket, &grant.token).await.unwrap();

    // A change that answers is done, and its id stays held.
    let opened = clast_browser_sdk::new_action_id();
    ws.set_action(opened.clone());
    let tab = ws.open_tab(None).await.unwrap();
    let receipt = other.automation().receipt(&opened).await.unwrap();
    assert_eq!(receipt.state, ReceiptState::Done);
    // It names its tab, apart from one another client opened.
    let theirs = clast_browser_sdk::new_action_id();
    other.set_action(theirs.clone());
    let their_tab = other.open_tab(None).await.unwrap();
    assert_eq!(receipt.tab.as_deref(), Some(tab.0.as_str()));
    let receipt = ws.automation().receipt(&theirs).await.unwrap();
    assert_eq!(receipt.tab.as_deref(), Some(their_tab.0.as_str()));
    assert_ne!(their_tab, tab);
    ws.set_action(opened.clone());
    let err = ws
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DuplicateAction), "{err}");
    assert_eq!(ws.tab_info(&tab).await.unwrap().url, "about:blank");

    // The service's own refusal says so: retrying it blind is safe. The
    // engine's answer never is, whatever its code: it may follow input.
    let closed = ws.open_tab(None).await.unwrap();
    ws.close_tab(&closed).await.unwrap();
    let refused = clast_browser_sdk::new_action_id();
    ws.set_action(refused.clone());
    let err = ws
        .navigate(&closed, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    let receipt = other.automation().receipt(&refused).await.unwrap();
    assert_eq!(receipt.state, ReceiptState::Failed);
    assert!(receipt.before_dispatch);
    let engine = clast_browser_sdk::new_action_id();
    ws.set_action(engine.clone());
    let err = ws
        .navigate(&Tab("t99".into()), "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab), "{err}");
    let receipt = other.automation().receipt(&engine).await.unwrap();
    assert_eq!(receipt.state, ReceiptState::Failed);
    assert!(!receipt.before_dispatch);

    // The reply never comes: the call is running, then unknown once its
    // client is gone, because it may have run.
    let lost = clast_browser_sdk::new_action_id();
    ws.set_action(lost.clone());
    let stuck = tokio::time::timeout(
        Duration::from_millis(100),
        ws.navigate(&tab, FAKE_BLOCKING_URL),
    )
    .await;
    assert!(stuck.is_err());
    assert_eq!(
        other.automation().receipt(&lost).await.unwrap().state,
        ReceiptState::Running
    );
    drop(ws);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let receipt = other.automation().receipt(&lost).await.unwrap();
        if receipt.state != ReceiptState::Running {
            assert_eq!(receipt.state, ReceiptState::Unknown);
            assert!(!receipt.before_dispatch);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "still running");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // An id never sent is not found; a read takes no id.
    let never = clast_browser_sdk::new_action_id();
    assert_eq!(
        other.automation().receipt(&never).await.unwrap().state,
        ReceiptState::NotFound
    );
    other.set_action(never.clone());
    let err = other.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
    assert_eq!(
        other.automation().receipt(&never).await.unwrap().state,
        ReceiptState::NotFound
    );

    // Nor does a subscribe, though it turns the connection into a stream.
    let mut stream = Client::connect(&socket, &grant.token).await.unwrap();
    stream.set_action(clast_browser_sdk::new_action_id());
    let err = stream.subscribe().await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");

    // A full workspace refuses new ids and evicts none.
    service.set_receipt_limits(Duration::from_secs(600), 3);
    let fresh = clast_browser_sdk::new_action_id();
    other.set_action(fresh.clone());
    let err = other.reload(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::ReceiptsFull), "{err}");
    assert_eq!(
        other.automation().receipt(&opened).await.unwrap().state,
        ReceiptState::Done
    );
    assert_eq!(
        other.automation().receipt(&fresh).await.unwrap().state,
        ReceiptState::NotFound
    );
}
