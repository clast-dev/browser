mod sdk;

use std::time::Duration;

use clast_browser_engine::fake::{FAKE_BLOCKING_URL, FAKE_PNG};
use clast_browser_os::local::Stream;
use clast_browser_protocol::v4::{
    ClientMessage, IMAGE_HEADER_LEN, ImageHeader, ImageKind, Outcome, PROTOCOL_VERSION,
    ServerMessage,
};
use clast_browser_protocol::{Area, ErrorCode, Event, Op, ReceiptState, Reply, Role};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;

use super::{Env, start};

const WAIT: Duration = Duration::from_secs(30);

struct Wire(BufReader<Stream>);

impl Wire {
    async fn connect(env: &Env, token: &str, expected: Role) -> Self {
        let mut wire = Self(BufReader::new(Stream::connect(&env.socket).await.unwrap()));
        let hello = clast_browser_protocol::ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            token: token.to_owned(),
        };
        let mut line = serde_json::to_vec(&hello).unwrap();
        line.push(b'\n');
        wire.0.get_mut().write_all(&line).await.unwrap();
        assert_eq!(
            wire.next().await.0,
            ServerMessage::Welcome {
                protocol: PROTOCOL_VERSION,
                role: expected
            }
        );
        wire
    }

    async fn owner(env: &Env) -> Self {
        Self::connect(env, &env.owner, Role::Owner).await
    }

    async fn workspace(env: &Env) -> Self {
        Self::connect(
            env,
            &env.token,
            Role::Workspace {
                workspace: env.session.clone(),
            },
        )
        .await
    }

    async fn send(&mut self, message: ClientMessage) {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        timeout(WAIT, self.0.get_mut().write_all(&line))
            .await
            .unwrap()
            .unwrap();
    }

    async fn request(&mut self, id: u64, op: Op) {
        self.send(ClientMessage::Request {
            id,
            action: None,
            op,
        })
        .await;
    }

    async fn cancel(&mut self, id: u64) {
        self.send(ClientMessage::Cancel { id }).await;
    }

    async fn next(&mut self) -> (ServerMessage, Option<Vec<u8>>) {
        timeout(WAIT, async {
            let mut line = String::new();
            assert_ne!(
                self.0.read_line(&mut line).await.unwrap(),
                0,
                "unexpected EOF"
            );
            let message = serde_json::from_str(&line).unwrap();
            let image = match message {
                ServerMessage::Response {
                    id,
                    result: Outcome::Screenshot { .. },
                    ..
                } => Some((id, ImageKind::Screenshot)),
                ServerMessage::Frame { stream_id, .. } => Some((stream_id, ImageKind::Watch)),
                _ => None,
            };
            let Some((id, kind)) = image else {
                return (message, None);
            };
            let mut bytes = [0; IMAGE_HEADER_LEN];
            self.0.read_exact(&mut bytes).await.unwrap();
            let header = ImageHeader::decode(&bytes).unwrap();
            assert_eq!((header.id, header.kind), (id, kind));
            let mut bytes = vec![0; header.payload_len()];
            self.0.read_exact(&mut bytes).await.unwrap();
            (message, Some(bytes))
        })
        .await
        .expect("wire message timed out")
    }

    async fn response(&mut self, wanted: u64) -> Outcome {
        timeout(WAIT, async {
            loop {
                if let (ServerMessage::Response { id, result, .. }, _) = self.next().await {
                    assert_eq!(id, wanted, "unexpected reply");
                    return result;
                }
            }
        })
        .await
        .expect("response timed out")
    }

    async fn done(&mut self, id: u64) {
        assert_eq!(self.response(id).await, Outcome::Ok(Reply::Done));
    }

    async fn ended(&mut self, id: u64) {
        timeout(WAIT, async {
            loop {
                if let (ServerMessage::StreamEnd { stream_id, error }, _) = self.next().await {
                    assert_eq!(stream_id, id);
                    assert!(error.is_none(), "{error:?}");
                    return;
                }
            }
        })
        .await
        .expect("stream did not end")
    }
}

fn navigate(tab: &str, url: &str) -> Op {
    Op::Navigate {
        tab: tab.into(),
        url: url.into(),
    }
}

async fn unknown_operation_preserves_connection(protocol: u32) {
    timeout(WAIT, async {
        let env = start().await;
        let mut socket = BufReader::new(Stream::connect(&env.socket).await.unwrap());
        let requests = [
            serde_json::json!({"type": "hello", "protocol": protocol, "token": env.token}),
            serde_json::json!({"type": "request", "id": 41, "op": {"op": "future_operation"}}),
            serde_json::json!({"type": "request", "id": 42, "op": {"op": "list_tabs"}}),
        ];
        let mut replies = Vec::new();
        for request in requests {
            socket
                .get_mut()
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            assert_ne!(
                socket.read_line(&mut line).await.unwrap(),
                0,
                "unexpected EOF"
            );
            replies.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
        }
        assert_eq!(replies[0]["type"], "welcome");
        if protocol == PROTOCOL_VERSION {
            assert_eq!(replies[0]["protocol"], protocol);
        }
        assert_eq!(replies[1]["type"], "response");
        assert_eq!(replies[1]["id"], 41);
        assert_eq!(replies[1]["result"]["err"]["code"], "bad_request");
        assert_eq!(
            replies[1]["result"]["err"]["message"],
            "unknown or malformed operation"
        );
        assert_eq!(replies[2]["id"], 42);
        assert_eq!(replies[2]["result"]["ok"]["kind"], "tabs");

        socket
            .get_mut()
            .write_all(b"{\"type\":\"request\",\"op\":{\"op\":\"list_tabs\"}}\n")
            .await
            .unwrap();
        let mut line = String::new();
        if protocol == clast_browser_protocol::PROTOCOL_VERSION {
            socket.read_line(&mut line).await.unwrap();
            let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["type"], "rejected");
            assert_eq!(reply["error"]["code"], "bad_request");
            line.clear();
        }
        assert_eq!(socket.read_line(&mut line).await.unwrap(), 0);
    })
    .await
    .expect("request timed out");
}

#[tokio::test]
async fn v3_unknown_operation_preserves_connection() {
    unknown_operation_preserves_connection(clast_browser_protocol::PROTOCOL_VERSION).await;
}

#[tokio::test]
async fn v4_unknown_operation_preserves_connection() {
    unknown_operation_preserves_connection(PROTOCOL_VERSION).await;
}

async fn claims(wire: &mut Wire, id: u64, holder: &str) {
    wire.request(
        id,
        Op::NoteClaims {
            holder: holder.into(),
        },
    )
    .await;
    wire.done(id).await;
}

async fn claim(wire: &mut Wire, id: u64, env: &Env) {
    wire.request(
        id,
        Op::NoteClaim {
            tab: env.tab.0.clone(),
        },
    )
    .await;
    wire.done(id).await;
}

async fn observe_release(wire: &mut Wire, stream: u64, env: &Env) {
    timeout(WAIT, async {
        loop {
            if let (
                ServerMessage::Event {
                    stream_id,
                    event: Event::NotesClaimed { tab, holder: None },
                },
                _,
            ) = wire.next().await
            {
                assert_eq!((stream_id, tab), (stream, env.tab.0.clone()));
                return;
            }
        }
    })
    .await
    .expect("notes were not released");
}

#[tokio::test]
async fn workspace_overlaps_requests_and_receives_events_and_binary_screenshots() {
    let env = start().await;
    let other = env.agent().await.open_tab(None).await.unwrap().0;
    let mut wire = Wire::workspace(&env).await;
    wire.request(1, Op::Subscribe).await;
    wire.done(1).await;

    let url = "http://fixture.test/multiplex";
    wire.request(2, navigate(&env.tab.0, FAKE_BLOCKING_URL))
        .await;
    wire.send(ClientMessage::Request {
        id: 3,
        action: Some("second-tab".into()),
        op: navigate(&other, url),
    })
    .await;
    wire.request(
        4,
        Op::Screenshot {
            tab: other.clone(),
            area: Area::Viewport,
        },
    )
    .await;
    timeout(WAIT, async {
        let (mut navigated, mut event, mut screenshot) = (false, false, false);
        while !(navigated && event && screenshot) {
            match wire.next().await {
                (
                    ServerMessage::Response {
                        id: 3,
                        result: Outcome::Ok(Reply::Done),
                        ..
                    },
                    None,
                ) => navigated = true,
                (
                    ServerMessage::Response {
                        id: 4,
                        result: Outcome::Screenshot { .. },
                        ..
                    },
                    Some(png),
                ) => {
                    assert_eq!(png, FAKE_PNG);
                    screenshot = true;
                }
                (
                    ServerMessage::Event {
                        stream_id: 1,
                        event: Event::NavigationCommitted { tab, url: seen },
                    },
                    _,
                ) if tab == other && seen == url => event = true,
                (ServerMessage::Event { stream_id: 1, .. }, _) => {}
                unexpected => panic!("{unexpected:?}"),
            }
        }
    })
    .await
    .expect("the blocked navigation stalled other work");
    wire.request(
        5,
        Op::Receipt {
            action: "second-tab".into(),
        },
    )
    .await;
    assert!(
        matches!(wire.response(5).await, Outcome::Ok(Reply::Receipt(r)) if r.state == ReceiptState::Done)
    );
    wire.cancel(2).await;
    assert!(matches!(wire.response(2).await, Outcome::Err(e) if e.code == ErrorCode::Interrupted));
}

#[tokio::test]
async fn stopping_one_owner_stream_keeps_the_other_watch_and_workspace_claims_live() {
    let env = start().await;
    let mut owner = Wire::owner(&env).await;
    let mut workspace = Wire::workspace(&env).await;
    claims(&mut workspace, 1, "first reader").await;
    claim(&mut workspace, 2, &env).await;

    let watch = || Op::Watch {
        session: env.session.clone(),
        tab: env.tab.0.clone(),
    };
    owner.request(1, watch()).await;
    owner.done(1).await;
    assert!(
        matches!(owner.next().await, (ServerMessage::Frame { stream_id: 1, .. }, Some(png)) if png == FAKE_PNG)
    );
    owner.request(2, watch()).await;
    owner.done(2).await;
    owner.request(3, Op::AttachProfile).await;
    assert!(matches!(
        owner.response(3).await,
        Outcome::Ok(Reply::Profile { .. })
    ));
    owner.request(4, Op::ListSessions).await;
    assert!(matches!(
        owner.response(4).await,
        Outcome::Ok(Reply::Sessions { .. })
    ));
    owner.cancel(1).await;
    owner.ended(1).await;

    let url = "http://fixture.test/after-cancel";
    workspace.request(3, navigate(&env.tab.0, url)).await;
    workspace.done(3).await;
    timeout(WAIT, async {
        loop {
            if let (
                ServerMessage::Frame {
                    stream_id,
                    url: Some(seen),
                    ..
                },
                Some(png),
            ) = owner.next().await
            {
                assert_eq!(stream_id, 2);
                assert_eq!(png, FAKE_PNG);
                if seen == url {
                    break;
                }
            }
        }
    })
    .await
    .expect("remaining watch stopped");
    owner.cancel(3).await;
    owner.ended(3).await;
    owner.request(5, Op::AttachProfile).await;
    assert!(matches!(
        owner.response(5).await,
        Outcome::Ok(Reply::Profile { .. })
    ));

    let mut rival = Wire::workspace(&env).await;
    rival.request(1, Op::Subscribe).await;
    rival.done(1).await;
    claims(&mut rival, 2, "second reader").await;
    rival
        .request(
            3,
            Op::NoteClaim {
                tab: env.tab.0.clone(),
            },
        )
        .await;
    assert!(matches!(rival.response(3).await, Outcome::Err(e) if e.code == ErrorCode::Claimed));
    workspace.request(4, Op::Subscribe).await;
    workspace.done(4).await;
    workspace.cancel(4).await;
    workspace.ended(4).await;
    rival
        .request(
            4,
            Op::NoteClaim {
                tab: env.tab.0.clone(),
            },
        )
        .await;
    assert!(matches!(rival.response(4).await, Outcome::Err(e) if e.code == ErrorCode::Claimed));
    workspace.cancel(1).await;
    workspace.ended(1).await;
    observe_release(&mut rival, 1, &env).await;
    claim(&mut rival, 5, &env).await;
}

#[tokio::test]
async fn workspace_tokens_cannot_watch() {
    let env = start().await;
    let mut wire = Wire::workspace(&env).await;
    wire.request(
        1,
        Op::Watch {
            session: env.session.clone(),
            tab: env.tab.0.clone(),
        },
    )
    .await;
    assert!(matches!(wire.response(1).await, Outcome::Err(e) if e.code == ErrorCode::Forbidden));
    wire.request(2, Op::ListTabs).await;
    assert!(matches!(
        wire.response(2).await,
        Outcome::Ok(Reply::Tabs { .. })
    ));
}

#[tokio::test]
async fn cancel_preserves_tab_order_and_hangup_releases_claims() {
    let env = start().await;
    let mut wire = Wire::workspace(&env).await;
    let mut observer = Wire::workspace(&env).await;
    observer.request(1, Op::Subscribe).await;
    observer.done(1).await;
    claims(&mut wire, 1, "reader").await;
    claim(&mut wire, 2, &env).await;

    let tab = &env.tab.0;
    wire.request(3, navigate(tab, FAKE_BLOCKING_URL)).await;
    wire.request(4, navigate(tab, "http://fixture.test/first"))
        .await;
    wire.request(5, navigate(tab, "http://fixture.test/skipped"))
        .await;
    wire.request(6, navigate(tab, "http://fixture.test/last"))
        .await;
    wire.request(7, Op::ListTabs).await;
    assert!(matches!(
        wire.response(7).await,
        Outcome::Ok(Reply::Tabs { .. })
    ));
    wire.cancel(5).await;
    assert!(matches!(wire.response(5).await, Outcome::Err(e) if e.code == ErrorCode::Interrupted));
    wire.cancel(3).await;
    assert!(matches!(wire.response(3).await, Outcome::Err(e) if e.code == ErrorCode::Interrupted));
    wire.done(4).await;
    wire.done(6).await;
    assert_eq!(
        env.agent().await.tab_info(&env.tab).await.unwrap().url,
        "http://fixture.test/last"
    );

    wire.request(8, navigate(tab, FAKE_BLOCKING_URL)).await;
    wire.request(9, Op::ListTabs).await;
    assert!(matches!(
        wire.response(9).await,
        Outcome::Ok(Reply::Tabs { .. })
    ));
    drop(wire);
    observe_release(&mut observer, 1, &env).await;
    claims(&mut observer, 2, "next reader").await;
    claim(&mut observer, 3, &env).await;
    observer
        .request(4, navigate(tab, "http://fixture.test/after-hangup"))
        .await;
    observer.done(4).await;
}

#[tokio::test]
async fn a_reader_that_stops_reading_is_disconnected_without_stalling_another() {
    let env = start().await;
    let url = format!("http://fixture.test/{}", "x".repeat(512 << 10));
    env.agent().await.navigate(&env.tab, &url).await.unwrap();
    let mut slow = Wire::workspace(&env).await;
    let mut healthy = Wire::workspace(&env).await;
    healthy.request(1, Op::Subscribe).await;
    healthy.done(1).await;
    claims(&mut slow, 1, "slow reader").await;
    claim(&mut slow, 2, &env).await;

    for id in 3..19 {
        slow.request(
            id,
            Op::TabInfo {
                tab: env.tab.0.clone(),
            },
        )
        .await;
    }
    healthy
        .request(
            2,
            Op::TabInfo {
                tab: env.tab.0.clone(),
            },
        )
        .await;
    assert!(
        matches!(healthy.response(2).await, Outcome::Ok(Reply::TabInfo { url: seen, .. }) if seen == url)
    );
    observe_release(&mut healthy, 1, &env).await;
    // Keep `slow` open until the service has disconnected it and released the claim.
    drop(slow);
    claims(&mut healthy, 3, "healthy reader").await;
    claim(&mut healthy, 4, &env).await;
}
