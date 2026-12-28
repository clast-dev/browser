//! #694: a workspace without a session key ends when the reply that carries
//! its tokens was never written, since nobody can use it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine::DynEngine;
use clast_browser_engine_fake::FakeEngine;
use clast_browser_os::local::{Listener, Stream};
use clast_browser_protocol::{Op, PROTOCOL_VERSION, v4};
use clast_browser_sdk::{Client, Error, ErrorCode, WorkspaceEngine, WorkspaceOptions};
use clast_browser_service::{Service, SessionBrowsers, SessionLimits};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Shorter than the 5 s after which protocol 4 gives up a stalled write.
const SOON: Duration = Duration::from_secs(4);

struct Env {
    socket: PathBuf,
    token: String,
    service: Arc<Service>,
    owner: Client,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = Listener::bind(&socket).unwrap();
    let (service, token) = Service::new(FakeEngine, dir.path().join("files"));
    service.set_end_grace(Duration::ZERO);
    tokio::spawn(service.clone().serve(listener));
    let owner = Client::connect(&socket, &token).await.unwrap();
    Env {
        socket,
        token,
        service,
        owner,
        _dir: dir,
    }
}

fn private() -> WorkspaceOptions {
    WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test()
}

fn create(session_key: Option<&str>) -> Op {
    Op::CreatePrivateWorkspace {
        engine: Some(WorkspaceEngine::Chromium),
        session_key: session_key.map(str::to_owned),
        wait_ms: None,
    }
}

fn request(id: u64, op: Op) -> Vec<u8> {
    let mut line = serde_json::to_vec(&json!({"type": "request", "id": id, "op": op})).unwrap();
    line.push(b'\n');
    line
}

impl Env {
    async fn wire(&self, protocol: u32) -> BufReader<Stream> {
        let mut wire = BufReader::new(Stream::connect(&self.socket).await.unwrap());
        let hello = json!({"type": "hello", "protocol": protocol, "token": self.token});
        let hello = format!("{hello}\n");
        wire.get_mut().write_all(hello.as_bytes()).await.unwrap();
        assert_eq!(read(&mut wire).await["type"], "welcome");
        wire
    }

    async fn sessions(&mut self) -> Vec<String> {
        let sessions = self.owner.browser().list_sessions().await.unwrap();
        sessions.into_iter().map(|s| s.id).collect()
    }

    fn limit(&self, sessions: usize) {
        self.service.set_session_limits(SessionLimits {
            max_sessions: Some(sessions),
            ..SessionLimits::default()
        });
    }

    async fn assert_full(&mut self) {
        match self.owner.create_workspace_on(private()).await {
            Err(Error::Service(e)) if e.code == ErrorCode::OverBudget => {}
            other => panic!("{other:?}"),
        }
    }

    async fn assert_one_place_frees(&mut self) {
        let options = private().wait_for_room(SOON);
        self.owner.create_workspace_on(options).await.unwrap();
        self.assert_full().await;
    }
}

async fn read(wire: &mut BufReader<Stream>) -> Value {
    let mut line = String::new();
    wire.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn protocol_3_ends_a_workspace_whose_reply_was_never_written() {
    let mut env = start().await;
    let mut wire = env.wire(PROTOCOL_VERSION).await;
    // Protocol 3 answers one request at a time, so once nobody reads, the
    // last workspace made is the one whose reply is stuck. The replies to 600
    // requests fill any socket. On Windows the requests left over must fit the
    // pipe: a client's unfinished write would keep it open after the hang-up.
    let requests: Vec<u8> = (1..=600).flat_map(|id| request(id, create(None))).collect();
    let stalled = tokio::spawn(async move {
        wire.get_mut().write_all(&requests).await.unwrap();
        std::future::pending::<()>().await
    });
    // The service shares this test's one thread, so 100 answers without a new
    // workspace mean that it is stuck, not slow.
    let stuck = async {
        let mut made = Vec::new();
        let mut same = 0;
        while same < 100 {
            assert!(!stalled.is_finished(), "the client's connection ended");
            let now = env.sessions().await;
            same = if now.is_empty() || now != made {
                0
            } else {
                same + 1
            };
            made = now;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        made
    };
    let stuck = tokio::time::timeout(Duration::from_secs(60), stuck).await;
    let mut made = stuck.expect("the service stops at a reply nobody reads");
    env.limit(made.len());
    env.assert_full().await;

    stalled.abort();
    assert!(stalled.await.unwrap_err().is_cancelled());
    env.assert_one_place_frees().await;
    let left = env.sessions().await;
    let last = made.pop().unwrap();
    assert!(!left.contains(&last), "{last} still runs");
    assert!(made.iter().all(|id| left.contains(id)), "{left:?}");
}

/// Opens a protocol 4 connection whose client stopped reading, with a reply
/// for `op` queued behind one that does not fit the socket.
async fn stall_v4(env: &mut Env, op: Op) -> BufReader<Stream> {
    let big = env.owner.create_workspace_on(private()).await.unwrap();
    let mut agent = Client::connect(&env.socket, &big.token).await.unwrap();
    for _ in 0..8 {
        let url = format!("http://localhost/{}", "a".repeat(500_000));
        agent.open_tab(Some(&url)).await.unwrap();
    }
    let mut wire = env.wire(v4::PROTOCOL_VERSION).await;
    let list = Op::ListSessionTabs {
        session: big.workspace,
    };
    wire.get_mut().write_all(&request(1, list)).await.unwrap();
    // Its first byte: the write of the big reply is under way.
    wire.get_mut().read_exact(&mut [0]).await.unwrap();
    wire.get_mut().write_all(&request(2, op)).await.unwrap();
    let started = Instant::now();
    while env.sessions().await.len() < 2 {
        assert!(started.elapsed() < SOON);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    wire
}

#[tokio::test]
async fn protocol_4_ends_a_workspace_whose_reply_was_never_written() {
    let mut env = start().await;
    let wire = stall_v4(&mut env, create(None)).await;
    env.limit(2);
    env.assert_full().await;
    drop(wire);
    env.assert_one_place_frees().await;
}

/// #1049: its reply has no agent token to know it by.
#[tokio::test]
async fn the_persons_workspace_ends_too_when_its_reply_was_never_written() {
    let mut env = start().await;
    env.service.set_session_browsers(SessionBrowsers {
        launch: Box::new(|_| Box::pin(async { Ok(DynEngine::new(FakeEngine)) })),
        remove: Box::new(|_| Box::pin(async { Ok(()) })),
    });
    let wire = stall_v4(&mut env, Op::CreatePersonWorkspace {}).await;
    drop(wire);
    let started = Instant::now();
    while env.sessions().await.len() > 1 {
        assert!(started.elapsed() < SOON);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// #747: a pipe takes a write whole and sends it when there is room. The reply
/// to the workspace request is the one that waits here.
#[cfg(windows)]
#[tokio::test]
async fn a_reply_still_in_the_pipe_at_the_hang_up_was_not_written() {
    // What the pipe holds, and what the client's `BufReader` has it read ahead.
    const ROOM: usize = (64 << 10) + (8 << 10);
    // Less than the reply to a workspace request.
    const LEFT: usize = 100;

    for protocol in [PROTOCOL_VERSION, v4::PROTOCOL_VERSION] {
        let mut env = start().await;
        let big = env.owner.create_workspace_on(private()).await.unwrap();
        let mut agent = Client::connect(&env.socket, &big.token).await.unwrap();
        let mut reader = env.wire(protocol).await;
        let list = request(
            1,
            Op::ListSessionTabs {
                session: big.workspace,
            },
        );
        let mut size = async || {
            let mut line = String::new();
            reader.get_mut().write_all(&list).await.unwrap();
            reader.read_line(&mut line).await.unwrap();
            line.len()
        };
        let mut open = async |more: usize| {
            let url = format!("http://localhost/{}", "a".repeat(more));
            agent.open_tab(Some(&url)).await.unwrap();
        };
        open(0).await;
        let one = size().await;
        open(0).await;
        let two = size().await;
        open(ROOM - LEFT - two - (two - one)).await;
        assert_eq!(size().await, ROOM - LEFT);

        let mut wire = env.wire(protocol).await;
        wire.get_mut().write_all(&list).await.unwrap();
        let made = request(2, create(None));
        wire.get_mut().write_all(&made).await.unwrap();
        let started = Instant::now();
        while env.sessions().await.len() < 2 {
            assert!(started.elapsed() < SOON);
        }
        // The service shares this test's one thread, so it goes on to the
        // reply while it answers these.
        for _ in 0..50 {
            env.sessions().await;
        }
        env.limit(2);
        env.assert_full().await;
        drop(wire);
        env.assert_one_place_frees().await;
    }
}

#[tokio::test]
async fn protocol_4_keeps_a_keyed_workspace_whose_reply_was_never_written() {
    let mut env = start().await;
    let wire = stall_v4(&mut env, create(Some("k"))).await;
    let made = env.sessions().await;
    drop(wire);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.sessions().await, made);
}

/// Another client of the key may use a workspace whose key a newer one took.
#[tokio::test]
async fn protocol_4_keeps_an_unwritten_workspace_that_lost_its_key() {
    let mut env = start().await;
    let wire = stall_v4(&mut env, create(Some("k"))).await;
    let first = env.sessions().await.pop().unwrap();
    env.service.set_end_grace(Duration::from_secs(60));
    env.owner.browser().end_session(&first).await.unwrap();
    let options = private();
    let newer = env.owner.create_keyed_workspace("k", options).await;
    assert_ne!(newer.unwrap().workspace, first);
    env.owner.browser().cancel_end(&first).await.unwrap();
    let made = env.sessions().await;
    env.service.set_end_grace(Duration::ZERO);
    drop(wire);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.sessions().await, made);
}

#[tokio::test]
async fn a_workspace_whose_reply_was_written_stays() {
    let mut env = start().await;
    for protocol in [PROTOCOL_VERSION, v4::PROTOCOL_VERSION] {
        let mut wire = env.wire(protocol).await;
        wire.get_mut()
            .write_all(&request(1, create(None)))
            .await
            .unwrap();
        let reply = read(&mut wire).await;
        assert!(reply.to_string().contains("token"), "{reply}");
        drop(wire);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.sessions().await.len(), 2);
}
