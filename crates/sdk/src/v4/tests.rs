use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use clast_browser_os::local::Listener;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::*;
use crate::Client;

const WAIT: Duration = Duration::from_secs(30);

struct Peer(BufReader<Stream>);

impl Peer {
    async fn accept(listener: &Listener, version: u32) -> Self {
        let mut peer = Self(BufReader::new(listener.accept().await.unwrap().0));
        assert_eq!(
            peer.read().await,
            json!({"type": "hello", "protocol": version, "token": "test-token"})
        );
        peer
    }

    async fn v4(listener: &Listener) -> Self {
        let mut peer = Self::accept(listener, 4).await;
        peer.write(json!({"type": "welcome", "protocol": 4, "role": {"kind": "owner"}}))
            .await;
        peer
    }

    async fn read(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(self.0.read_line(&mut line).await.unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    async fn request_id(&mut self, op: &str) -> u64 {
        let msg = self.read().await;
        assert_eq!(msg["type"], "request");
        assert_eq!(msg["op"]["op"], op);
        msg["id"].as_u64().unwrap()
    }

    async fn write(&mut self, msg: Value) {
        self.0
            .get_mut()
            .write_all(&json_line(serde_json::to_vec(&msg)).unwrap())
            .await
            .unwrap();
    }

    async fn done(&mut self, id: u64) {
        self.write(json!({"type": "response", "id": id, "result": {"ok": {"kind": "done"}}}))
            .await;
    }
}

async fn start_call<F: Future>(future: F) -> Pin<Box<F>> {
    let mut future = Box::pin(future);
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    future
}

#[cfg(feature = "browser")]
#[tokio::test]
async fn v4_rejection_retries_v3_on_a_new_connection() {
    timeout(WAIT, async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("test.sock");
        let listener = Listener::bind(&socket).unwrap();
        let server = async {
            let mut first = Peer::accept(&listener, 4).await;
            first.write(json!({
                "type": "rejected",
                "error": {"code": "bad_request", "message": "protocol 4 unsupported, service speaks 3 to 3"}
            })).await;
            let mut second = Peer::accept(&listener, 3).await;
            second.write(json!({"type": "welcome", "role": {"kind": "owner"}})).await;
            let id = second.request_id("list_sessions").await;
            second.write(json!({
                "type": "response", "id": id, "result": {"ok": {"kind": "sessions", "sessions": []}}
            })).await;
        };
        let sdk = async {
            let mut client = Client::connect_negotiated(&socket, "test-token").await.unwrap();
            assert!(client.multiplex().is_none());
            assert!(client.browser().list_sessions().await.unwrap().is_empty());
        };
        tokio::join!(server, sdk);
    }).await.unwrap();
}

#[tokio::test]
async fn v4_authentication_failure_does_not_downgrade() {
    timeout(WAIT, async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("test.sock");
        let listener = Listener::bind(&socket).unwrap();
        let server = async {
            let mut peer = Peer::accept(&listener, 4).await;
            peer.write(json!({
                "type": "rejected",
                "error": {"code": "unauthorized", "message": "invalid token"}
            }))
            .await;
            drop(listener);
        };
        let sdk = async {
            let Err(Error::Rejected(error)) =
                Client::connect_negotiated(&socket, "test-token").await
            else {
                panic!("expected an authentication rejection");
            };
            assert_eq!(error.code, ErrorCode::Unauthorized);
        };
        tokio::join!(server, sdk);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dropping_a_stream_open_cancels_even_after_its_success_reply() {
    timeout(WAIT, async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("test.sock");
        let listener = Listener::bind(&socket).unwrap();
        let server = async {
            let mut peer = Peer::v4(&listener).await;
            let opened = peer.request_id("subscribe").await;
            let barrier = peer.request_id("list_tabs").await;
            peer.done(opened).await;
            peer.done(barrier).await;
            assert_eq!(peer.read().await, json!({"type": "cancel", "id": opened}));
            peer.write(json!({"type": "stream_end", "stream_id": opened}))
                .await;
            let next = peer.request_id("list_tabs").await;
            peer.done(next).await;
        };
        let sdk = async {
            let client = Client::connect_negotiated(&socket, "test-token")
                .await
                .unwrap();
            let client = client.multiplex().unwrap();
            let opening = start_call(client.subscribe()).await;
            client.request(Op::ListTabs).await.unwrap().result.unwrap();
            drop(opening);
            client.request(Op::ListTabs).await.unwrap().result.unwrap();
        };
        tokio::join!(server, sdk);
    })
    .await
    .unwrap();
}

#[cfg(feature = "browser")]
#[tokio::test]
async fn unpolled_watch_keeps_the_newest_frame() {
    timeout(WAIT, async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("test.sock");
        let listener = Listener::bind(&socket).unwrap();
        let server = async {
            let mut peer = Peer::v4(&listener).await;
            let stream_id = peer.request_id("watch").await;
            peer.done(stream_id).await;
            for revision in 1..=3 {
                peer.write(json!({"type": "frame", "stream_id": stream_id, "tab": "t1", "revision": revision})).await;
                let header = ImageHeader::new(ImageKind::Watch, stream_id, 1).unwrap();
                peer.0.get_mut().write_all(&header.encode()).await.unwrap();
                peer.0.get_mut().write_all(&[revision]).await.unwrap();
            }
            let barrier = peer.request_id("list_sessions").await;
            peer.done(barrier).await;
            assert_eq!(peer.read().await, json!({"type": "cancel", "id": stream_id}));
            peer.write(json!({"type": "stream_end", "stream_id": stream_id})).await;
        };
        let sdk = async {
            let client = Client::connect_negotiated(&socket, "test-token").await.unwrap();
            let client = client.multiplex().unwrap();
            let mut watch = client.watch("w1", &Tab("t1".into())).await.unwrap();
            client.request(Op::ListSessions).await.unwrap().result.unwrap();
            let frame = watch.next().await.unwrap().unwrap();
            assert_eq!((frame.revision, frame.image), (3, vec![3]));
            watch.close().await.unwrap();
        };
        tokio::join!(server, sdk);
    }).await.unwrap();
}

#[tokio::test]
async fn truncated_binary_records_fail_all_calls_and_streams() {
    timeout(WAIT, async {
        for header_bytes in [IMAGE_HEADER_LEN - 1, IMAGE_HEADER_LEN] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("test.sock");
            let listener = Listener::bind(&socket).unwrap();
            let server = async {
                let mut peer = Peer::v4(&listener).await;
                let subscription = peer.request_id("subscribe").await;
                peer.done(subscription).await;
                let id = peer.request_id("screenshot").await;
                peer.request_id("list_tabs").await;
                peer.write(json!({"type": "response", "id": id, "result": {"screenshot": {"revision": 1}}})).await;
                let header = ImageHeader::new(ImageKind::Screenshot, id, 100).unwrap();
                peer.0.get_mut().write_all(&header.encode()[..header_bytes]).await.unwrap();
                if header_bytes == IMAGE_HEADER_LEN {
                    peer.0.get_mut().write_all(b"short payload").await.unwrap();
                }
            };
            let sdk = async {
                let client = Client::connect_negotiated(&socket, "test-token").await.unwrap();
                let client = client.multiplex().unwrap();
                let mut subscription = client.subscribe().await.unwrap();
                let shot = start_call(client.request(Op::Screenshot { tab: "t1".into(), area: Area::Viewport })).await;
                let tabs = start_call(client.request(Op::ListTabs)).await;
                let (shot, tabs, event) = tokio::join!(shot, tabs, subscription.next());
                for error in [shot.unwrap_err(), tabs.unwrap_err(), event.unwrap_err()] {
                    assert!(matches!(error, Error::Io(ref io) if io.kind() == io::ErrorKind::ConnectionAborted), "{error}");
                }
            };
            tokio::join!(server, sdk);
        }
    }).await.unwrap();
}
