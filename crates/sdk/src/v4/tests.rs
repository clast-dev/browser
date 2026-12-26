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

#[cfg(feature = "browser")]
mod pulse {
    use tokio::io::DuplexStream;

    use super::*;

    const PULSE: Pulse = Pulse {
        every: Duration::from_secs(10),
        limit: Duration::from_secs(30),
    };

    /// `done`, or a failure once it takes far longer than any limit here.
    async fn in_time<T>(done: impl Future<Output = T>) -> T {
        timeout(20 * PULSE.limit, done).await.expect("it ends")
    }

    /// A client with a pulse, greeted, and the other end of its connection.
    async fn over_a_network() -> (MultiplexClient, BufReader<DuplexStream>) {
        let (near, far) = tokio::io::duplex(1 << 20);
        let mut far = BufReader::new(far);
        let (read, write) = tokio::io::split(near);
        let welcome = async {
            let mut hello = String::new();
            far.read_line(&mut hello).await.unwrap();
            let welcome = json!({"type": "welcome", "protocol": 4, "role": {"kind": "owner"}});
            say(&mut far, &welcome).await;
        };
        let greeted = MultiplexClient::greet(read, write, "", Some(PULSE));
        let (greeted, ()) = tokio::join!(greeted, welcome);
        let (client, run) = greeted.unwrap();
        tokio::spawn(run);
        (client, far)
    }

    async fn say(far: &mut BufReader<DuplexStream>, message: &Value) {
        let line = json_line(serde_json::to_vec(message)).unwrap();
        far.get_mut().write_all(&line).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_connection_asks_something_every_ten_seconds_and_lasts() {
        let (client, mut far) = over_a_network().await;
        let mut last = Instant::now();
        for _ in 0..12 {
            let mut asked = String::new();
            in_time(far.read_line(&mut asked)).await.unwrap();
            assert!(last.elapsed() <= PULSE.every, "{:?}", last.elapsed());
            last = Instant::now();
            let asked: Value = serde_json::from_str(&asked).unwrap();
            assert_eq!(asked["op"]["op"], "get_browser_app");
            let answer = json!({"type": "response", "id": asked["id"],
                "result": {"ok": {"kind": "browser_app"}}});
            say(&mut far, &answer).await;
        }
        assert!(!client.is_lost());
        // Asking does not hold a connection open that nobody uses.
        drop(client);
        in_time(far.read_to_end(&mut Vec::new())).await.unwrap();
    }

    #[tokio::test]
    async fn a_connection_whose_task_never_ran_is_lost() {
        let welcome: &[u8] =
            b"{\"type\":\"welcome\",\"protocol\":4,\"role\":{\"kind\":\"owner\"}}\n";
        let greeted = MultiplexClient::greet(welcome, tokio::io::sink(), "", None).await;
        let (client, run) = greeted.unwrap();
        assert!(!client.is_lost());
        drop(run);
        assert!(client.is_lost());
    }

    #[tokio::test(start_paused = true)]
    async fn hearing_nothing_for_thirty_seconds_fails_what_waits() {
        let (client, _far) = over_a_network().await;
        let started = Instant::now();
        let error = in_time(client.workspace_capabilities()).await.unwrap_err();
        assert_eq!(started.elapsed().as_secs(), 30);
        assert!(error.to_string().contains("heard nothing"), "{error}");
        assert!(client.is_lost());
    }

    #[tokio::test(start_paused = true)]
    async fn a_picture_that_comes_slowly_is_no_silence_and_is_acknowledged() {
        let (client, mut far) = over_a_network().await;
        let (read, mut write) = tokio::io::split(far.get_mut());
        let mut read = BufReader::new(read);
        let service = async {
            let mut heard = String::new();
            while !heard.contains("\"watch\"") {
                heard.clear();
                read.read_line(&mut heard).await.unwrap();
            }
            let watch: Value = serde_json::from_str(&heard).unwrap();
            let id = watch["id"].as_u64().unwrap();
            let done = json!({"type": "response", "id": id, "result": {"ok": {"kind": "done"}}});
            let frame = json!({"type": "frame", "stream_id": id, "tab": "t1", "revision": 1});
            let mut said = format!("{done}\n{frame}\n").into_bytes();
            said.extend(ImageHeader::new(ImageKind::Watch, id, 8).unwrap().encode());
            write.write_all(&said).await.unwrap();
            for byte in 0..8 {
                tokio::time::sleep(Duration::from_secs(20)).await;
                write.write_all(&[byte]).await.unwrap();
            }
            let mut heard = Vec::new();
            while heard != SEEN {
                heard.clear();
                read.read_until(b'\n', &mut heard).await.unwrap();
            }
        };
        let tab = Tab("t1".into());
        let watching = async {
            let mut watch = client.watch("w1", &tab).await.unwrap();
            watch.next().await.unwrap().unwrap()
        };
        let (picture, ()) = in_time(async { tokio::join!(watching, service) }).await;
        assert_eq!(picture.image, [0, 1, 2, 3, 4, 5, 6, 7]);
    }
}
