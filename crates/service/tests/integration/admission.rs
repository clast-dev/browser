//! #628: past its limit of sessions or memory the service refuses a new
//! workspace at once, or keeps the request in line as long as it asked to.
//! Requests start in the order they came, and one that is cancelled, times
//! out or hangs up takes no place.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::{
    AgentGrant, Client, Error, ErrorBody, ErrorCode, Result, WaitingSession, WorkspaceEngine,
    WorkspaceGrant, WorkspaceOptions,
};
use clast_browser_service::{Service, SessionLimits};
use tokio::task::JoinHandle;

const MIB: u64 = 1 << 20;
const LONG: Duration = Duration::from_secs(60);

struct Env {
    socket: PathBuf,
    token: String,
    service: Arc<Service>,
    owner: Client,
    _dir: tempfile::TempDir,
}

async fn start(limits: SessionLimits) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, token) = Service::new(FakeEngine, dir.path().join("files"));
    service.set_end_grace(Duration::ZERO);
    service.set_session_limits(limits);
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

fn sessions(max: usize) -> SessionLimits {
    SessionLimits {
        max_sessions: Some(max),
        ..SessionLimits::default()
    }
}

fn private() -> WorkspaceOptions {
    WorkspaceOptions::new(WorkspaceEngine::Chromium).private_test()
}

fn full<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result.unwrap_err() {
        Error::Service(ErrorBody {
            code: ErrorCode::OverBudget,
            message,
        }) => message,
        other => panic!("{other:?}"),
    }
}

impl Env {
    /// Asks for a workspace on a connection of its own.
    fn ask(&self, options: WorkspaceOptions) -> JoinHandle<Result<WorkspaceGrant>> {
        let (socket, token) = (self.socket.clone(), self.token.clone());
        tokio::spawn(async move {
            let mut client = Client::connect(&socket, &token).await?;
            client.create_workspace_on(options).await
        })
    }

    fn ask_keyed(&self, key: &'static str) -> JoinHandle<Result<AgentGrant>> {
        let (socket, token) = (self.socket.clone(), self.token.clone());
        tokio::spawn(async move {
            let mut client = Client::connect(&socket, &token).await?;
            let options = private().wait_for_room(LONG);
            client.create_keyed_workspace(key, options).await
        })
    }

    async fn make(&mut self) -> Result<WorkspaceGrant> {
        self.owner.create_workspace_on(private()).await
    }

    /// The line once `count` requests wait in it, each refused once.
    async fn line(&mut self, count: usize) -> Vec<WaitingSession> {
        let started = Instant::now();
        loop {
            let line = self.owner.browser().waiting_sessions().await.unwrap();
            if line.len() == count && line.iter().all(|w| !w.reason.is_empty()) {
                return line;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{line:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn end(&mut self, id: &str) {
        self.owner.browser().end_session(id).await.unwrap();
    }
}

#[tokio::test]
async fn requests_past_the_session_limit_start_in_order_as_places_free() {
    let mut env = start(sessions(1)).await;
    let first = env.make().await.unwrap();
    let why = full(env.make().await);
    assert_eq!(why, "sessions running: 1 of at most 1");

    let second = env.ask(private().wait_for_room(LONG));
    env.line(1).await;
    // An ordinary workspace waits in the same line.
    let third = env.ask(WorkspaceOptions::default().wait_for_room(LONG));
    let line = env.line(2).await;
    assert_eq!(line[0].reason, "sessions running: 1 of at most 1");
    assert_eq!(
        line[1].reason,
        "sessions running: 1 of at most 1; waiting ahead: 1"
    );
    assert!(line[0].since_ms <= line[1].since_ms);

    // The running session still answers.
    let mut agent = Client::connect(&env.socket, &first.token).await.unwrap();
    let open = tokio::time::timeout(Duration::from_secs(5), agent.open_tab(None));
    open.await.unwrap().unwrap();

    env.end(&first.workspace).await;
    let second = second.await.unwrap().unwrap();
    env.line(1).await;
    assert!(!third.is_finished(), "one place freed, one request started");
    env.end(&second.workspace).await;
    let third = third.await.unwrap().unwrap();
    env.line(0).await;
    let running = env.owner.browser().list_sessions().await.unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, third.workspace);
}

#[tokio::test]
async fn a_cancelled_request_takes_no_place() {
    let mut env = start(sessions(1)).await;
    let first = env.make().await.unwrap();
    // Hangs up.
    let gone = env.ask(private().wait_for_room(LONG));
    env.line(1).await;
    // Cancelled on a connection that stays open.
    let kept = Client::connect_negotiated(&env.socket, &env.token)
        .await
        .unwrap();
    let mux = kept.multiplex().expect("the service speaks v4").clone();
    let cancelled = tokio::spawn(async move {
        let op = clast_browser_sdk::Op::CreatePrivateWorkspace {
            engine: None,
            session_key: None,
            wait_ms: Some(60_000),
        };
        mux.request(op).await.map(|_| ())
    });
    env.line(2).await;
    let last = env.ask(private().wait_for_room(LONG));
    env.line(3).await;

    gone.abort();
    cancelled.abort();
    let line = env.line(1).await;
    assert_eq!(line[0].reason, "sessions running: 1 of at most 1");
    env.end(&first.workspace).await;
    let last = last.await.unwrap().unwrap();
    let running = env.owner.browser().list_sessions().await.unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, last.workspace);
    drop(kept);
}

#[tokio::test]
async fn a_wait_ends_at_its_limit_and_with_the_service() {
    let mut env = start(sessions(1)).await;
    let first = env.make().await.unwrap();
    let short = env.ask(private().wait_for_room(Duration::from_millis(200)));
    let why = full(short.await.unwrap());
    assert_eq!(
        why,
        "waited 200 ms for a session: sessions running: 1 of at most 1"
    );
    env.line(0).await;
    for bad in [Duration::ZERO, Duration::from_secs(3601)] {
        let refused = env.ask(private().wait_for_room(bad)).await.unwrap();
        assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::BadRequest));
    }

    let waiting = env.ask(private().wait_for_room(LONG));
    env.line(1).await;
    env.service.close_browsers().await;
    let stopped = waiting.await.unwrap().unwrap_err();
    assert_eq!(stopped.code(), Some(ErrorCode::Engine), "{stopped}");
    env.line(0).await;
    drop(first);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_never_share_a_place() {
    let mut env = start(sessions(3)).await;
    let asked: Vec<_> = (0..16).map(|_| env.ask(private())).collect();
    let mut made = 0;
    for one in asked {
        match one.await.unwrap() {
            Ok(_) => made += 1,
            refused => drop(full(refused)),
        }
    }
    assert_eq!(made, 3);
    assert_eq!(env.owner.browser().list_sessions().await.unwrap().len(), 3);
}

/// A session is counted once at every moment: as many requests as there are
/// places all start, however they overlap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_fill_every_place() {
    for round in 0..40 {
        let env = start(SessionLimits {
            max_sessions: Some(8),
            max_memory: (round % 2 == 0).then_some(100 * MIB),
        })
        .await;
        env.service.set_memory_reading(Box::new(|| Some(MIB)));
        let asked: Vec<_> = (0..8).map(|_| env.ask(private())).collect();
        for one in asked {
            one.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn starts_pause_above_the_memory_limit_and_resume_below_it() {
    let mut env = start(SessionLimits {
        max_memory: Some(100 * MIB),
        ..SessionLimits::default()
    })
    .await;
    let used = Arc::new(AtomicU64::new(99 * MIB));
    let reading = used.clone();
    env.service
        .set_memory_reading(Box::new(move || match reading.load(Ordering::SeqCst) {
            0 => None,
            used => Some(used),
        }));
    let first = env.make().await.unwrap();

    used.store(100 * MIB, Ordering::SeqCst);
    let why = full(env.make().await);
    assert_eq!(why, "memory in use: 100 MiB, and the limit is 100 MiB");
    let waiting = env.ask(private().wait_for_room(LONG));
    env.line(1).await;
    // The running session keeps its place and answers.
    let mut agent = Client::connect(&env.socket, &first.token).await.unwrap();
    agent.open_tab(None).await.unwrap();
    // One that does not wait never goes ahead of one that does.
    used.store(MIB, Ordering::SeqCst);
    let why = full(env.make().await);
    assert_eq!(why, "requests waiting ahead: 1");
    waiting.await.unwrap().unwrap();
    env.make().await.unwrap();

    used.store(0, Ordering::SeqCst);
    let why = full(env.make().await);
    assert_eq!(
        why,
        "the memory in use could not be read, and a memory limit is set"
    );
}

#[tokio::test]
async fn a_session_key_resumes_without_a_place_and_waiters_with_one_key_share_it() {
    let mut env = start(sessions(1)).await;
    let first = env
        .owner
        .create_keyed_workspace("a", private())
        .await
        .unwrap();
    let again = env.owner.create_keyed_workspace("a", private()).await;
    assert_eq!(again.unwrap().workspace, first.workspace);

    let one = env.ask_keyed("b");
    env.line(1).await;
    let two = env.ask_keyed("b");
    env.line(2).await;
    env.end(&first.workspace).await;
    let (one, two) = (one.await.unwrap().unwrap(), two.await.unwrap().unwrap());
    assert_eq!(one.workspace, two.workspace);
    env.line(0).await;
}

/// A settled session gives its place up; the person's own window neither
/// takes one nor waits.
#[tokio::test]
async fn settled_sessions_and_the_persons_window_take_no_place() {
    let mut env = start(sessions(1)).await;
    let first = env.make().await.unwrap();
    let window = WorkspaceOptions::new(WorkspaceEngine::Hosted);
    env.owner.create_workspace_on(window).await.unwrap();
    full(env.make().await);

    let hour = Duration::from_secs(3600);
    env.service.settle_once(Duration::ZERO, hour).await;
    let second = env.make().await.unwrap();
    full(env.make().await);
    // Its agent comes back, over the limit; nothing evicts either session.
    let mut agent = Client::connect(&env.socket, &first.token).await.unwrap();
    agent.open_tab(None).await.unwrap();
    env.end(&second.workspace).await;
    let started = Instant::now();
    while env.owner.browser().list_sessions().await.unwrap().len() > 2 {
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let why = full(env.make().await);
    assert_eq!(why, "sessions running: 1 of at most 1");
}

#[tokio::test]
async fn only_the_owner_sees_the_line() {
    let mut env = start(sessions(1)).await;
    let first = env.make().await.unwrap();
    let mut agent = Client::connect(&env.socket, &first.token).await.unwrap();
    let refused = agent.browser().waiting_sessions().await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden));
}

/// The first look of a request that waits can take a second. One that does
/// not wait and comes meanwhile does not take the place from under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_does_not_wait_stays_behind_one_still_looking() {
    let mut env = start(SessionLimits {
        max_sessions: Some(1),
        max_memory: Some(100 * MIB),
    })
    .await;
    let looks = Arc::new(AtomicU64::new(0));
    let counted = looks.clone();
    env.service.set_memory_reading(Box::new(move || {
        if counted.fetch_add(1, Ordering::SeqCst) > 0 {
            return Some(MIB);
        }
        std::thread::sleep(Duration::from_millis(400));
        Some(100 * MIB)
    }));
    let waits = env.ask(private().wait_for_room(LONG));
    let started = Instant::now();
    while looks.load(Ordering::SeqCst) == 0 {
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    full(env.make().await);
    waits.await.unwrap().unwrap();
}

/// A Firefox host gets five seconds to end. Its place frees only then, also
/// after a start that failed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_firefox_place_frees_once_its_host_is_gone() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut env = start(sessions(1)).await;
    let dir = tempfile::tempdir().unwrap();
    let (host, gone) = (dir.path().join("host"), dir.path().join("gone"));
    let script = format!(
        "#!/bin/sh\ntrap 'sleep 0.5; touch {}; exit' TERM\nread token\necho no Firefox here\n\
         while :; do sleep 0.02; done\n",
        gone.display()
    );
    std::fs::write(&host, script).unwrap();
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cache = dir.path().to_owned();
    env.service
        .set_firefox_host(host, env.socket.clone(), cache, None);
    let firefox = WorkspaceOptions::new(WorkspaceEngine::Firefox).private_test();
    let failed = env.owner.create_workspace_on(firefox).await.unwrap_err();
    assert!(failed.to_string().contains("no Firefox here"), "{failed}");

    assert!(!gone.exists());
    let why = full(env.make().await);
    assert_eq!(why, "sessions running: 1 of at most 1");
    env.ask(private().wait_for_room(LONG))
        .await
        .unwrap()
        .unwrap();
    assert!(gone.exists(), "the place freed while the host still ran");
}
