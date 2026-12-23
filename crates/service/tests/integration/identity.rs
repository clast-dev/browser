//! #907: every session gets a color, glyph, silhouette and avatar seed the
//! service picks, and keeps what its agent reports about itself next to
//! what the service read of the connection's peer process.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::fake::FakeEngine;
use clast_browser_protocol::PROTOCOL_VERSION;
use clast_browser_sdk::{
    AgentContext, Client, Event, PidCheck, SessionIdentity, SessionInfo, WorkspaceOptions,
};
use clast_browser_service::Service;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

struct Env {
    socket: std::path::PathBuf,
    owner: Client,
    _service: Arc<Service<FakeEngine>>,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    service.set_end_grace(Duration::from_millis(50));
    tokio::spawn(service.clone().serve(listener));
    let owner = Client::connect(&socket, &owner).await.unwrap();
    Env {
        socket,
        owner,
        _service: service,
        _dir: dir,
    }
}

impl Env {
    async fn sessions(&mut self) -> Vec<SessionInfo> {
        self.owner.browser().list_sessions().await.unwrap()
    }

    async fn session(&mut self, id: &str) -> Option<SessionInfo> {
        self.sessions().await.into_iter().find(|s| s.id == id)
    }

    async fn identity(&mut self, id: &str) -> SessionIdentity {
        self.session(id).await.unwrap().identity.unwrap()
    }

    /// Waits for an ended session to be closed.
    async fn gone(&mut self, id: &str) {
        for _ in 0..200 {
            if self.session(id).await.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} was not closed");
    }
}

fn labelled(label: &str) -> AgentContext {
    AgentContext {
        client: Some("test".into()),
        pid: Some(std::process::id()),
        label: Some(label.into()),
        ..AgentContext::default()
    }
}

#[tokio::test]
async fn live_sessions_never_share_a_glyph_and_eight_never_share_a_color() {
    let mut env = start().await;
    let mut agents = Vec::new();
    for _ in 0..9 {
        let grant = env.owner.create_workspace().await.unwrap();
        let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();
        agent.report_context(labelled("board-drag")).await.unwrap();
        agents.push((grant.workspace, agent));
    }
    let all = env.sessions().await;
    let looks: Vec<_> = all.iter().map(|s| s.identity.clone().unwrap()).collect();
    let glyphs: std::collections::HashSet<_> = looks.iter().map(|i| i.glyph.clone()).collect();
    assert_eq!(glyphs.len(), 9, "{looks:?}");
    assert!(glyphs.contains("BD") && glyphs.contains("B2"), "{glyphs:?}");
    let colors: std::collections::HashSet<_> = looks[..8].iter().map(|i| i.color).collect();
    assert_eq!(colors.len(), 8, "{looks:?}");
    // The ninth shares a color, never that color's silhouette.
    let ninth = &looks[8];
    let twin = looks[..8].iter().find(|i| i.color == ninth.color).unwrap();
    assert_ne!(twin.silhouette, ninth.silhouette);

    // Reporting the same label again keeps the glyph.
    let (id, agent) = &mut agents[1];
    let before = env.identity(id).await;
    agent.report_context(labelled("board-drag")).await.unwrap();
    assert_eq!(env.identity(id).await, before);
}

#[tokio::test]
async fn a_client_sent_color_or_glyph_is_ignored() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let before = env.identity(&grant.workspace).await;

    let mut raw = tokio::io::BufReader::new(
        clast_browser_os::local::Stream::connect(&env.socket)
            .await
            .unwrap(),
    );
    let hello = format!(
        "{{\"type\":\"hello\",\"protocol\":{PROTOCOL_VERSION},\"token\":\"{}\"}}\n",
        grant.token
    );
    raw.get_mut().write_all(hello.as_bytes()).await.unwrap();
    let mut line = String::new();
    raw.read_line(&mut line).await.unwrap();
    assert!(line.contains("welcome"), "{line}");
    let color = (before.color + 3) % 8;
    let report = format!(
        "{{\"type\":\"request\",\"id\":1,\"op\":{{\"op\":\"report_context\",\"label\":\"quiet\",\
         \"color\":{color},\"glyph\":\"ZZ\",\"silhouette\":9,\"avatar_seed\":\"00\"}}}}\n"
    );
    raw.get_mut().write_all(report.as_bytes()).await.unwrap();
    line.clear();
    raw.read_line(&mut line).await.unwrap();
    assert!(line.contains(r#""kind":"done""#), "{line}");

    let after = env.identity(&grant.workspace).await;
    assert_eq!(
        after.glyph, "QU",
        "named after its label, not the sent glyph"
    );
    assert_eq!(
        (after.color, after.silhouette, &after.avatar_seed),
        (before.color, before.silhouette, &before.avatar_seed)
    );
    let agent = env.session(&grant.workspace).await.unwrap().agent.unwrap();
    assert_eq!(agent.reported.label.as_deref(), Some("quiet"));
}

#[tokio::test]
async fn a_reported_pid_is_checked_against_the_socket_peer() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();

    agent.report_context(labelled("honest")).await.unwrap();
    let info = env.session(&grant.workspace).await.unwrap().agent.unwrap();
    // The test process is the peer: it connected the socket itself.
    assert_eq!(info.pid, PidCheck::Verified, "{info:?}");
    assert_eq!(info.peer.pid, Some(std::process::id()));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert_eq!(
            info.peer.parent_pid,
            Some(std::os::unix::process::parent_id())
        );
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(info.peer.cwd.as_deref(), cwd.to_str());
    }

    let mut lie = labelled("honest");
    lie.pid = Some(1);
    agent.report_context(lie).await.unwrap();
    let info = env.session(&grant.workspace).await.unwrap().agent.unwrap();
    assert_eq!(info.pid, PidCheck::Mismatched, "{info:?}");
    assert_eq!(info.reported.pid, Some(1));
    assert_eq!(info.peer.pid, Some(std::process::id()), "the peer's own");
}

#[tokio::test]
async fn an_ended_session_frees_its_color_and_its_key_gets_it_back() {
    let mut env = start().await;
    let first = env
        .owner
        .create_keyed_workspace("thread-a", WorkspaceOptions::default())
        .await
        .unwrap();
    let other = env.owner.create_workspace().await.unwrap();
    let kept = env.identity(&first.workspace).await;
    assert_ne!(kept.color, env.identity(&other.workspace).await.color);

    // A resumed session is the same session, with the same identity.
    let again = env
        .owner
        .create_keyed_workspace("thread-a", WorkspaceOptions::default())
        .await
        .unwrap();
    assert_eq!(again.workspace, first.workspace);
    assert_eq!(env.identity(&first.workspace).await, kept);

    env.owner
        .browser()
        .end_session(&first.workspace)
        .await
        .unwrap();
    env.gone(&first.workspace).await;
    // Free now, but held for its key while others are free.
    let stranger = env.owner.create_workspace().await.unwrap();
    assert_ne!(env.identity(&stranger.workspace).await.color, kept.color);

    let back = env
        .owner
        .create_keyed_workspace("thread-a", WorkspaceOptions::default())
        .await
        .unwrap();
    assert_ne!(back.workspace, first.workspace, "a new session");
    let look = env.identity(&back.workspace).await;
    assert_eq!(
        look.color, kept.color,
        "within 2 min it gets its color back"
    );
    assert_eq!(look.avatar_seed, kept.avatar_seed, "seeded from the key");
}

#[tokio::test]
async fn a_tab_open_carries_its_sessions_identity() {
    let mut env = start().await;
    let grant = env.owner.create_workspace().await.unwrap();
    let mut agent = Client::connect(&env.socket, &grant.token).await.unwrap();
    agent.report_context(labelled("board-drag")).await.unwrap();
    let mut events = Client::connect(&env.socket, &grant.token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    agent.open_tab(None).await.unwrap();
    let opened = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Event::TabOpened { identity, .. } = opened else {
        panic!("{opened:?}");
    };
    assert_eq!(identity, Some(env.identity(&grant.workspace).await));
    assert_eq!(identity.unwrap().glyph, "BD");
}
