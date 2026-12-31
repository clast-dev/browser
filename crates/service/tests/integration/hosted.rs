//! #676: a hosted workspace over the socket. The fake engine stands in for
//! the app's page views: the host here is an SDK `host` connection that runs
//! each forwarded call on a `FakeContext` and reports what that context does,
//! the way a shell's view would. Agents use ordinary clients.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{AnchorMatch, Context, EngineError, TabEventKind, TabId};
use clast_browser_engine_fake::{FAKE_TITLE, FakeContext, FakeEngine};
use clast_browser_sdk::host::{
    Host, HostCall, HostCalls, HostDialog, HostEvent, HostFile, HostHeld, HostOp, HostResponseBody,
    HostResult, HostSender, HostText, HostTrafficPoint, ViewState,
};
use clast_browser_sdk::{
    AnchorLookup, Area, BrowserMode, Client, CloseReason, Compared, Condition, DialogKind,
    DriveInput, Endpoint, Error, ErrorBody, ErrorCode, Event, JoinRole, LoadState, MarkerOutline,
    NetworkFilter, NoteClaims, NoteImage, NoteMarkers, NoteStatus, Notice, OverlayItem,
    ProfileHost, ScriptsQuery, SecretValue, SnapshotScope, Step, Subscription, Tab, Target, Watch,
    WholeReason, WorkspaceEngine, WorkspaceOptions,
};
use clast_browser_service::Service;
use tokio::task::JoinHandle;

/// The DOM anchor the fake host reports with every pick.
const FAKE_ANCHOR: &str = r#"{"root":null,"path":[["div",0]],"tag":"div","text":"Project settings","context":{"kind":"heading","text":"Projects"}}"#;

struct Env {
    socket: std::path::PathBuf,
    service: Arc<Service>,
    owner: String,
    /// Each hosted workspace's host token, by its agent token.
    host_tokens: Mutex<std::collections::HashMap<String, String>>,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let (service, owner) = Service::new(FakeEngine, dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    Env {
        socket,
        service,
        owner,
        host_tokens: Mutex::default(),
        _dir: dir,
    }
}

impl Env {
    /// A new hosted workspace's agent token; [`Env::host`] attaches with
    /// its host token.
    async fn hosted_workspace(&self) -> String {
        let mut owner = Client::connect(&self.socket, &self.owner).await.unwrap();
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap();
        let mut hosts = self.host_tokens.lock().unwrap();
        hosts.insert(grant.token.clone(), grant.host_token);
        grant.token
    }

    fn host_token(&self, token: &str) -> String {
        self.host_tokens.lock().unwrap()[token].clone()
    }

    async fn client(&self, token: &str) -> Client {
        Client::connect(&self.socket, token).await.unwrap()
    }

    /// A host app whose views are a fresh fake context, for the workspace
    /// whose agent token is `token`.
    async fn host(&self, token: &str) -> FakeHost {
        FakeHost::connect(&self.socket, &self.host_token(token))
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn endpoint_mints_a_hosted_workspace_and_reuses_an_explicit_token() {
    let env = start().await;
    let state_dir = env.socket.parent().unwrap().to_owned();
    tokio::fs::write(state_dir.join("owner-token"), format!("{}\n", env.owner))
        .await
        .unwrap();
    let endpoint = Endpoint {
        socket: env.socket.clone(),
        state_dir: Some(state_dir),
        token: None,
        host_token: None,
    };
    let tokens = endpoint.hosted_workspace().await.unwrap();
    let token = tokens.token.clone().unwrap();
    let _host = FakeHost::connect(&env.socket, &tokens.host_token)
        .await
        .unwrap();
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(None).await.unwrap();
    assert_eq!(agent.list_tabs().await.unwrap()[0].tab, tab);

    let explicit = Endpoint {
        socket: env.socket.with_extension("missing"),
        state_dir: None,
        token: Some(token.clone()),
        host_token: Some(tokens.host_token.clone()),
    };
    let again = explicit.hosted_workspace().await.unwrap();
    assert_eq!(again.host_token, tokens.host_token);
    assert_eq!(again.token, Some(token.clone()));

    // The agents' token alone names a workspace the app cannot host: it is
    // refused, never replaced with a new workspace.
    let agent_only = Endpoint {
        host_token: None,
        ..endpoint.clone()
    };
    let agent_only = Endpoint {
        token: Some(token),
        ..agent_only
    };
    assert!(agent_only.hosted_workspace().await.is_err());
    // Only the first mint above made a workspace (w1).
    let mut owner = env.client(&env.owner).await;
    assert_eq!(owner.create_workspace().await.unwrap().workspace, "w2");
}

/// Ending a hosted session closes its tabs in the host app before the
/// host's connection goes (#905, codex review on 10832f00).
#[tokio::test]
async fn ending_a_hosted_session_closes_its_tabs_in_the_host() {
    let env = start().await;
    env.service.set_end_grace(Duration::ZERO);
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    agent.open_tab(None).await.unwrap();

    let mut owner = env.client(&env.owner).await;
    let id = owner.browser().list_sessions().await.unwrap()[0].id.clone();
    owner.browser().end_session(&id).await.unwrap();
    within("the host closes the tab", async {
        while !host.calls().contains(&HostOp::CloseTab) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    within("the session closes", async {
        while !owner.browser().list_sessions().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

async fn webkit_traffic_host(env: &Env, token: &str, caps: &[&str]) -> JoinHandle<()> {
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(token), "webkit", caps)
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Some(call) = calls.next_call().await.unwrap() {
            let point = HostTrafficPoint {
                log: call.tab.strip_prefix('t').unwrap().parse().unwrap(),
                documents: 1,
                requests: 1,
                messages: 0,
            };
            let result = match call.call {
                HostOp::OpenTab { .. } => HostResult::Done,
                HostOp::ResponseBody { request, max_bytes } => {
                    assert_eq!((&*request, max_bytes), ("1", 1 << 20));
                    HostResult::ResponseBody {
                        body: Box::new(HostResponseBody {
                            url: "http://shop.test/app.js".into(),
                            text: Some("window.app = 1;".into()),
                            base64: None,
                            truncated: false,
                        }),
                    }
                }
                HostOp::TrafficPoint => HostResult::TrafficPoint { point },
                HostOp::TrafficSince { .. } => HostResult::TrafficSince {
                    requests: Vec::new(),
                    now: point,
                    dropped: 0,
                    navigated: false,
                    missed_events: false,
                },
                other => panic!("unexpected host call: {other:?}"),
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    })
}

#[tokio::test]
async fn webkit_traffic_cursors_are_tab_scoped() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = webkit_traffic_host(&env, &token, &["open", "network", "traffic"]).await;
    let mut agent = env.client(&token).await;
    let first = agent.open_tab(None).await.unwrap();
    let other = agent.open_tab(None).await.unwrap();
    let cursor = agent
        .inspect()
        .network(&first, NetworkFilter::default())
        .await
        .unwrap()
        .cursor
        .unwrap();
    let since = NetworkFilter {
        since: Some(&cursor),
        ..Default::default()
    };
    assert!(agent.inspect().network(&first, since).await.is_ok());
    assert_eq!(
        agent
            .inspect()
            .network(&other, since)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::UnknownCursor)
    );
    host.abort();
}

#[tokio::test]
async fn webkit_serves_a_response_body_through_the_host_and_scripts_stay_unsupported() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "network", "traffic", "response_body"];
    let host = webkit_traffic_host(&env, &token, &caps).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(None).await.unwrap();
    let body = agent
        .inspect()
        .response_body(&tab, "1", None)
        .await
        .unwrap();
    assert_eq!(body.text.unwrap().text, "window.app = 1;");
    assert_eq!(
        agent
            .inspect()
            .scripts(&tab, ScriptsQuery::default())
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Unsupported)
    );
    host.abort();
}

/// A host from before the call cannot parse it, so it never gets it.
#[tokio::test]
async fn a_host_that_does_not_declare_response_bodies_is_not_sent_one() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = webkit_traffic_host(&env, &token, &["open", "network", "traffic"]).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(None).await.unwrap();
    let refused = agent
        .inspect()
        .response_body(&tab, "1", None)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
    assert!(!host.is_finished(), "the host connection stays up");
    host.abort();
}

#[tokio::test]
async fn an_old_host_with_markers_does_not_receive_overlay_calls() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = webkit_traffic_host(&env, &token, &["open", "markers"]).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(None).await.unwrap();
    let clast_browser_sdk::Role::Workspace { workspace } = agent.role() else {
        unreachable!()
    };
    let mut owner = env.client(&env.owner).await;
    let feature = owner
        .browser()
        .issue_grant(workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let mut client = env.client(&feature.token).await;
    assert_eq!(
        client.overlay().set(&tab, 1, &[]).await.unwrap_err().code(),
        Some(ErrorCode::Unsupported)
    );
    assert_eq!(
        client.overlay().clear(&tab).await.unwrap_err().code(),
        Some(ErrorCode::Unsupported)
    );
    assert!(!host.is_finished(), "the host connection stays up");
    host.abort();
}

/// #878: a host that puts idle tabs to rest by itself hears again and again
/// that a held session's tabs stay awake, also while a browser that hangs holds
/// up the freezing of others.
#[tokio::test]
async fn a_hung_browser_does_not_keep_a_held_sessions_host_waiting() {
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    let chromium = WorkspaceOptions::new(WorkspaceEngine::Chromium);
    let grant = owner.create_workspace_on(chromium).await.unwrap();
    let mut hung = env.client(&grant.token).await;
    let stuck = "http://fixture.test/stuckfreeze";
    hung.open_tab(Some(stuck)).await.unwrap();

    let token = env.hosted_workspace().await;
    let names = ["open", "snapshot", "tab_order", "freeze"];
    let host = Host::connect(&env.socket, &env.host_token(&token), "firefox", &names).await;
    let (mut calls, sender) = host.unwrap();
    let mut next = async || within("a call", calls.next_call()).await.unwrap().unwrap();
    let mut agent = env.client(&token).await;
    let opening = tokio::spawn(async move { (agent.open_tab(Some("http://a/")).await, agent) });
    let open = next().await;
    let done = || Ok(HostResult::Done);
    sender.reply(open.id, 1, done()).await.unwrap();
    let (tab, mut agent) = opening.await.unwrap();
    let reason = clast_browser_sdk::HumanReason::Login;
    agent
        .request_human(&tab.unwrap(), reason, None)
        .await
        .unwrap();

    let idle = Duration::from_millis(200);
    let freezing = tokio::spawn(env.service.clone().freeze_idle_tabs(idle));
    for _ in 0..5 {
        let call = next().await;
        assert_eq!(call.call, HostOp::Wake);
        sender.reply(call.id, 1, done()).await.unwrap();
    }
    freezing.abort();
}

/// #789: a load that waits for the tab's turn at the host is refused after a
/// takeover, also one that ended before the turn came.
#[tokio::test]
async fn a_load_waiting_for_a_hosts_turn_does_not_outlive_a_takeover() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let names = ["open", "navigate", "snapshot", "tab_order"];
    let host_token = env.host_token(&token);
    let host = Host::connect(&env.socket, &host_token, "firefox", &names).await;
    let (mut calls, sender) = host.unwrap();
    let mut next = async || within("a call", calls.next_call()).await.unwrap().unwrap();
    let done = || Ok(HostResult::Done);

    let mut agent = env.client(&token).await;
    let opening = tokio::spawn(async move { (agent.open_tab(Some("http://a/")).await, agent) });
    sender.reply(next().await.id, 1, done()).await.unwrap();
    let (tab, mut agent) = opening.await.unwrap();
    let tab = tab.unwrap();
    let snapshotting = |mut reader: Client| {
        let tab = tab.clone();
        tokio::spawn(async move { reader.snapshot(&tab).await })
    };
    let snapshot = || {
        Ok(HostResult::Snapshot {
            held: None,
            url: "http://a/".into(),
            content: "- document".into(),
        })
    };

    // The host is at a snapshot, and the load waits for it.
    let reading = snapshotting(env.client(&token).await);
    let ahead = next().await;
    assert!(matches!(ahead.call, HostOp::Snapshot { .. }), "{ahead:?}");
    let loading = {
        let (mut loader, tab) = (env.client(&token).await, tab.clone());
        tokio::spawn(async move { loader.navigate(&tab, "http://b/").await })
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(!loading.is_finished());
    let mut person = env.client(&host_token).await;
    person.browser().take_over(&tab).await.unwrap();
    person.browser().hand_back(&tab).await.unwrap();
    let refused = within("the refusal", loading).await.unwrap().unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));
    sender.reply(ahead.id, 1, snapshot()).await.unwrap();
    reading.await.unwrap().unwrap();

    // The person's own waits for its turn too, and runs.
    person.browser().take_over(&tab).await.unwrap();
    let reading = snapshotting(env.client(&token).await);
    let ahead = next().await;
    assert!(matches!(ahead.call, HostOp::Snapshot { .. }), "{ahead:?}");
    let own = tab.clone();
    let loading = tokio::spawn(async move { (person.navigate(&own, "http://c/").await, person) });
    tokio::time::sleep(Duration::from_millis(250)).await;
    sender.reply(ahead.id, 1, snapshot()).await.unwrap();
    reading.await.unwrap().unwrap();
    let load = next().await;
    let url = "http://c/".to_owned();
    assert_eq!(load.call, HostOp::Navigate { url });
    sender.reply(load.id, 1, done()).await.unwrap();
    let (loaded, mut person) = loading.await.unwrap();
    loaded.unwrap();

    // So does the agent's, sent after the hand-back.
    person.browser().hand_back(&tab).await.unwrap();
    let loading = tokio::spawn(async move { agent.navigate(&tab, "http://d/").await });
    let load = next().await;
    let url = "http://d/".to_owned();
    assert_eq!(load.call, HostOp::Navigate { url });
    sender.reply(load.id, 1, done()).await.unwrap();
    loading.await.unwrap().unwrap();
}

/// The app side: a fake context behind a host connection.
struct FakeHost {
    ctx: Arc<FakeContext>,
    /// Every call the service forwarded, in order.
    log: Arc<Mutex<Vec<HostCall>>>,
    /// Commits a new document just before this many marker calls run.
    race_markers: Arc<Mutex<usize>>,
    /// Omits the anchor from snapshots while the native DOM still has it.
    hide_anchor: Arc<AtomicBool>,
    /// Removes the anchor from the page: snapshots and the DOM lack it.
    remove_anchor: Arc<AtomicBool>,
    /// Receives calls but never answers them.
    stall: Arc<AtomicBool>,
    /// Keeps the view's events from the service.
    mute: Arc<AtomicBool>,
    /// Holds back the answer to `open_tab` while set.
    hold_open: Arc<AtomicBool>,
    /// Refuses every `open_tab` while set.
    reject_open: Arc<AtomicBool>,
    /// Does not read the next call while set.
    pause: Arc<AtomicBool>,
    sender: HostSender,
    tasks: Vec<JoinHandle<()>>,
}

type Ids = Arc<Mutex<Vec<(String, TabId)>>>;

impl FakeHost {
    async fn connect(
        socket: &std::path::Path,
        token: &str,
    ) -> Result<Self, clast_browser_sdk::Error> {
        Self::connect_with(socket, token, false).await
    }

    async fn connect_with(
        socket: &std::path::Path,
        token: &str,
        hold_open: bool,
    ) -> Result<Self, clast_browser_sdk::Error> {
        let caps = [
            "open",
            "navigate",
            "history",
            "snapshot",
            "snapshot_root",
            "input",
            "pick",
            "screenshot",
            "markers",
            "anchor",
            "anchor_lookup",
            "overlay",
        ];
        let (mut calls, sender) = Host::connect(socket, token, "webkit", &caps).await?;
        let host = FakeHost {
            ctx: Arc::new(FakeContext::default()),
            log: Arc::default(),
            race_markers: Arc::default(),
            hide_anchor: Arc::default(),
            remove_anchor: Arc::default(),
            stall: Arc::default(),
            mute: Arc::default(),
            hold_open: Arc::new(AtomicBool::new(hold_open)),
            reject_open: Arc::default(),
            pause: Arc::default(),
            sender: sender.clone(),
            tasks: Vec::new(),
        };
        let ids: Ids = Arc::default();
        let (relayed, mut committed) =
            tokio::sync::watch::channel(std::collections::HashMap::new());
        let relay = tokio::spawn(relay(
            host.ctx.clone(),
            ids.clone(),
            sender.clone(),
            host.mute.clone(),
            relayed,
        ));
        let mute = host.mute.clone();
        let (ctx, log, stall) = (host.ctx.clone(), host.log.clone(), host.stall.clone());
        let (hold, reject) = (host.hold_open.clone(), host.reject_open.clone());
        let pause = host.pause.clone();
        let race_markers = host.race_markers.clone();
        let hide_anchor = host.hide_anchor.clone();
        let remove_anchor = host.remove_anchor.clone();
        let serve = tokio::spawn(async move {
            loop {
                // Reads only while not paused: a paused host leaves calls in
                // the socket. (`next_call` is cancellation safe.)
                let call = loop {
                    if pause.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                    let next = tokio::time::timeout(Duration::from_millis(20), calls.next_call());
                    if let Ok(call) = next.await {
                        break call;
                    }
                };
                let Ok(Some(call)) = call else {
                    break;
                };
                log.lock().unwrap().push(call.clone());
                // A host skips a call the service stopped waiting for.
                if stall.load(Ordering::SeqCst) || call.expired() {
                    continue;
                }
                let opens = matches!(call.call, HostOp::OpenTab { .. });
                while opens && hold.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if opens && reject.load(Ordering::SeqCst) {
                    let no = error(ErrorCode::Engine, "no view");
                    let _ = sender.reply(call.id, 0, Err(no)).await;
                    continue;
                }
                let race = matches!(call.call, HostOp::SetMarkers { .. }) && {
                    let mut left = race_markers.lock().unwrap();
                    let race = *left > 0;
                    *left = left.saturating_sub(1);
                    race
                };
                let anchor = (
                    hide_anchor.load(Ordering::SeqCst),
                    remove_anchor.load(Ordering::SeqCst),
                );
                let (revision, result) = run(&ctx, &ids, &sender, &call, race, anchor).await;
                // A view reports a new document before its navigation is
                // answered; the relay is a task of its own and may lag.
                let navigates = matches!(call.call, HostOp::Navigate { .. });
                if navigates && result.is_ok() && !mute.load(Ordering::SeqCst) {
                    let _ = committed
                        .wait_for(|tabs| tabs.get(&call.tab).is_some_and(|r| *r >= revision))
                        .await;
                }
                let _ = sender.reply(call.id, revision, result).await;
            }
        });
        Ok(FakeHost {
            tasks: vec![relay, serve],
            ..host
        })
    }

    async fn connect_rejecting(socket: &std::path::Path, token: &str) -> Self {
        // Held until the flag is set, so no open is answered before it is.
        let host = Self::connect_with(socket, token, true).await.unwrap();
        host.reject_open.store(true, Ordering::SeqCst);
        host.hold_open.store(false, Ordering::SeqCst);
        host
    }

    fn fake_tab(&self, tab: &str) -> TabId {
        // The fake mints t1, t2 in the order tabs open, as the service does.
        TabId(tab.to_owned())
    }

    async fn revision(&self, tab: &str) -> u64 {
        self.ctx
            .tab_info(&self.fake_tab(tab))
            .await
            .unwrap()
            .revision
    }

    fn calls(&self) -> Vec<HostOp> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.call.clone())
            .collect()
    }

    /// The app quits: its connection closes without a goodbye.
    async fn quit(self) {
        for t in &self.tasks {
            t.abort();
        }
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

fn error(code: ErrorCode, message: &str) -> ErrorBody {
    ErrorBody {
        code,
        message: message.into(),
    }
}

fn failed(e: EngineError) -> ErrorBody {
    match e {
        EngineError::StaleRef(r) => error(ErrorCode::StaleRef, &r),
        EngineError::UnknownRef(r) => error(ErrorCode::UnknownRef, &r),
        EngineError::NavigationFailed(m) => error(ErrorCode::NavigationFailed, &m),
        e => error(ErrorCode::Engine, &e.to_string()),
    }
}

/// Runs one call on the fake context: the host's reply revision and result.
async fn run(
    ctx: &FakeContext,
    ids: &Ids,
    sender: &HostSender,
    call: &HostCall,
    race: bool,
    (hidden, removed): (bool, bool),
) -> (u64, Result<HostResult, ErrorBody>) {
    let fake = |service: &str| {
        let ids = ids.lock().unwrap();
        ids.iter()
            .find(|(s, _)| s == service)
            .map(|(_, f)| f.clone())
    };
    if let HostOp::OpenTab { url } = &call.call {
        let id = ctx.open_tab(url.as_deref()).await.unwrap();
        ids.lock().unwrap().push((call.tab.clone(), id.clone()));
        let info = ctx.tab_info(&id).await.unwrap();
        // The view reports its title once it has loaded.
        let title = HostEvent::Title {
            url: info.url,
            title: FAKE_TITLE.into(),
        };
        let _ = sender.event(&call.tab, title).await;
        return (info.revision, Ok(HostResult::Done));
    }
    let Some(tab) = fake(&call.tab) else {
        return (0, Err(error(ErrorCode::UnknownTab, &call.tab)));
    };
    let revision = || async { ctx.tab_info(&tab).await.map_or(0, |i| i.revision) };
    if race {
        ctx.reload(&tab).await.unwrap();
    }
    if let Some(expected) = call.revision
        && expected != revision().await
    {
        let e = error(ErrorCode::StaleRevision, "the page changed");
        return (revision().await, Err(e));
    }
    let done = |r: Result<(), EngineError>| r.map(|()| HostResult::Done).map_err(failed);
    let result = match &call.call {
        HostOp::OpenTab { .. } => unreachable!("handled above"),
        HostOp::CloseTab => done(ctx.close_tab(&tab).await),
        HostOp::Navigate { url } => done(ctx.navigate(&tab, url).await),
        HostOp::Back => done(ctx.back(&tab).await),
        HostOp::Forward => done(ctx.forward(&tab).await),
        HostOp::Reload => done(ctx.reload(&tab).await),
        HostOp::Stop => done(ctx.stop(&tab).await),
        HostOp::Snapshot { root, .. } => match root {
            Some(r) => ctx.snapshot_root(&tab, r).await,
            None => ctx.snapshot(&tab).await,
        }
        .map(|s| HostResult::Snapshot {
            held: None,
            content: if hidden || removed {
                "- document".into()
            } else {
                s.text
            },
            url: s.url,
        })
        .map_err(failed),
        // The fake has no input: a click lands when its ref is current.
        HostOp::Click { r#ref } => done(ctx.is_visible(&tab, r#ref).await.map(|_| ())),
        // A capture bigger than a client's request limit.
        HostOp::Screenshot { .. } => Ok(HostResult::Screenshot {
            png_base64: "QUJD".repeat(1 << 20),
            element: None,
            geometry: None,
        }),
        HostOp::Type { .. } => Ok(HostResult::Done),
        HostOp::PickStart { .. } => done(ctx.pick_start(&tab).await),
        HostOp::PickCancel => done(ctx.pick_cancel(&tab).await),
        HostOp::SetMarkers { markers } => {
            let mut anchored = Vec::new();
            for marker in markers {
                if ctx
                    .is_visible(&tab, &marker.r#ref)
                    .await
                    .is_ok_and(|visible| visible)
                {
                    anchored.push(marker.note.clone());
                }
            }
            let (drawn, hidden) = if hidden {
                (Vec::new(), anchored)
            } else {
                (anchored, Vec::new())
            };
            Ok(HostResult::Markers { drawn, hidden })
        }
        // The anchor names the page's one element until it is gone.
        HostOp::FindAnchor { anchor } => {
            assert_eq!(anchor, FAKE_ANCHOR);
            let found = if removed {
                Ok(None)
            } else {
                ctx.locate(&tab, "button").await
            };
            found
                .map(|found| HostResult::Found {
                    r#ref: found.map(|found| found.r#ref),
                    more: false,
                })
                .map_err(failed)
        }
        HostOp::LookupAnchor { anchor } => {
            assert_eq!(anchor, FAKE_ANCHOR);
            ctx.locate(&tab, "button")
                .await
                .map(|found| HostResult::AnchorMatch {
                    outcome: match found {
                        Some(found) if !removed => AnchorMatch::Found { r#ref: found.r#ref },
                        _ => AnchorMatch::Missing,
                    },
                })
                .map_err(failed)
        }
        HostOp::SetOverlay { layer, items } => ctx
            .set_overlay(&tab, layer, call.revision.unwrap(), items)
            .await
            .map(HostResult::OverlayPlacement)
            .map_err(failed),
        HostOp::ClearOverlay { layer } => ctx
            .clear_overlay(&tab, layer)
            .await
            .map(|()| HostResult::Done)
            .map_err(failed),
        HostOp::Wake => ctx
            .reload(&tab)
            .await
            .map(|()| HostResult::Reloaded {
                url: "woken".into(),
            })
            .map_err(failed),
        other => Err(error(ErrorCode::Unsupported, &format!("{other:?}"))),
    };
    let result = match (&call.call, result) {
        (HostOp::Wake, Ok(HostResult::Reloaded { .. })) => {
            let url = ctx.tab_info(&tab).await.unwrap().url;
            Ok(HostResult::Reloaded { url })
        }
        (_, r) => r,
    };
    (revision().await, result)
}

/// Reports what the fake context's pages do, as a view's events.
async fn relay(
    ctx: Arc<FakeContext>,
    ids: Ids,
    sender: HostSender,
    mute: Arc<AtomicBool>,
    // The revision last reported for each tab.
    committed: tokio::sync::watch::Sender<std::collections::HashMap<String, u64>>,
) {
    let mut events = ctx.events().unwrap();
    while let Ok(event) = events.recv().await {
        let service = {
            let ids = ids.lock().unwrap();
            ids.iter()
                .find(|(_, f)| *f == event.tab)
                .map(|(s, _)| s.clone())
        };
        let (Some(tab), false) = (service, mute.load(Ordering::SeqCst)) else {
            continue;
        };
        let info = ctx.tab_info(&event.tab).await;
        let mut revision = None;
        let host_event = match event.kind {
            TabEventKind::NavigationCommitted { url, .. } => {
                let info = info.unwrap();
                revision = Some(info.revision);
                HostEvent::Committed {
                    url,
                    revision_hint: info.revision,
                    can_go_back: info.can_go_back,
                    can_go_forward: info.can_go_forward,
                    initiator: None,
                }
            }
            TabEventKind::NavigationStarted { url } => HostEvent::NavigationStarted { url },
            TabEventKind::UrlChanged { url } => HostEvent::UrlChanged {
                url,
                can_go_back: None,
                can_go_forward: None,
            },
            TabEventKind::TitleChanged { url, title } => HostEvent::Title { url, title },
            TabEventKind::Load(s) => HostEvent::LoadState {
                state: match s {
                    clast_browser_engine::LoadState::Loading => LoadState::Loading,
                    clast_browser_engine::LoadState::Interactive => LoadState::Interactive,
                    clast_browser_engine::LoadState::Complete => LoadState::Complete,
                },
            },
            TabEventKind::Picked {
                r#ref,
                bounds: b,
                revision,
                extend,
                in_row,
                ..
            } => HostEvent::Picked {
                r#ref,
                bounds: clast_browser_sdk::Bounds {
                    x: b.x,
                    y: b.y,
                    width: b.width,
                    height: b.height,
                },
                revision,
                anchor: Some(FAKE_ANCHOR.into()),
                extend,
                in_row,
            },
            TabEventKind::PickCancelled => HostEvent::PickCancelled,
            _ => continue,
        };
        let _ = sender.event(&tab, host_event).await;
        if let Some(revision) = revision {
            committed.send_modify(|tabs| {
                tabs.insert(tab, revision);
            });
        }
    }
}

/// Fails a call that never finishes: a deadlock or a lost reply. Not a speed
/// limit; a loaded host took over 5 s for a 3 MB screenshot through the fake.
async fn within<T>(what: &str, f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), f)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// Polls the async condition until it holds.
macro_rules! eventually {
    ($what:expr, $cond:expr) => {
        within($what, async {
            while !$cond {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    };
}

async fn next_event(events: &mut Subscription, mut want: impl FnMut(&Event) -> bool) -> Event {
    within("an event", async {
        loop {
            let event = events.next().await.unwrap().expect("the stream is open");
            if want(&event) {
                return event;
            }
        }
    })
    .await
}

fn ref_of(content: &str) -> String {
    let start = content.find("[ref=").unwrap() + "[ref=".len();
    content[start..].split(']').next().unwrap().to_owned()
}

#[tokio::test]
async fn hosted_overlay_preserves_ref_scope_and_clears_on_disconnect_and_revocation() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent
        .open_tab(Some("https://fixture.test/a"))
        .await
        .unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap();
    let reference = ref_of(&snapshot.content.text);
    let items = [
        OverlayItem {
            r#ref: reference.clone(),
            badge: Some("x".repeat(100)),
            outline: true,
        },
        OverlayItem {
            r#ref: "e1".into(),
            badge: None,
            outline: true,
        },
    ];
    let clast_browser_sdk::Role::Workspace { workspace } = agent.role() else {
        unreachable!()
    };
    let workspace = workspace.clone();
    let mut owner = env.client(&env.owner).await;
    let feature = owner
        .browser()
        .issue_grant(&workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let mut client = env.client(&feature.token).await;
    let placement = client
        .overlay()
        .set(&tab, snapshot.revision, &items)
        .await
        .unwrap();
    assert_eq!(placement.drawn, [reference]);
    assert_eq!(placement.missing, ["e1"]);
    let first_layer = host
        .log
        .lock()
        .unwrap()
        .iter()
        .find_map(|call| match &call.call {
            HostOp::SetOverlay { layer, items } => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].r#ref, "e1");
                assert_eq!(items[0].badge.as_ref().unwrap().len(), 32);
                Some(layer.clone())
            }
            _ => None,
        })
        .unwrap();
    assert!(first_layer.parse::<u64>().is_ok());
    assert_ne!(first_layer, feature.grant);
    let other = agent
        .open_tab(Some("https://fixture.test/b"))
        .await
        .unwrap();
    let other_snapshot = agent.snapshot(&other).await.unwrap();
    let other_items = [OverlayItem {
        r#ref: ref_of(&other_snapshot.content.text),
        ..items[0].clone()
    }];
    client
        .overlay()
        .set(&other, other_snapshot.revision, &other_items)
        .await
        .unwrap();
    drop(client);
    let count_clears = || {
        host.log
            .lock()
            .unwrap()
            .iter()
            .filter(|call| matches!(&call.call, HostOp::ClearOverlay { .. }))
            .count()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while count_clears() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut client = env.client(&feature.token).await;
    client
        .overlay()
        .set(&tab, snapshot.revision, &items)
        .await
        .unwrap();
    client
        .overlay()
        .set(&other, other_snapshot.revision, &other_items)
        .await
        .unwrap();
    owner
        .browser()
        .revoke_grant(Some(&workspace), &feature.grant)
        .await
        .unwrap();
    assert_eq!(count_clears(), 4);
    let layers: Vec<_> = host
        .log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|call| match &call.call {
            HostOp::ClearOverlay { layer } => Some(layer.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(layers[..2], [first_layer.clone(), first_layer]);
    assert_eq!(layers[2], layers[3]);
    assert_ne!(layers[1], layers[2]);
    assert!(client.list_tabs().await.is_err());
    assert_eq!(agent.list_tabs().await.unwrap()[0].tab, tab);
}

#[tokio::test]
async fn clearing_a_hosted_overlay_leaves_another_live_feature_layer_on_the_tab() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(None).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap();
    let items = [OverlayItem {
        r#ref: ref_of(&snapshot.content.text),
        badge: None,
        outline: true,
    }];
    let clast_browser_sdk::Role::Workspace { workspace } = agent.role() else {
        unreachable!()
    };
    let mut owner = env.client(&env.owner).await;
    let first = owner
        .browser()
        .issue_grant(workspace, "Reporter", JoinRole::Feature)
        .await
        .unwrap();
    let second = owner
        .browser()
        .issue_grant(workspace, "Reviewer", JoinRole::Feature)
        .await
        .unwrap();
    let mut first = env.client(&first.token).await;
    let mut second = env.client(&second.token).await;
    first
        .overlay()
        .set(&tab, snapshot.revision, &items)
        .await
        .unwrap();
    second
        .overlay()
        .set(&tab, snapshot.revision, &items)
        .await
        .unwrap();

    let called_layers: Vec<_> = host
        .log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|call| match &call.call {
            HostOp::SetOverlay { layer, .. } => Some(layer.clone()),
            _ => None,
        })
        .collect();
    let page = TabId("t1".into());
    assert_eq!(called_layers.len(), 2);
    assert_eq!(host.ctx.overlay_layers(&page).unwrap(), called_layers);
    first.overlay().clear(&tab).await.unwrap();
    assert_eq!(host.ctx.overlay_layers(&page).unwrap(), called_layers[1..]);
    assert_eq!(first.list_tabs().await.unwrap()[0].tab, tab);
    assert_eq!(second.list_tabs().await.unwrap()[0].tab, tab);
}

#[tokio::test]
async fn a_tab_grant_uses_hosted_anchors_only_on_its_shared_tabs() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let mut client = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let url = Some("https://fixture.test/a");
    let tab = client.open_tab(url).await.unwrap();
    let other = client.open_tab(url).await.unwrap();
    client.pick_start(&tab).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = next_event(&mut events, |e| matches!(e, Event::Picked { .. })).await
    else {
        unreachable!()
    };

    let share = host.browser().share_tab(&tab).await.unwrap();
    let mut scoped = Client::claim_tab(&env.socket, &share.code).await.unwrap();
    assert_eq!(
        scoped
            .overlay()
            .set(&tab, revision, &[])
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        scoped.overlay().clear(&tab).await.unwrap_err().code(),
        Some(ErrorCode::Forbidden)
    );
    let anchor = scoped.anchors().picked(&tab, &r#ref).await.unwrap();
    assert_eq!(
        scoped.anchors().lookup(&tab, &anchor).await.unwrap(),
        AnchorLookup::Found {
            r#ref: r#ref.clone(),
            revision
        }
    );
    assert_eq!(
        scoped
            .anchors()
            .lookup(&other, &anchor)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        scoped
            .anchors()
            .picked(&other, &r#ref)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn a_shared_tab_grant_cannot_attach_as_an_app() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _app = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let tab = host.open_tab(None).await.unwrap();
    let share = host.browser().share_tab(&tab).await.unwrap();
    let scoped = Client::claim_tab(&env.socket, &share.code).await.unwrap();
    let refused = clast_browser_sdk::AppHost::attach(scoped, None).await;
    assert_eq!(refused.err().unwrap().code(), Some(ErrorCode::Forbidden));
}

#[tokio::test]
async fn an_old_host_cannot_receive_an_anchor_lookup() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let (_calls, sender) = Host::connect(
        &env.socket,
        &env.host_token(&token),
        "webkit",
        &["open", "anchor"],
    )
    .await
    .unwrap();
    let mut client = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let tab = Tab("old-host-tab".into());
    sender
        .event(&tab.0, HostEvent::Opened { opener: None })
        .await
        .unwrap();
    next_event(&mut events, |e| matches!(e, Event::TabOpened { .. })).await;
    let anchor = clast_browser_sdk::ElementAnchor::from_pick(
        "about:blank".into(),
        clast_browser_sdk::Untrusted {
            origin: "unknown".into(),
            nonce: "fixture".into(),
            text: FAKE_ANCHOR.into(),
        },
    );
    assert_eq!(
        client
            .anchors()
            .lookup(&tab, &anchor)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Unsupported)
    );
    assert!(client.tab_info(&tab).await.is_ok());
}

/// Pins the person's draft `text` on the first element of `tab`.
async fn draft(host: &mut Client, tab: &Tab, text: &str) -> String {
    let snap = host.snapshot(tab).await.unwrap();
    let r#ref = ref_of(&snap.content.text);
    let note = host
        .notes()
        .create_note(tab, &r#ref, snap.revision, text, false);
    note.await.unwrap().note
}

/// Each note the person sees: its id and status.
async fn statuses(host: &mut Client) -> Vec<(String, NoteStatus)> {
    let notes = host.notes().list_notes(true).await.unwrap();
    notes.into_iter().map(|n| (n.note, n.status)).collect()
}

/// #567: the claim hands over the drafts the tab had when it was copied, and
/// its agent works only with that tab's notes.
#[tokio::test]
async fn claiming_a_code_sends_its_tabs_notes_and_no_others() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let mut window = env.client(&token).await;
    let url = Some("http://fixture.test/a");
    let tab = window.open_tab(url).await.unwrap();
    let other = window.open_tab(url).await.unwrap();
    let first = draft(&mut host, &tab, "make it blue").await;
    let second = draft(&mut host, &tab, "and bigger").await;
    let elsewhere = draft(&mut host, &other, "not for this agent").await;

    let share = host.browser().share_tab_with_notes(&tab).await.unwrap();
    assert_eq!(share.notes, 2);
    let later = draft(&mut host, &tab, "written after the copy").await;
    let all = [&first, &second, &elsewhere, &later].map(|id| (id.clone(), NoteStatus::Draft));
    assert_eq!(statuses(&mut host).await, all, "copying sends nothing");

    let mut pairing = Client::pair(&env.socket).await.unwrap();
    let grant = pairing.claim_tab_grant(&share.code).await.unwrap();
    let mut agent = env.client(&grant.token).await;
    let mut events = env.client(&grant.token).await.subscribe().await.unwrap();
    let got = agent.notes().list_notes(true).await.unwrap();
    let texts: Vec<_> = got.iter().map(|n| (&*n.text, n.status)).collect();
    assert_eq!(
        texts,
        [
            ("make it blue", NoteStatus::Open),
            ("and bigger", NoteStatus::Open)
        ]
    );
    assert!(got.iter().all(|n| !n.element.text.is_empty()));

    let request = got[0].request_revision.unwrap();
    agent
        .notes()
        .acknowledge_note_at(&first, request)
        .await
        .unwrap();
    agent
        .notes()
        .answer_note_at(&first, request, "Blue now")
        .await
        .unwrap();
    assert_eq!(
        statuses(&mut host).await[0],
        (first.clone(), NoteStatus::Answered)
    );

    // Notes on another tab, sent or not, and this tab's drafts stay out.
    let sent = host.notes().send_tab_notes(&other).await.unwrap();
    let request = sent[0].request_revision.unwrap();
    for note in [&elsewhere, &later] {
        for error in [
            agent.notes().acknowledge_note_at(note, request).await.err(),
            agent
                .notes()
                .answer_note_at(note, request, "Hi")
                .await
                .err(),
            agent
                .notes()
                .note_image(note, NoteImage::Pinned)
                .await
                .err(),
        ] {
            assert_eq!(error.unwrap().code(), Some(ErrorCode::Forbidden), "{note}");
        }
    }
    assert_eq!(agent.notes().list_notes(false).await.unwrap().len(), 2);

    // A later Send reaches it as it does any agent; the other tab's did not.
    host.notes().send_tab_notes(&tab).await.unwrap();
    let mut heard = Vec::new();
    while heard.last() != Some(&later) {
        let event = next_event(&mut events, |e| matches!(e, Event::NoteChanged { .. })).await;
        if let Event::NoteChanged { note, .. } = event {
            heard.push(note);
        }
    }
    assert!(!heard.contains(&elsewhere), "{heard:?}");
}

/// #567: sharing a tab without its notes tells the agent nothing of those
/// sent there before, also not of their captures. What the person sends to it
/// arrives, a note they pick up again included.
#[tokio::test]
async fn a_plain_share_leaves_earlier_notes_out() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let mut window = env.client(&token).await;
    let url = Some("http://fixture.test/a");
    let tab = window.open_tab(url).await.unwrap();
    let old = draft(&mut host, &tab, "an old customer note").await;
    let sent = host.notes().send_notes().await.unwrap();
    let request = sent[0].request_revision.unwrap();

    let share = host.browser().share_tab(&tab).await.unwrap();
    let mut pairing = Client::pair(&env.socket).await.unwrap();
    let grant = pairing.claim_tab_grant(&share.code).await.unwrap();
    let mut agent = env.client(&grant.token).await;
    let mut events = env.client(&grant.token).await.subscribe().await.unwrap();
    assert!(agent.notes().list_notes(false).await.unwrap().is_empty());
    for error in [
        agent.notes().acknowledge_note_at(&old, request).await.err(),
        agent
            .notes()
            .note_image(&old, NoteImage::Pinned)
            .await
            .err(),
    ] {
        assert_eq!(error.unwrap().code(), Some(ErrorCode::Forbidden));
    }
    // The window's own agent works on it: this one hears nothing of that.
    window
        .notes()
        .acknowledge_note_at(&old, request)
        .await
        .unwrap();
    window
        .notes()
        .answer_note_at(&old, request, "Done")
        .await
        .unwrap();

    let new = draft(&mut host, &tab, "for this agent").await;
    host.notes().send_tab_notes(&tab).await.unwrap();
    let heard = next_event(&mut events, |e| matches!(e, Event::NoteChanged { .. })).await;
    assert!(matches!(heard, Event::NoteChanged { note, .. } if note == new));
    host.notes()
        .reply_note(&old, request, "Look again")
        .await
        .unwrap();
    let listed = agent.notes().list_notes(false).await.unwrap();
    let ids: Vec<_> = listed.into_iter().map(|n| n.note).collect();
    assert_eq!(ids, [old, new]);
}

#[tokio::test]
async fn linked_notes_only_show_the_members_reached_by_each_code() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut person = env.client(&env.host_token(&token)).await;
    let mut workspace = env.client(&token).await;
    let tab = workspace
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let first = draft(&mut person, &tab, "Make it taller").await;
    let claim = async |person: &mut Client| {
        let share = person.browser().share_tab_with_notes(&tab).await.unwrap();
        Client::pair(&env.socket)
            .await
            .unwrap()
            .claim_tab_grant(&share.code)
            .await
            .unwrap()
    };
    let earlier = claim(&mut person).await;
    let mut earlier = env.client(&earlier.token).await;
    let seen = earlier.notes().list_notes(true).await.unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].note, first);
    workspace
        .notes()
        .acknowledge_note_at(&first, 2)
        .await
        .unwrap();
    person.browser().stop_sharing(&tab).await.unwrap();
    let second = draft(&mut person, &tab, "Make it wider").await;
    let third = draft(&mut person, &tab, "Make it round").await;
    let later = claim(&mut person).await;
    let mut events = env.client(&later.token).await.subscribe().await.unwrap();
    let mut later = env.client(&later.token).await;
    let private = draft(&mut person, &tab, "Keep private").await;
    let ids = [first.clone(), second.clone(), third.clone()];

    for agent in [&mut workspace, &mut later] {
        let error = agent.notes().link_notes(&ids).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Forbidden));
        let error = agent.notes().unlink_note(&second).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Forbidden));
    }

    // The second code can see one of these two notes, whose view stays a singleton.
    person.notes().link_notes(&ids[..2]).await.unwrap();
    let unexpected = tokio::time::timeout(Duration::from_millis(150), events.next()).await;
    assert!(
        unexpected.is_err(),
        "a hidden member caused a notification: {unexpected:?}"
    );
    person.notes().link_notes(&ids).await.unwrap();
    let change = Event::NoteGroupChanged { tab: tab.0.clone() };
    assert_eq!(
        next_event(&mut events, |e| matches!(e, Event::NoteGroupChanged { .. })).await,
        change
    );
    let seen = workspace.notes().list_notes(true).await.unwrap();
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter()
            .all(|n| n.note != private && n.group.as_ref() == Some(&first))
    );
    let seen = later.notes().list_notes(true).await.unwrap();
    assert_eq!(
        seen.iter().map(|n| n.note.as_str()).collect::<Vec<_>>(),
        [&second, &third]
    );
    assert!(seen.iter().all(|n| n.group.as_ref() == Some(&second)));

    let ack = later.notes().acknowledge_note_at(&second, 2).await.unwrap();
    assert_eq!(ack.group.as_ref(), Some(&second));
    next_event(&mut events, |e| {
        assert!(!matches!(e, Event::NoteGroupChanged { .. }), "duplicate refresh");
        matches!(e, Event::NoteChanged { note, status: NoteStatus::Acknowledged, .. } if note == &second)
    })
    .await;
    let answer = later
        .notes()
        .answer_note_at(&second, 2, "Wider now")
        .await
        .unwrap();
    assert_eq!(answer.group.as_ref(), Some(&second));
    let forbidden = later
        .notes()
        .answer_note_at(&first, 2, "Taller now")
        .await
        .unwrap_err();
    assert_eq!(forbidden.code(), Some(ErrorCode::Forbidden));
    person.notes().unlink_note(&third).await.unwrap();
    let seen = later.notes().list_notes(true).await.unwrap();
    assert!(seen.iter().all(|n| n.group.is_none()));
    workspace
        .notes()
        .answer_note_at(&first, 2, "Taller now")
        .await
        .unwrap();
    person.notes().reopen_note(&first).await.unwrap();
    assert_eq!(later.notes().list_notes(true).await.unwrap(), seen);
    let open = person.notes().send_note_again(&first).await.unwrap();
    assert_eq!(open.request_revision, Some(4));
    let seen = later.notes().list_notes(true).await.unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen[..2].iter().all(|n| n.group.as_ref() == Some(&first)));
    assert_eq!(seen[2].group, None);
    let unlinked = person.notes().unlink_note(&first).await.unwrap();
    assert_eq!(unlinked[0].group, None);
    let seen = later.notes().list_notes(true).await.unwrap();
    assert!(seen.iter().all(|n| n.group.is_none()));
}

#[tokio::test]
async fn note_replies_and_events_hide_a_private_group_leader() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let host = env.host_token(&token);
    let mut person = env.client(&host).await;
    let mut agent = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let mut panel = env.client(&host).await.subscribe().await.unwrap();
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let page = agent.snapshot(&tab).await.unwrap();
    let first = draft(&mut agent, &tab, "First agent draft").await;
    let reference = ref_of(&page.content.text);
    let private = person
        .notes()
        .create_grouped_note(&first, &tab, &reference, page.revision, "Private", false)
        .await
        .unwrap();
    let other = agent
        .notes()
        .create_grouped_note(
            &first,
            &tab,
            &reference,
            page.revision,
            "Other agent draft",
            false,
        )
        .await
        .unwrap();
    agent.notes().send_tab_notes(&tab).await.unwrap();
    person.notes().unlink_note(&first).await.unwrap();
    let ack = agent
        .notes()
        .acknowledge_note_at(&other.note, 2)
        .await
        .unwrap();
    assert_eq!(ack.group, None);
    let answer = agent
        .notes()
        .answer_note_at(&other.note, 2, "Done")
        .await
        .unwrap();
    assert_eq!(answer.group, None);
    let done = |e: &Event| matches!(e, Event::NoteChanged { note, status: NoteStatus::Answered, .. } if note == &other.note);
    let change = Event::NoteGroupChanged { tab: tab.0.clone() };
    assert_eq!(
        next_event(&mut events, |e| matches!(e, Event::NoteGroupChanged { .. })).await,
        change
    );
    next_event(&mut events, |e| {
        assert!(
            !matches!(e, Event::NoteGroupChanged { .. }),
            "duplicate refresh"
        );
        done(e)
    })
    .await;
    next_event(&mut panel, |e| e == &change).await;

    // Removing the private draft leaves the agent's visible note ungrouped.
    person.notes().unlink_note(&private.note).await.unwrap();
    next_event(&mut panel, |e| e == &change).await;
    let unexpected = tokio::time::timeout(Duration::from_millis(150), events.next()).await;
    assert!(
        unexpected.is_err(),
        "a private change sent a refresh: {unexpected:?}"
    );
}

#[tokio::test]
async fn unlinking_agent_drafts_refreshes_the_agents_group() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut person = env.client(&env.host_token(&token)).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let first = draft(&mut agent, &tab, "First agent draft").await;
    let page = agent.snapshot(&tab).await.unwrap();
    let reference = ref_of(&page.content.text);
    agent
        .notes()
        .create_grouped_note(
            &first,
            &tab,
            &reference,
            page.revision,
            "Second agent draft",
            false,
        )
        .await
        .unwrap();
    let grouped = agent.notes().list_notes(true).await.unwrap();
    assert_eq!(grouped.len(), 2);
    assert!(
        grouped
            .iter()
            .all(|note| note.group.as_ref() == Some(&first))
    );
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    person.notes().unlink_note(&first).await.unwrap();
    assert_eq!(
        next_event(&mut events, |e| matches!(e, Event::NoteGroupChanged { .. })).await,
        Event::NoteGroupChanged { tab: tab.0 }
    );
    let ungrouped = agent.notes().list_notes(true).await.unwrap();
    assert_eq!(ungrouped.len(), 2);
    assert!(ungrouped.iter().all(|note| note.group.is_none()));
}

/// #782: the person learns which sent note no tab agent has, and can send it
/// to the one that came later.
#[tokio::test]
async fn a_note_whose_agent_is_gone_is_unreached_until_it_is_sent_again() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let mut window = env.client(&token).await;
    let url = Some("http://fixture.test/a");
    let tab = window.open_tab(url).await.unwrap();
    let events = env.client(&env.host_token(&token)).await;
    let mut events = events.subscribe().await.unwrap();
    let mut others = env.client(&token).await.subscribe().await.unwrap();
    let reach = |e: &Event| *e == Event::SharesChanged;

    let share = host.browser().share_tab(&tab).await.unwrap();
    let mut first = Client::claim_tab(&env.socket, &share.code).await.unwrap();
    next_event(&mut events, reach).await;
    let note = draft(&mut host, &tab, "make it blue").await;
    assert_eq!(
        unreached(&mut host).await,
        [""; 0],
        "a draft waits for nobody"
    );
    host.notes().send_tab_notes(&tab).await.unwrap();
    assert_eq!(unreached(&mut host).await, [""; 0]);

    host.browser().stop_sharing(&tab).await.unwrap();
    next_event(&mut events, reach).await;
    assert!(first.list_tabs().await.is_err());
    assert_eq!(unreached(&mut host).await, [&*note]);

    let share = host.browser().share_tab(&tab).await.unwrap();
    let mut pairing = Client::pair(&env.socket).await.unwrap();
    let grant = pairing.claim_tab_grant(&share.code).await.unwrap();
    let mut second = env.client(&grant.token).await;
    next_event(&mut events, reach).await;
    assert_eq!(second.notes().list_notes(false).await.unwrap(), []);
    assert_eq!(unreached(&mut host).await, [&*note]);
    // Watching the tab's notes gives the later agent none it had not got; an
    // agent of the whole workspace has them all.
    for (token, left) in [(&grant.token, vec![&*note]), (&token, vec![])] {
        let watcher = env.client(token).await;
        let mut claims = NoteClaims::open(watcher, "agent").await.unwrap();
        claims.claim(&tab).await.unwrap();
        assert_eq!(unreached(&mut host).await, left);
        claims.release(&tab).await.unwrap();
    }
    // The window's own agent reads it, and only the person is told.
    let read = window.notes().list_notes(false).await.unwrap();
    assert!(read[0].note == note && !read[0].unreached);
    for agent in [&mut window, &mut second] {
        let refused = agent.notes().send_note_again(&note).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Forbidden));
    }

    let before = read[0].request_revision.unwrap();
    let sent = host.notes().send_note_again(&note).await.unwrap();
    assert_eq!(sent.request_revision, Some(before + 1));
    let got = second.notes().list_notes(false).await.unwrap();
    assert_eq!(got[0].text, "make it blue");
    assert_eq!(unreached(&mut host).await, [""; 0]);
    second
        .notes()
        .acknowledge_note_at(&note, before + 1)
        .await
        .unwrap();
    let refused = host.notes().send_note_again(&note).await.unwrap_err();
    assert_eq!(
        refused.code(),
        Some(ErrorCode::NoteState),
        "it was taken on"
    );
    let window = host.browser();
    window.revoke_grant(None, &grant.grant).await.unwrap();
    next_event(&mut events, reach).await;

    let taken = |e: &Event| {
        assert_ne!(*e, Event::SharesChanged, "agents learn nothing of shares");
        let status = NoteStatus::Acknowledged;
        matches!(e, Event::NoteChanged { status: s, .. } if *s == status)
    };
    next_event(&mut others, taken).await;
}

/// The notes the person is told no tab agent has.
async fn unreached(host: &mut Client) -> Vec<String> {
    let notes = host.notes().list_notes(true).await.unwrap();
    let unreached = notes.into_iter().filter(|n| n.unreached);
    unreached.map(|n| n.note).collect()
}

/// #567: a note sent while nobody was there goes with the code too.
#[tokio::test]
async fn a_code_hands_over_notes_nobody_took_on() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let mut window = env.client(&token).await;
    let url = Some("http://fixture.test/a");
    let tab = window.open_tab(url).await.unwrap();
    let waiting = draft(&mut host, &tab, "nobody took this on").await;
    host.notes().send_notes().await.unwrap();
    let copied = draft(&mut host, &tab, "copied, then sent").await;
    let share = host.browser().share_tab_with_notes(&tab).await.unwrap();
    assert_eq!(share.notes, 1, "the first is no draft any more");
    host.notes().send_notes().await.unwrap();
    let mut agent = Client::claim_tab(&env.socket, &share.code).await.unwrap();
    let listed = agent.notes().list_notes(false).await.unwrap();
    let ids: Vec<_> = listed.into_iter().map(|n| n.note).collect();
    assert_eq!(ids, [waiting, copied]);
}

/// #567: a code that ends unclaimed leaves the notes private.
#[tokio::test]
async fn a_code_nobody_claims_leaves_its_notes_drafts() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let mut host = env.client(&env.host_token(&token)).await;
    let mut window = env.client(&token).await;
    let url = Some("http://fixture.test/a");
    let tab = window.open_tab(url).await.unwrap();
    let note = draft(&mut host, &tab, "make it blue").await;
    let private = [(note, NoteStatus::Draft)];

    env.service.set_share_code_ttl(Duration::ZERO);
    let expired = host.browser().share_tab_with_notes(&tab).await.unwrap();
    let refused = Client::claim_tab(&env.socket, &expired.code).await;
    assert_eq!(refused.err().unwrap().code(), Some(ErrorCode::InvalidCode));
    assert_eq!(statuses(&mut host).await, private);
    env.service.set_share_code_ttl(Duration::from_secs(600));
    let replaced = host.browser().share_tab_with_notes(&tab).await.unwrap();
    // The tab menu's Copy for Agent hands over no notes.
    let plain = host.browser().share_tab(&tab).await.unwrap();
    assert_eq!(plain.notes, 0);
    let refused = Client::claim_tab(&env.socket, &replaced.code).await;
    assert_eq!(refused.err().unwrap().code(), Some(ErrorCode::InvalidCode));
    assert_eq!(statuses(&mut host).await, private);

    let mut agent = Client::claim_tab(&env.socket, &plain.code).await.unwrap();
    assert!(agent.notes().list_notes(true).await.unwrap().is_empty());
    assert_eq!(statuses(&mut host).await, private);
}

#[tokio::test]
async fn a_hosted_pick_outside_the_snapshot_can_pin_a_note() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let mut client = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let tab = client
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap();
    let old_ref = ref_of(&client.snapshot(&tab).await.unwrap().content.text);
    first.quit().await;
    eventually!("host loss", client.snapshot(&tab).await.is_err());
    let host = env.host(&token).await;
    // This host can pick a live element that its semantic snapshot omits.
    host.hide_anchor.store(true, Ordering::SeqCst);
    client.pick_start(&tab).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = next_event(&mut events, |e| matches!(e, Event::Picked { .. })).await
    else {
        unreachable!()
    };
    let snap = client.snapshot(&tab).await.unwrap();
    assert_eq!(snap.revision, revision);
    assert!(
        r#ref.contains('~'),
        "a scoped ref from the replacement host"
    );
    assert!(!snap.content.text.contains("[ref="), "{snap:?}");
    for (invalid, expected) in [
        (&*old_ref, ErrorCode::StaleRef),
        ("e999999", ErrorCode::UnknownRef),
    ] {
        let err = client
            .notes()
            .create_note(&tab, invalid, revision, "unknown", false)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(expected));
    }

    let note = client
        .notes()
        .create_note(&tab, &r#ref, revision, "Check this", false)
        .await
        .unwrap();
    assert_eq!(note.r#ref, r#ref);
    // #822: labelled from the picked element's DOM, not "Picked element".
    assert_eq!(
        note.element.text,
        r#"div "Project settings" under heading "Projects""#
    );
    let ids = [note.note.clone()];
    let markers = client.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(markers.hidden, ids);
    assert!(markers.missing.is_empty());

    // The fake host drops the original anchor without navigating.
    host.ctx.forget_refs(&host.fake_tab(&tab.0)).await.unwrap();
    let markers = client.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(markers.missing, ids);
    assert_eq!(client.tab_info(&tab).await.unwrap().revision, revision);

    let request = client.notes().send_notes().await.unwrap()[0]
        .request_revision
        .unwrap();
    client
        .notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();
    // #821: in a new document the DOM anchor finds the element again.
    client
        .navigate(&tab, "http://fixture.test/a")
        .await
        .unwrap();
    let markers = client.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(markers.hidden, ids);
    let answer = client
        .notes()
        .answer_note_at(&note.note, request, "Still here")
        .await
        .unwrap();
    assert!(!answer.answer.unwrap().element_missing);
    // #950: on another page, even another site's lookalike, the note is
    // elsewhere and cannot be answered there.
    for page in ["http://fixture.test/b", "http://other.test/a"] {
        client.navigate(&tab, page).await.unwrap();
        let markers = client.notes().set_note_markers(&tab, &ids).await.unwrap();
        assert_eq!(markers.elsewhere, ids, "{page}");
        assert!(markers.missing.is_empty(), "{page}");
        let err = client
            .notes()
            .answer_note_at(&note.note, request, "Here?")
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::WrongPage), "{page}");
        assert!(err.to_string().contains("http://fixture.test/a"), "{err}");
    }
    // Back on the note's page, with the element removed.
    host.remove_anchor.store(true, Ordering::SeqCst);
    client
        .navigate(&tab, "http://fixture.test/a")
        .await
        .unwrap();
    let markers = client.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(markers.missing, ids);
    let answer = client
        .notes()
        .answer_note_at(&note.note, request, "Removed it")
        .await
        .unwrap();
    assert!(answer.answer.unwrap().element_missing);
    host.quit().await;
}

#[tokio::test]
async fn note_markers_replace_and_distinguish_hidden_and_missing_in_a_hosted_tab() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut client = env.client(&token).await;
    let tab = client.open_tab(None).await.unwrap();
    let other_tab = client.open_tab(None).await.unwrap();
    let snap = client.snapshot(&tab).await.unwrap();
    let note = client
        .notes()
        .create_note(
            &tab,
            &ref_of(&snap.content.text),
            snap.revision,
            "Check it",
            false,
        )
        .await
        .unwrap()
        .note;
    let other_snap = client.snapshot(&other_tab).await.unwrap();
    let other = client
        .notes()
        .create_note(
            &other_tab,
            &ref_of(&other_snap.content.text),
            other_snap.revision,
            "Other tab",
            false,
        )
        .await
        .unwrap()
        .note;

    let reply = client
        .notes()
        .set_note_markers(
            &tab,
            &[note.clone(), other.clone(), "absent".into(), note.clone()],
        )
        .await
        .unwrap();
    assert_eq!(reply.drawn, std::slice::from_ref(&note));
    assert!(reply.hidden.is_empty());
    assert_eq!(reply.missing, [other, "absent".into()]);
    let call = host.log.lock().unwrap().last().unwrap().clone();
    assert_eq!(call.revision, Some(host.revision(&tab.0).await));
    let HostOp::SetMarkers { markers } = call.call else {
        panic!("expected marker replacement");
    };
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].note, note);
    assert!(!markers[0].r#ref.contains('~'), "host gets its local ref");

    host.hide_anchor.store(true, Ordering::SeqCst);
    let reply = client
        .notes()
        .set_note_markers(&tab, std::slice::from_ref(&note))
        .await
        .unwrap();
    assert!(reply.drawn.is_empty());
    assert_eq!(reply.hidden, std::slice::from_ref(&note));
    assert!(reply.missing.is_empty());
    host.hide_anchor.store(false, Ordering::SeqCst);

    // The note's own page, with its element gone.
    host.remove_anchor.store(true, Ordering::SeqCst);
    let page = client.tab_info(&tab).await.unwrap().url;
    client.navigate(&tab, &page).await.unwrap();
    let reply = client
        .notes()
        .set_note_markers(&tab, std::slice::from_ref(&note))
        .await
        .unwrap();
    assert!(reply.drawn.is_empty());
    assert!(reply.hidden.is_empty());
    assert_eq!(reply.missing, [note]);
    assert_eq!(
        host.calls().pop().unwrap(),
        HostOp::SetMarkers { markers: vec![] }
    );

    client.notes().set_note_markers(&tab, &[]).await.unwrap();
    assert_eq!(
        host.calls().pop().unwrap(),
        HostOp::SetMarkers { markers: vec![] }
    );
    host.quit().await;
}

#[tokio::test]
async fn note_markers_merge_shared_elements_without_naming_a_private_draft() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let mut person = env.client(&env.host_token(&token)).await;
    let tab = agent.open_tab(None).await.unwrap();
    let first = draft(&mut person, &tab, "First request").await;
    let second = draft(&mut person, &tab, "Second request").await;
    person.notes().send_tab_notes(&tab).await.unwrap();
    let private = draft(&mut person, &tab, "Private request").await;
    let ids = [first.clone(), second.clone(), private.clone()];
    let outline = MarkerOutline::Note {
        note: second.clone(),
        reveal: true,
    };

    let placed = person
        .notes()
        .set_note_markers_outlined(&tab, &ids, Some(outline.clone()))
        .await
        .unwrap();
    assert_eq!(placed.drawn, ids);
    assert_eq!(
        placed.together,
        [vec![second.clone(), first.clone(), private.clone()]]
    );
    let HostOp::SetMarkers { markers } = host.calls().pop().unwrap() else {
        panic!("expected marker replacement");
    };
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].note, format!("{second} +2"));
    assert!(markers[0].outline && markers[0].reveal);

    host.hide_anchor.store(true, Ordering::SeqCst);
    let placed = agent
        .notes()
        .set_note_markers_outlined(&tab, &ids, Some(outline.clone()))
        .await
        .unwrap();
    assert!(placed.drawn.is_empty());
    assert_eq!(placed.hidden, [first.clone(), second.clone()]);
    assert_eq!(placed.together, [vec![second.clone(), first.clone()]]);
    assert_eq!(placed.missing, [private]);
    assert!(placed.elsewhere.is_empty());
    let HostOp::SetMarkers { markers } = host.calls().pop().unwrap() else {
        panic!("expected marker replacement");
    };
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].note, format!("{second} +1"));
    let absent = "absent".to_owned();
    let placed_without_draft = agent
        .notes()
        .set_note_markers_outlined(&tab, &[first, second, absent.clone()], Some(outline))
        .await
        .unwrap();
    assert_eq!(
        placed_without_draft,
        NoteMarkers {
            missing: vec![absent],
            ..placed
        }
    );
    host.quit().await;
}

#[tokio::test]
async fn note_markers_outline_an_opened_note_or_the_picked_element() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut client = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let tab = client.open_tab(None).await.unwrap();
    let snap = client.snapshot(&tab).await.unwrap();
    let note = client
        .notes()
        .create_note(
            &tab,
            &ref_of(&snap.content.text),
            snap.revision,
            "Check it",
            false,
        )
        .await
        .unwrap()
        .note;
    let last_markers = || match host.calls().pop() {
        Some(HostOp::SetMarkers { markers }) => markers,
        other => panic!("expected marker replacement, got {other:?}"),
    };

    // Opening a note outlines it even when the caller left it out.
    let reply = client
        .notes()
        .set_note_markers_outlined(
            &tab,
            &[],
            Some(MarkerOutline::Note {
                note: note.clone(),
                reveal: true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply.drawn, std::slice::from_ref(&note));
    let markers = last_markers();
    assert_eq!(markers.len(), 1);
    assert!(markers[0].outline && markers[0].reveal, "{markers:?}");

    // While a note is written, the picked element is outlined without a badge.
    client.pick_start(&tab).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = next_event(&mut events, |e| matches!(e, Event::Picked { .. })).await
    else {
        unreachable!()
    };
    client
        .notes()
        .set_note_markers_outlined(
            &tab,
            std::slice::from_ref(&note),
            Some(MarkerOutline::Picked {
                r#ref: r#ref.clone(),
                revision,
                others: Vec::new(),
            }),
        )
        .await
        .unwrap();
    let markers = last_markers();
    assert_eq!(markers.len(), 2, "{markers:?}");
    assert!(!markers[0].outline, "the note keeps a plain badge");
    assert_eq!((markers[1].note.as_str(), markers[1].outline), ("", true));
    assert!(!markers[1].r#ref.contains('~'), "host gets its local ref");

    // A ref the picker never issued, or one from an older page, outlines nothing.
    for (r#ref, revision) in [("e999999".to_owned(), revision), (r#ref, revision + 1)] {
        client
            .notes()
            .set_note_markers_outlined(
                &tab,
                std::slice::from_ref(&note),
                Some(MarkerOutline::Picked {
                    r#ref,
                    revision,
                    others: Vec::new(),
                }),
            )
            .await
            .unwrap();
        assert!(last_markers().iter().all(|marker| !marker.outline));
    }
    host.quit().await;
}

#[tokio::test]
async fn note_markers_outline_and_number_the_picked_group_in_order() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut client = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let tab = client.open_tab(None).await.unwrap();
    let local_revision = host.revision(&tab.0).await;
    let mut selected = Vec::new();
    let mut revision = 0;
    for (index, reference) in ["e12", "e2", "e10"].into_iter().enumerate() {
        host.sender
            .event(
                &tab.0,
                HostEvent::Picked {
                    r#ref: reference.into(),
                    bounds: clast_browser_sdk::Bounds {
                        x: 10.,
                        y: 10.,
                        width: 40.,
                        height: 20.,
                    },
                    revision: local_revision,
                    anchor: None,
                    extend: index != 0,
                    in_row: index != 0,
                },
            )
            .await
            .unwrap();
        let Event::Picked {
            r#ref,
            revision: picked_revision,
            extend,
            in_row,
            ..
        } = next_event(&mut events, |e| matches!(e, Event::Picked { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(extend, index != 0);
        assert_eq!(in_row, index != 0);
        revision = picked_revision;
        selected.push(r#ref);
    }
    let r#ref = selected.pop().unwrap();
    client
        .notes()
        .set_note_markers_outlined(
            &tab,
            &[],
            Some(MarkerOutline::Picked {
                r#ref,
                revision,
                others: selected,
            }),
        )
        .await
        .unwrap();
    let Some(HostOp::SetMarkers { markers }) = host.calls().pop() else {
        panic!("expected marker replacement");
    };
    assert_eq!(
        markers
            .iter()
            .map(|m| (m.r#ref.as_str(), m.note.as_str(), m.outline))
            .collect::<Vec<_>>(),
        [("e12", "1", true), ("e2", "2", true), ("e10", "3", true)]
    );
    host.quit().await;
}

#[tokio::test]
async fn note_markers_resolve_again_after_a_stale_host_revision() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut client = env.client(&token).await;
    let tab = client.open_tab(None).await.unwrap();
    let snap = client.snapshot(&tab).await.unwrap();
    let note = client
        .notes()
        .create_note(
            &tab,
            &ref_of(&snap.content.text),
            snap.revision,
            "Check it",
            false,
        )
        .await
        .unwrap()
        .note;
    let before = host.revision(&tab.0).await;
    *host.race_markers.lock().unwrap() = 1;
    let reply = client
        .notes()
        .set_note_markers(&tab, std::slice::from_ref(&note))
        .await
        .unwrap();
    assert_eq!(reply.drawn, std::slice::from_ref(&note));
    assert!(reply.missing.is_empty());
    let calls = host.log.lock().unwrap().clone();
    let tail = &calls[calls.len() - 4..];
    let snapshot = HostOp::Snapshot {
        root: None,
        show_revealed_passwords: None,
    };
    assert_eq!(tail[0].call, snapshot);
    assert_eq!(tail[2].call, snapshot);
    let target = |call: &HostCall| match &call.call {
        HostOp::SetMarkers { markers } => markers[0].r#ref.clone(),
        other => panic!("expected marker replacement, got {other:?}"),
    };
    assert_eq!(tail[1].revision, Some(before));
    assert_eq!(tail[3].revision, Some(before + 1));
    assert_ne!(target(&tail[1]), target(&tail[3]));

    *host.race_markers.lock().unwrap() = 2;
    let error = client
        .notes()
        .set_note_markers(&tab, std::slice::from_ref(&note))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::StaleRevision));
    assert_eq!(host.log.lock().unwrap().len(), calls.len() + 4);
    host.quit().await;
}

// #815: a scoped snapshot asks the host for the root's subtree by the
// host's own ref, and applies the other limits itself.
#[tokio::test]
async fn a_hosted_snapshot_scopes_to_a_root_after_a_host_change() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let mut client = env.client(&token).await;
    let tab = client.open_tab(None).await.unwrap();
    let old = ref_of(&client.snapshot(&tab).await.unwrap().content.text);
    let identity = client.last_identity().unwrap().clone();
    first.quit().await;
    eventually!("host loss", client.snapshot(&tab).await.is_err());
    let host = env.host(&token).await;
    let full = client.snapshot(&tab).await.unwrap();
    let button = ref_of(&full.content.text);
    assert!(button.contains('~'), "a later host's ref: {button}");

    let root = |r: &str| SnapshotScope {
        root: Some(Target::Ref(r.into())),
        ..Default::default()
    };
    let scoped = client.snapshot_scoped(&tab, root(&button)).await.unwrap();
    assert_eq!(client.last_identity(), Some(&identity));
    assert_eq!(
        scoped.content.text,
        format!("- button \"Fake button\" [ref={button}]\n")
    );
    assert_eq!(scoped.revision, full.revision);
    let (own, _) = button.split_once('~').unwrap();
    assert_eq!(
        host.log.lock().unwrap().last().unwrap().call,
        HostOp::Snapshot {
            root: Some(own.into()),
            show_revealed_passwords: None,
        },
        "the host gets its own ref"
    );

    let controls = client
        .snapshot_scoped(
            &tab,
            SnapshotScope {
                interactive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        controls.content.text,
        format!("- button \"Fake button\" [ref={button}]\n")
    );
    assert_eq!(controls.omitted, 1);

    let err = client.snapshot_scoped(&tab, root(&old)).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "the old host's ref");
    assert_eq!(client.last_identity(), Some(&identity));

    // A new document on the same host also invalidates a root.
    client.reload(&tab).await.unwrap();
    let calls = host.calls().len();
    let err = client
        .snapshot_scoped(&tab, root(&button))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef));
    assert_eq!(client.last_identity(), Some(&identity));
    assert_eq!(host.calls().len(), calls);
    let err = client
        .snapshot_scoped(
            &tab,
            SnapshotScope {
                root: Some(Target::Selector("button".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        Some(ErrorCode::Unsupported),
        "a host without `locate` takes no selectors"
    );

    client.close_tab(&tab).await.unwrap();
    let err = client
        .snapshot_scoped(&tab, root(&button))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed));
    assert_eq!(client.last_identity(), Some(&identity));
    assert_eq!(client.last_close_reason(), Some(CloseReason::Client));
}

#[tokio::test]
async fn a_hosted_root_is_unsupported_without_the_host_capability() {
    use clast_browser_sdk::Capability;

    let env = start().await;
    let token = env.hosted_workspace().await;
    let host_token = env.host_token(&token);
    let mut client = env.client(&token).await;
    assert_eq!(
        client.workspace_capabilities().await.unwrap_err().code(),
        Some(ErrorCode::HostUnavailable)
    );
    let (_calls, _host) =
        Host::connect(&env.socket, &host_token, "old host", &["open", "snapshot"])
            .await
            .unwrap();
    assert_eq!(
        client.workspace_capabilities().await.unwrap().capabilities,
        [
            Capability::Open,
            Capability::Snapshot,
            Capability::Events,
            Capability::Budget,
            Capability::Takeover
        ]
    );
    assert_eq!(
        client
            .set_viewport(&Tab("t1".into()), None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::Unsupported)
    );
    let scope = SnapshotScope {
        root: Some(Target::Ref("e1".into())),
        ..Default::default()
    };
    let error = client
        .snapshot_scoped(&Tab("t1".into()), scope)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported));
}

#[tokio::test]
async fn opt_in_revealed_password_snapshots_stay_out_of_the_journal() {
    const SECRET: &str = "hosted-test-password";
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    for opt_in in [false, true] {
        let grant = if opt_in {
            owner
                .create_workspace_on(
                    WorkspaceOptions::new(WorkspaceEngine::Hosted).show_revealed_passwords(),
                )
                .await
                .unwrap()
        } else {
            owner
                .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
                .await
                .unwrap()
        };
        let caps = ["open", "snapshot", "input"];
        let (mut calls, sender) = Host::connect(&env.socket, &grant.host_token, "webkit", &caps)
            .await
            .unwrap();
        let host = tokio::spawn(async move {
            while let Ok(Some(call)) = calls.next_call().await {
                let result = match call.call {
                    HostOp::Snapshot {
                        show_revealed_passwords,
                        ..
                    } => {
                        assert_eq!(show_revealed_passwords, opt_in.then_some(true));
                        let value = if opt_in { SECRET } else { "[secret]" };
                        HostResult::Snapshot {
                            held: None,
                            url: "https://fixture.test/".into(),
                            content: format!("- button \"Code {value}\" [ref=e1]\n"),
                        }
                    }
                    _ => HostResult::Done,
                };
                sender.reply(call.id, 1, Ok(result)).await.unwrap();
            }
        });
        let mut agent = env.client(&grant.token).await;
        let tab = agent.open_tab(Some("https://fixture.test/")).await.unwrap();
        let snapshot = agent.snapshot(&tab).await.unwrap();
        assert_eq!(snapshot.content.text.contains(SECRET), opt_in);
        assert_eq!(snapshot.content.text.contains("[secret]"), !opt_in);
        agent
            .click(&tab, &ref_of(&snapshot.content.text))
            .await
            .unwrap();

        env.service.flush_journal().await;
        let (events, _) = owner
            .automation()
            .journal_show(&grant.workspace, None)
            .await
            .unwrap();
        let click = events.iter().find(|event| event.op == "click").unwrap();
        let name = click
            .target
            .as_ref()
            .and_then(|target| target.name.as_deref());
        assert_eq!(name, (!opt_in).then_some("Code [secret]"));
        host.abort();
    }
}

/// #649: the Mac app hides passwords itself and tells only that they changed
/// and how the page's address may be shown.
#[tokio::test]
async fn what_an_app_hid_stays_hidden_in_every_use_of_its_snapshots() {
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    let options = WorkspaceOptions::new(WorkspaceEngine::Hosted);
    let grant = owner.create_workspace_on(options).await.unwrap();
    let caps = ["open", "snapshot", "snapshot_root", "input"];
    let (mut calls, sender) = Host::connect(&env.socket, &grant.host_token, "webkit", &caps)
        .await
        .unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let held_more = changed.clone();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match call.call {
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: Some(HostHeld {
                        token: held_more.load(Ordering::SeqCst).to_string(),
                        url: "https://fixture.test/[secret]-zulu".into(),
                    }),
                    url: "https://fixture.test/Hunter22-zulu".into(),
                    content: "- button \"Key [secret]-zulu\" [ref=e1]\n- text \"Free\"\n".into(),
                },
                _ => HostResult::Done,
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    });
    let mut agent = env.client(&grant.token).await;
    let tab = agent.open_tab(Some("https://fixture.test/")).await.unwrap();
    let mut since = async |baseline: &str| {
        let scope = SnapshotScope {
            since: Some(baseline.into()),
            ..SnapshotScope::default()
        };
        agent.snapshot_scoped(&tab, scope).await.unwrap()
    };
    let first = since("start").await;
    assert_eq!(first.url, "https://fixture.test/[secret]-zulu");
    let same = since(first.baseline.as_deref().unwrap()).await;
    assert_eq!(same.content.text, "");
    changed.store(true, Ordering::SeqCst);
    let whole = since(same.baseline.as_deref().unwrap()).await;
    assert_eq!(
        whole.compared,
        Some(Compared::Whole {
            reason: WholeReason::Password
        })
    );

    // The service does not know that a part of the workflow's secret is the
    // password, so what is next to the mark goes too.
    let target = Target::Ref(ref_of(&whole.content.text));
    let steps = [Step::Extract {
        target: target.clone(),
    }];
    let secret = [("key".to_owned(), SecretValue("Hunter22-zulu".into()))];
    let report = agent
        .automation()
        .workflow_with_secrets(&tab, steps, secret.into())
        .await
        .unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert!(!format!("{report:?}").contains("zulu"), "{report:?}");
    assert!(!format!("{report:?}").contains("Hunter"), "{report:?}");

    agent
        .click(&tab, &ref_of(&whole.content.text))
        .await
        .unwrap();
    env.service.flush_journal().await;
    let journal = owner.automation();
    let (events, _) = journal.journal_show(&grant.workspace, None).await.unwrap();
    let click = events.iter().find(|event| event.op == "click").unwrap();
    let target = click.target.as_ref().unwrap();
    assert_eq!(target.name.as_deref(), Some("[secret]"));
    let shown = format!("{events:?}");
    assert!(
        !shown.contains("Hunter") && !shown.contains("zulu"),
        "{shown}"
    );
}

/// #919: the service asks the app before it shows an address, a title, a
/// dialog or an error, and goes on using the real address itself.
#[tokio::test]
async fn what_an_app_holds_is_hidden_in_replies_about_the_tab() {
    const PAGE: &str = "https://fixture.test/#Hunter22";
    const SHOWN: &str = "https://fixture.test/#[secret]";
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    let options = WorkspaceOptions::new(WorkspaceEngine::Hosted);
    let grant = owner.create_workspace_on(options).await.unwrap();
    let caps = [
        "open",
        "navigate",
        "snapshot",
        "input",
        "dialogs",
        "pick",
        "anchor",
        "anchor_lookup",
        "network",
        "traffic",
        "history",
        "hide_held",
    ];
    let (mut calls, sender) = Host::connect(&env.socket, &grant.host_token, "webkit", &caps)
        .await
        .unwrap();
    let host = tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let events = match &call.call {
                HostOp::OpenTab { .. } => vec![
                    HostEvent::Committed {
                        url: PAGE.into(),
                        revision_hint: 1,
                        can_go_back: false,
                        can_go_forward: false,
                        initiator: None,
                    },
                    HostEvent::Title {
                        url: PAGE.into(),
                        title: "Hello Hunter22".into(),
                    },
                ],
                HostOp::Back => ["https://fixture.test/Hunter22/orders", PAGE]
                    .map(|url| HostEvent::UrlChanged {
                        url: url.into(),
                        can_go_back: None,
                        can_go_forward: None,
                    })
                    .to_vec(),
                HostOp::Click { .. } => vec![HostEvent::DialogOpened {
                    dialog: HostDialog {
                        kind: DialogKind::Prompt,
                        message: "Is Hunter22 right?".into(),
                        default_prompt: Some("Hunter22".into()),
                        url: Some("https://hunter22.test/".into()),
                        id: None,
                    },
                }],
                HostOp::AnswerDialog { .. } => vec![HostEvent::DialogClosed],
                HostOp::PickStart { .. } => vec![HostEvent::Picked {
                    r#ref: "e1".into(),
                    bounds: clast_browser_sdk::Bounds {
                        x: 0.0,
                        y: 0.0,
                        width: 9.0,
                        height: 9.0,
                    },
                    revision: 1,
                    anchor: Some(FAKE_ANCHOR.replace("Project settings", "Key Hunter22")),
                    extend: false,
                    in_row: false,
                }],
                _ => vec![],
            };
            for event in events {
                sender.event(&call.tab, event).await.unwrap();
            }
            let result = match call.call {
                HostOp::HideHeld { texts } => {
                    let texts = texts.into_iter().map(|text| match text {
                        HostText::Address(url) => url.replace("hunter22", "[secret]"),
                        HostText::Title(text) | HostText::Error(text) | HostText::Page(text) => {
                            text
                        }
                    });
                    let texts = texts.map(|text| text.replace("Hunter22", "[secret]"));
                    Ok(HostResult::Hidden {
                        texts: texts.collect(),
                    })
                }
                HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                    held: Some(HostHeld {
                        token: "1".into(),
                        url: SHOWN.into(),
                    }),
                    url: PAGE.into(),
                    content: "- button \"Ask\" [ref=e1]\n".into(),
                }),
                HostOp::Navigate { url } => Err(error(
                    ErrorCode::NavigationFailed,
                    &format!("cannot open {url}"),
                )),
                HostOp::Click { .. } => Err(error(ErrorCode::DialogOpen, "a dialog is open")),
                HostOp::BriefTraffic => Ok(HostResult::BriefTraffic {
                    entries: Vec::new(),
                    credential_headers: Default::default(),
                    now: HostTrafficPoint {
                        log: 1,
                        documents: 1,
                        requests: 0,
                        messages: 0,
                    },
                    dropped: 0,
                    missed_events: false,
                }),
                _ => Ok(HostResult::Done),
            };
            sender.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut agent = env.client(&grant.token).await;
    let tab = agent.open_tab(Some(PAGE)).await.unwrap();
    // One of its pages has the password as a word that looks like a route.
    agent.back(&tab).await.unwrap();
    let brief = agent.inspect().site_brief(&tab).await.unwrap();
    assert_eq!(brief.origin.as_deref(), Some("https://fixture.test"));
    assert_eq!(brief.pages, ["/"], "{brief:?}");

    let info = agent.tab_info(&tab).await.unwrap();
    assert_eq!(info.url, SHOWN);
    assert_eq!(info.title.text, "Hello [secret]");
    let listed = agent.list_tabs().await.unwrap();
    assert_eq!(listed[0].url, SHOWN);
    assert_eq!(listed[0].title.text, "Hello [secret]");

    let there = Step::Assert {
        that: Condition::Url("#Hunter22".into()),
    };
    let report = agent.automation().workflow(&tab, [there]).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.url.as_deref(), Some(SHOWN));
    assert_eq!(report.title.unwrap().text, "Hello [secret]");

    let failed = agent.navigate(&tab, "https://b.test/?q=Hunter22").await;
    let failed = failed.unwrap_err();
    assert_eq!(failed.code(), Some(ErrorCode::NavigationFailed));
    let failed = failed.to_string();
    assert!(
        failed.contains("cannot open https://b.test/?q=[secret]"),
        "{failed}"
    );

    let ask = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);
    let Err(Error::DialogOpened(dialog)) = agent.click(&tab, &ask).await else {
        panic!("the click opened a dialog")
    };
    assert_eq!(dialog.message.text, "Is [secret] right?");
    assert_eq!(dialog.message.origin, "https://[secret].test");
    assert_eq!(dialog.default_prompt.unwrap().text, "[secret]");
    let refused = agent.click(&tab, &ask).await.unwrap_err().to_string();
    assert!(refused.contains("Is [secret] right?"), "{refused}");
    assert!(!refused.contains("unter22"), "{refused}");
    agent.answer_dialog(&tab, true, None).await.unwrap();

    let mut events = env.client(&grant.token).await.subscribe().await.unwrap();
    agent.pick_start(&tab).await.unwrap();
    let picked = next_event(&mut events, |e| matches!(e, Event::Picked { .. })).await;
    let Event::Picked {
        r#ref, revision, ..
    } = picked
    else {
        unreachable!()
    };
    let mut person = env.client(&grant.host_token).await;
    let note = person
        .notes()
        .create_note(&tab, &r#ref, revision, "Look", false);
    note.await.unwrap();
    person.notes().send_tab_notes(&tab).await.unwrap();
    let notes = format!("{:?}", agent.notes().list_notes(true).await.unwrap());
    assert!(notes.contains(SHOWN), "{notes}");
    assert!(!notes.contains("Hunter"), "{notes}");

    let anchor = agent.anchors().picked(&tab, &r#ref).await.unwrap();
    let anchor = serde_json::to_string(&anchor).unwrap();
    assert!(anchor.contains("Key [secret]"), "{anchor}");
    assert!(!anchor.contains("Hunter"), "{anchor}");

    // The tab outlives the app, which is the only one that knows.
    host.abort();
    let _ = host.await;
    eventually!("the host is gone", agent.snapshot(&tab).await.is_err());
    let left = agent.list_tabs().await.unwrap();
    assert_eq!(left[0].url, SHOWN);
    assert_eq!(left[0].title.text, "Hello [secret]");
}

/// #731: a host does not tell what its password fields held, so the journal
/// has only the two snapshots to go by.
#[tokio::test]
async fn a_text_check_of_a_revealed_password_stays_out_of_the_journal() {
    const SECRET: &str = "hosted-test-password";
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    let options = WorkspaceOptions::new(WorkspaceEngine::Hosted).show_revealed_passwords();
    let grant = owner.create_workspace_on(options).await.unwrap();
    let caps = ["open", "snapshot", "input"];
    let (mut calls, sender) = Host::connect(&env.socket, &grant.host_token, "webkit", &caps)
        .await
        .unwrap();
    tokio::spawn(async move {
        // The page moves on before the first snapshot that hides it.
        let mut moves = true;
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match call.call {
                HostOp::Snapshot {
                    show_revealed_passwords,
                    ..
                } => {
                    let shown = show_revealed_passwords.unwrap_or_default();
                    let value = if shown { SECRET } else { "[secret]" };
                    if !shown && std::mem::take(&mut moves) {
                        Err(error(ErrorCode::Engine, "the snapshot failed"))
                    } else {
                        Ok(HostResult::Snapshot {
                            held: None,
                            url: "https://fixture.test/".into(),
                            content: format!("- button \"Code {value}\" [ref=e1]\n"),
                        })
                    }
                }
                _ => Ok(HostResult::Done),
            };
            sender.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut agent = env.client(&grant.token).await;
    let tab = agent.open_tab(Some("https://fixture.test/")).await.unwrap();
    let steps = [&format!("Code {SECRET}"), "test-pass", "Code"].map(|text| Step::Assert {
        that: Condition::Text(text.into()),
    });
    let report = agent.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    agent.click(&tab, &ref_of(&text)).await.unwrap();

    env.service.flush_journal().await;
    let (events, _) = owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    let of = |op: &str| events.iter().find(|event| event.op == op).unwrap();
    let steps = of("workflow").steps.as_ref().unwrap().iter();
    let texts: Vec<_> = steps
        .map(|step| step.until.as_ref().unwrap().text.as_deref().unwrap())
        .collect();
    assert_eq!(texts, ["[secret]", "[secret]", "Code"]);
    let target = of("click").target.as_ref().unwrap();
    assert_eq!(target.name.as_deref(), Some("Code [secret]"));
}

/// A host that declares `screenshot` but cannot capture one element (WebKit
/// refuses one bigger than the view) answers `unsupported`. The service keeps
/// that code, so the shell pins the note without an image instead of failing.
#[tokio::test]
async fn a_hosted_screenshot_the_host_cannot_take_stays_unsupported() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "screenshot"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match &call.call {
                HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/".into(),
                    content: "- document\n  - region \"Big\" [ref=e1]\n".into(),
                }),
                HostOp::Screenshot { .. } => Err(error(
                    ErrorCode::Unsupported,
                    "this engine does not support Screenshot",
                )),
                _ => Ok(HostResult::Done),
            };
            sender.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut client = env.client(&token).await;
    let tab = client.open_tab(Some("http://fixture.test/")).await.unwrap();
    let snap = client.snapshot(&tab).await.unwrap();
    let r#ref = ref_of(&snap.content.text);

    let err = client
        .notes()
        .create_note(&tab, &r#ref, snap.revision, "Too big", true)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    let note = client
        .notes()
        .create_note(&tab, &r#ref, snap.revision, "Too big", false)
        .await
        .unwrap();
    assert!(!note.screenshot);
}

/// A host's message is its engine error in full. The service keeps the
/// reason and adds no second prefix, also for a host from before
/// `cannot take this screenshot`.
#[tokio::test]
async fn a_hosted_screenshot_failure_says_why_once() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "screenshot"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let cases = [
        (
            ErrorCode::Unsupported,
            "cannot take this screenshot: the limit is 5 pixels",
            "cannot take this screenshot: the limit is 5 pixels",
        ),
        (
            ErrorCode::Unsupported,
            "this engine does not support Screenshot",
            "cannot take this screenshot: the area does not fit inside the view, \
             or the page is zoomed",
        ),
        (
            ErrorCode::Engine,
            "engine: web view closed",
            "web view closed",
        ),
    ];
    tokio::spawn(async move {
        let mut cases = cases.iter();
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match &call.call {
                HostOp::Screenshot { .. } => {
                    let (code, message, _) = cases.next().unwrap();
                    Err(error(*code, message))
                }
                _ => Ok(HostResult::Done),
            };
            sender.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut client = env.client(&token).await;
    let tab = client.open_tab(Some("http://fixture.test/")).await.unwrap();
    for (code, _, want) in cases {
        let Err(Error::Service(body)) = client.screenshot_of(&tab, Area::FullPage).await else {
            panic!("the host refused: {want}");
        };
        assert_eq!((body.code, body.message.as_str()), (code, want));
    }
}

#[tokio::test]
async fn note_markers_are_unsupported_without_the_host_capability() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host_token = env.host_token(&token);
    let (_calls, _host) = Host::connect(&env.socket, &host_token, "old host", &["open"])
        .await
        .unwrap();
    let mut client = env.client(&token).await;
    let error = client
        .notes()
        .set_note_markers(&Tab("t1".into()), &[])
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported));
}

/// #813: a host that does not declare `press` and `fill` never gets them.
#[tokio::test]
async fn press_and_fill_are_unsupported_on_a_host_without_them() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let calls = host.log.lock().unwrap().len();

    let error = agent.press(&tab, Some("e1"), "Enter").await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    let error = agent.fill(&tab, "e1", "x").await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert_eq!(host.log.lock().unwrap().len(), calls);
    host.quit().await;
}

/// #817: hosted pointer input is not built yet, so no host gets it.
#[tokio::test]
async fn pointer_input_is_unsupported_on_a_host() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let calls = host.log.lock().unwrap().len();

    let click = Gesture::Click { x: 0.5, y: 0.5 };
    let error = agent
        .pointer(&tab, "e1", click, Origin::Content, Unit::Frac)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert_eq!(host.log.lock().unwrap().len(), calls);
    host.quit().await;
}

/// #812 "Host loss": a drag whose host quits after its press reached the
/// page may have changed it, so its receipt says `unknown`, not `failed`.
#[tokio::test]
async fn a_drag_whose_host_quits_after_the_press_is_unknown() {
    use clast_browser_sdk::host::MouseEvent;
    use clast_browser_sdk::{Gesture, Origin, ReceiptState, Unit};
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "pointer"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let log: Arc<Mutex<Vec<HostOp>>> = Arc::default();
    let seen = log.clone();
    // Answers until the press, then quits.
    let host = tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock().unwrap().push(call.call.clone());
            let result = match &call.call {
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- slider \"Volume\" [ref=e1]".into(),
                },
                HostOp::Place { points, .. } => HostResult::Placed {
                    points: points.clone(),
                    rect: [0.0, 0.0, 100.0, 20.0],
                    style: "0px".into(),
                },
                _ => HostResult::Done,
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
            if matches!(
                call.call,
                HostOp::Mouse {
                    event: MouseEvent::Down { .. }
                }
            ) {
                break;
            }
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let slider = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);

    let action = clast_browser_sdk::new_action_id();
    agent.set_action(action.clone());
    let drag = Gesture::Drag {
        path: vec![[10.0, 10.0], [80.0, 10.0]],
    };
    let err = within(
        "the drag",
        agent.pointer(&tab, &slider, drag, Origin::Content, Unit::Px),
    )
    .await
    .unwrap_err();
    host.await.unwrap();
    assert!(
        log.lock().unwrap().iter().any(|op| matches!(
            op,
            HostOp::Mouse {
                event: MouseEvent::Down { .. }
            }
        )),
        "the press reached the page"
    );
    assert_eq!(err.code(), Some(ErrorCode::OutcomeUnknown), "{err}");
    let receipt = env
        .client(&token)
        .await
        .automation()
        .receipt(&action)
        .await
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Unknown, "{receipt:?}");
    assert!(!receipt.before_dispatch);
}

/// #813: hosted WebKit cannot hold keys, so no host declares `key_hold`.
#[tokio::test]
async fn key_holds_are_unsupported_on_a_host() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "press", "fill"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "keys", &caps)
        .await
        .unwrap();
    let seen: Arc<Mutex<Vec<HostOp>>> = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            log.lock().unwrap().push(call.call.clone());
            sender
                .reply(call.id, 1, Ok(HostResult::Done))
                .await
                .unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let calls = seen.lock().unwrap().len();
    for result in [
        agent.key_down(&tab, "Shift").await,
        agent.key_up(&tab, "Shift").await,
    ] {
        let error = result.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        calls,
        "nothing reached the host"
    );
}

/// #820: `select_option` and `paste` reach only a host that declares them,
/// with the host's own ref and the page the ref belongs to.
#[tokio::test]
async fn select_option_and_paste_reach_only_a_host_that_declares_them() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let plain = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let calls = plain.log.lock().unwrap().len();
    let error = agent.select_option(&tab, "e1", "m").await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    let error = agent.paste(&tab, None, "x").await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    // Nor `upload`: refused before anything is staged.
    let file = clast_browser_sdk::UploadSource {
        name: "a.txt".into(),
        mime: String::new(),
        bytes: b"a".to_vec(),
    };
    let error = agent.upload(&tab, "e1", &[file]).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert_eq!(plain.log.lock().unwrap().len(), calls, "nothing reached it");
    plain.quit().await;

    let caps = ["open", "snapshot", "select_option", "paste"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    type Log = Arc<Mutex<Vec<(Option<u64>, HostOp)>>>;
    let log: Log = Arc::default();
    let seen = log.clone();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock()
                .unwrap()
                .push((call.revision, call.call.clone()));
            let result = match &call.call {
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- combobox \"Size\" [ref=e1]".into(),
                },
                HostOp::SelectOption { option, .. } => HostResult::Selected {
                    value: option.to_lowercase(),
                    label: option.clone(),
                },
                _ => HostResult::Done,
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let field = snapshot
        .split_once("[ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap();

    let (value, label) = agent.select_option(&tab, &field, "Medium").await.unwrap();
    assert_eq!(
        (value.text.as_str(), label.text.as_str()),
        ("medium", "Medium")
    );
    agent.paste(&tab, Some(&field), "hi").await.unwrap();
    agent.paste(&tab, None, "there").await.unwrap();

    let mut calls = log.lock().unwrap().clone();
    calls.retain(|(_, op)| matches!(op, HostOp::SelectOption { .. } | HostOp::Paste { .. }));
    assert_eq!(
        calls,
        [
            (
                Some(1),
                HostOp::SelectOption {
                    r#ref: "e1".into(),
                    option: "Medium".into()
                }
            ),
            (
                Some(1),
                HostOp::Paste {
                    r#ref: Some("e1".into()),
                    text: "hi".into()
                }
            ),
            (
                None,
                HostOp::Paste {
                    r#ref: None,
                    text: "there".into()
                }
            ),
        ]
    );
}

/// A host that takes uploads: it logs each call and answers it once
/// `answer` lets it. The snapshot has one file input, `e1`.
async fn uploading_host(env: &Env, token: &str) -> (Arc<Mutex<Vec<HostOp>>>, Arc<AtomicBool>) {
    let caps = ["open", "snapshot", "upload"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(token), "webkit", &caps)
        .await
        .unwrap();
    let (log, answer) = (
        Arc::<Mutex<Vec<HostOp>>>::default(),
        Arc::new(AtomicBool::new(true)),
    );
    let (seen, answering) = (log.clone(), answer.clone());
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock().unwrap().push(call.call.clone());
            let result = match &call.call {
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- button \"Doc\" [ref=e1]".into(),
                },
                _ => HostResult::Done,
            };
            while !answering.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = sender.reply(call.id, 1, Ok(result)).await;
        }
    });
    (log, answer)
}

async fn file_input(agent: &mut Client) -> (Tab, String) {
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let (_, rest) = snapshot.split_once("[ref=").unwrap();
    (tab, rest.split_once(']').unwrap().0.to_owned())
}

/// An upload goes to the host in chunks far below its 64 MiB message, then
/// one commit with each file's name, type and size.
#[tokio::test]
async fn an_upload_reaches_the_host_in_chunks_then_one_commit() {
    use base64::Engine as _;
    let env = start().await;
    let token = env.hosted_workspace().await;
    let (log, _) = uploading_host(&env, &token).await;
    let mut agent = env.client(&token).await;
    let (tab, input) = file_input(&mut agent).await;
    let file = |name: &str, mime: &str, bytes: Vec<u8>| clast_browser_sdk::UploadSource {
        name: name.into(),
        mime: mime.into(),
        bytes,
    };
    let big: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    let files = [
        file("empty.txt", "text/plain", Vec::new()),
        file("big.bin", "", big.clone()),
    ];
    log.lock().unwrap().clear();
    agent.upload(&tab, &input, &files).await.unwrap();

    let calls = log.lock().unwrap().clone();
    let (commit, chunks) = calls.split_last().unwrap();
    let mut sent = Vec::new();
    let mut id = None;
    for call in chunks {
        let HostOp::UploadChunk {
            r#ref,
            upload,
            count,
            file,
            data,
        } = call
        else {
            panic!("expected a chunk, got {call:?}");
        };
        assert_eq!((r#ref.as_str(), *count, *file), ("e1", 2, 1));
        assert_eq!(*id.get_or_insert(*upload), *upload);
        assert!(data.len() < 2 << 20, "{} bytes in one call", data.len());
        let bytes = base64::engine::general_purpose::STANDARD.decode(data);
        sent.extend(bytes.unwrap());
    }
    assert_eq!(chunks.len(), 3);
    assert!(sent == big, "the chunks are the file, in order");
    let named = |name: &str, mime: &str, size| HostFile {
        name: name.into(),
        mime: mime.into(),
        size,
    };
    let expected = HostOp::Upload {
        r#ref: "e1".into(),
        upload: id.unwrap(),
        files: vec![
            named("empty.txt", "text/plain", 0),
            named("big.bin", "", 2_500_000),
        ],
    };
    assert_eq!(*commit, expected);
}

/// A client that goes away while its chunks are on their way never commits,
/// and the host is told to free what it got.
#[tokio::test]
async fn a_client_dropped_mid_upload_never_commits() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let (log, answer) = uploading_host(&env, &token).await;
    let mut agent = env.client(&token).await;
    let (tab, input) = file_input(&mut agent).await;
    answer.store(false, Ordering::SeqCst);
    let uploading = tokio::spawn(async move {
        let file = clast_browser_sdk::UploadSource {
            name: "big.bin".into(),
            mime: String::new(),
            bytes: vec![7; 5_000_000],
        };
        agent.upload(&tab, &input, &[file]).await
    });
    let has = |want: fn(&HostOp) -> bool| log.lock().unwrap().iter().any(want);
    within("the first chunk arrives", async {
        while !has(|op| matches!(op, HostOp::UploadChunk { .. })) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    uploading.abort();
    let _ = uploading.await;
    // Long enough for the service to see the connection close.
    tokio::time::sleep(Duration::from_millis(300)).await;
    answer.store(true, Ordering::SeqCst);
    within("the host is told to free the chunks", async {
        while !has(|op| matches!(op, HostOp::UploadDiscard { .. })) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    // A call after it shows that nothing more was queued.
    let mut other = env.client(&token).await;
    file_input(&mut other).await;
    assert!(!has(|op| matches!(op, HostOp::Upload { .. })));
}

/// #820: a dialog reaches only a host that declares `dialogs`. The host
/// reports it before it answers the call that opened it; the service then
/// refuses later changes without sending them.
#[tokio::test]
async fn dialogs_reach_only_a_host_that_declares_them() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let plain = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let calls = plain.log.lock().unwrap().len();
    let error = agent.answer_dialog(&tab, true, None).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Unsupported), "{error}");
    assert_eq!(plain.log.lock().unwrap().len(), calls, "nothing reached it");
    plain.quit().await;

    let caps = ["open", "snapshot", "input", "dialogs"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let log: Arc<Mutex<Vec<HostOp>>> = Arc::default();
    let seen = log.clone();
    // Set while the host refuses reads because a dialog is open.
    let refuse = Arc::new(AtomicBool::new(false));
    let refusing = refuse.clone();
    tokio::spawn(async move {
        let mut open = false;
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock().unwrap().push(call.call.clone());
            let result = match &call.call {
                HostOp::Snapshot { .. } if refusing.load(Ordering::SeqCst) => Err(ErrorBody {
                    code: ErrorCode::DialogOpen,
                    message: "a confirm dialog is open".into(),
                }),
                HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- button \"Ask\" [ref=e1]".into(),
                }),
                // The click opens a confirm: the event first, then the answer.
                HostOp::Click { .. } => {
                    open = true;
                    let dialog = HostDialog {
                        kind: DialogKind::Confirm,
                        message: "Sure?".into(),
                        default_prompt: None,
                        url: None,
                        id: None,
                    };
                    sender
                        .event(&call.tab, HostEvent::DialogOpened { dialog })
                        .await
                        .unwrap();
                    Err(ErrorBody {
                        code: ErrorCode::DialogOpen,
                        message: "a confirm dialog is open".into(),
                    })
                }
                HostOp::AnswerDialog { .. } if open => {
                    open = false;
                    sender
                        .event(&call.tab, HostEvent::DialogClosed)
                        .await
                        .unwrap();
                    Ok(HostResult::Done)
                }
                HostOp::AnswerDialog { .. } => Err(ErrorBody {
                    code: ErrorCode::NoDialog,
                    message: "no dialog".into(),
                }),
                _ => Ok(HostResult::Done),
            };
            sender.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let ask = snapshot
        .split_once("[ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap();

    let Err(Error::DialogOpened(dialog)) = agent.click(&tab, &ask).await else {
        panic!("the click opened a dialog")
    };
    assert_eq!(dialog.kind, DialogKind::Confirm);
    assert_eq!(dialog.message.text, "Sure?");
    assert_eq!(dialog.message.origin, "http://fixture.test");
    // A second change is refused, and never sent to the host.
    let sent = log.lock().unwrap().len();
    let error = agent.click(&tab, &ask).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::DialogOpen), "{error}");
    assert!(error.to_string().contains("Sure?"), "{error}");
    assert_eq!(log.lock().unwrap().len(), sent, "nothing reached the host");
    // Reads still go through.
    agent.snapshot(&tab).await.unwrap();

    agent.answer_dialog(&tab, false, Some("t")).await.unwrap();
    assert_eq!(
        log.lock().unwrap().last(),
        Some(&HostOp::AnswerDialog {
            accept: false,
            text: Some("t".into()),
            dialog: None,
        })
    );
    let Err(Error::DialogOpened(_)) = agent.click(&tab, &ask).await else {
        panic!("the dialog is answered, so the click ran")
    };
    // A host that refuses a read for a dialog that was open before it is
    // refusing, not reporting a dialog this call opened.
    refuse.store(true, Ordering::SeqCst);
    let error = agent.snapshot(&tab).await.unwrap_err();
    assert!(matches!(error, Error::Service(_)), "{error:?}");
    assert_eq!(error.code(), Some(ErrorCode::DialogOpen), "{error}");
    assert!(error.to_string().contains("Sure?"), "{error}");
    refuse.store(false, Ordering::SeqCst);
    agent.answer_dialog(&tab, true, None).await.unwrap();
    // The host's own typed error comes through.
    let error = agent.answer_dialog(&tab, true, None).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NoDialog), "{error}");
}

/// An `up` is a held move and a release. When the release opens a dialog, the
/// button is up. When the move does, the host is told to release it once the
/// dialog is gone, before any later input. Either way the next click runs.
#[tokio::test]
async fn an_up_that_opens_a_dialog_ends_the_hold() {
    use clast_browser_sdk::host::MouseEvent;
    use clast_browser_sdk::{Gesture, Origin, Unit};
    for release_opens_it in [true, false] {
        let env = start().await;
        let token = env.hosted_workspace().await;
        let caps = ["open", "snapshot", "pointer", "pointer_hold", "dialogs"];
        let (mut calls, sender) =
            Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
                .await
                .unwrap();
        let log: Arc<Mutex<Vec<HostOp>>> = Arc::default();
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok(Some(call)) = calls.next_call().await {
                seen.lock().unwrap().push(call.call.clone());
                let opens = match &call.call {
                    HostOp::Mouse {
                        event: MouseEvent::Up { x, .. },
                    } => release_opens_it && *x == 50.0,
                    HostOp::Mouse {
                        event: MouseEvent::Move { held, .. },
                    } => !release_opens_it && *held,
                    _ => false,
                };
                let result = match &call.call {
                    _ if opens => {
                        let dialog = HostDialog {
                            kind: DialogKind::Alert,
                            message: "Dropped".into(),
                            default_prompt: None,
                            url: None,
                            id: None,
                        };
                        let event = HostEvent::DialogOpened { dialog };
                        sender.event(&call.tab, event).await.unwrap();
                        Err(ErrorBody {
                            code: ErrorCode::DialogOpen,
                            message: "an alert dialog is open".into(),
                        })
                    }
                    HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                        held: None,
                        url: "http://fixture.test/a".into(),
                        content: "- button \"Box\" [ref=e1]".into(),
                    }),
                    HostOp::Place { points, .. } => Ok(HostResult::Placed {
                        points: points.clone(),
                        rect: [0.0, 0.0, 100.0, 20.0],
                        style: "0px".into(),
                    }),
                    HostOp::AnswerDialog { .. } => {
                        let event = HostEvent::DialogClosed;
                        sender.event(&call.tab, event).await.unwrap();
                        Ok(HostResult::Done)
                    }
                    _ => Ok(HostResult::Done),
                };
                sender.reply(call.id, 1, result).await.unwrap();
            }
        });
        let mut agent = env.client(&token).await;
        let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
        let held = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);
        let point = async |agent: &mut Client, gesture| {
            let pointed = agent.pointer(&tab, &held, gesture, Origin::Content, Unit::Px);
            within("the gesture", pointed).await
        };
        point(&mut agent, Gesture::Down { x: 10.0, y: 10.0 })
            .await
            .unwrap();
        let up = point(&mut agent, Gesture::Up { x: 50.0, y: 10.0 }).await;
        assert!(matches!(up, Err(Error::DialogOpened(_))), "{up:?}");
        agent.answer_dialog(&tab, true, None).await.unwrap();
        point(&mut agent, Gesture::Click { x: 10.0, y: 10.0 })
            .await
            .unwrap();
        // A page blocked by its dialog would miss an earlier release, and a
        // later one would end the click's press.
        let log = log.lock().unwrap();
        let answered = log
            .iter()
            .position(|op| matches!(op, HostOp::AnswerDialog { .. }))
            .unwrap();
        let releases: Vec<_> = (0..log.len())
            .filter(|i| matches!(log[*i], HostOp::ReleasePointer))
            .collect();
        let expected: &[_] = if release_opens_it {
            &[]
        } else {
            &[answered + 1]
        };
        assert_eq!(releases, expected, "{log:?}");
    }
}

/// A dialog belongs to the host view that showed it: when that host goes
/// and another reopens the tab, the old dialog no longer blocks changes.
#[tokio::test]
async fn a_dialog_does_not_outlive_its_host() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "input", "dialogs"];
    let serve =
        |mut calls: HostCalls, sender: HostSender, opens: bool, log: Arc<Mutex<Vec<HostOp>>>| {
            tokio::spawn(async move {
                while let Ok(Some(call)) = calls.next_call().await {
                    log.lock().unwrap().push(call.call.clone());
                    let result = match &call.call {
                        HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                            held: None,
                            url: "http://fixture.test/a".into(),
                            content: "- button \"Ask\" [ref=e1]".into(),
                        }),
                        HostOp::Click { .. } if opens => {
                            let dialog = HostDialog {
                                kind: DialogKind::Alert,
                                message: "old".into(),
                                default_prompt: None,
                                url: None,
                                id: None,
                            };
                            let event = HostEvent::DialogOpened { dialog };
                            sender.event(&call.tab, event).await.unwrap();
                            Err(ErrorBody {
                                code: ErrorCode::DialogOpen,
                                message: "open".into(),
                            })
                        }
                        _ => Ok(HostResult::Done),
                    };
                    sender.reply(call.id, 1, result).await.unwrap();
                }
            })
        };
    let (calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let first = serve(calls, sender, true, Arc::default());
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let ask = snapshot
        .split_once("[ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap();
    let Err(Error::DialogOpened(_)) = agent.click(&tab, &ask).await else {
        panic!("the click opened a dialog")
    };
    let refused = agent.click(&tab, &ask).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");

    // The host leaves and a new one reopens the tab.
    first.abort();
    let _ = first.await;
    let log: Arc<Mutex<Vec<HostOp>>> = Arc::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let (calls, sender) = loop {
        match Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps).await {
            Ok(host) => break host,
            Err(e) => assert!(std::time::Instant::now() < deadline, "no new host: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let _second = serve(calls, sender, false, log.clone());
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let ask = snapshot
        .split_once("[ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap();
    agent
        .click(&tab, &ask)
        .await
        .expect("the old dialog is gone");
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, HostOp::Click { .. })),
        "the click reached the new host"
    );
}

/// A page that opens a dialog while it loads still opened: on `open_tab`
/// and on the reopen by a replacement host, the tab stays with its dialog.
#[tokio::test]
async fn a_dialog_while_a_hosted_tab_loads_keeps_the_tab() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "input", "dialogs"];
    let serve = |mut calls: HostCalls, sender: HostSender, log: Arc<Mutex<Vec<HostOp>>>| {
        tokio::spawn(async move {
            let mut open = false;
            while let Ok(Some(call)) = calls.next_call().await {
                log.lock().unwrap().push(call.call.clone());
                let result = match &call.call {
                    // Every load alerts: the event, then the error.
                    HostOp::OpenTab { .. } => {
                        open = true;
                        let dialog = HostDialog {
                            kind: DialogKind::Alert,
                            message: "while loading".into(),
                            default_prompt: None,
                            url: None,
                            id: None,
                        };
                        let event = HostEvent::DialogOpened { dialog };
                        sender.event(&call.tab, event).await.unwrap();
                        Err(ErrorBody {
                            code: ErrorCode::DialogOpen,
                            message: "open".into(),
                        })
                    }
                    HostOp::AnswerDialog { .. } => {
                        open = false;
                        sender
                            .event(&call.tab, HostEvent::DialogClosed)
                            .await
                            .unwrap();
                        Ok(HostResult::Done)
                    }
                    _ => {
                        assert!(!open, "a change reached a host with a dialog open");
                        Ok(HostResult::Done)
                    }
                };
                sender.reply(call.id, 1, result).await.unwrap();
            }
        })
    };
    let (calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let log: Arc<Mutex<Vec<HostOp>>> = Arc::default();
    let first = serve(calls, sender, log.clone());
    let mut agent = env.client(&token).await;
    let tab = agent
        .open_tab(Some("http://fixture.test/a"))
        .await
        .expect("the open succeeds");
    assert_eq!(agent.list_tabs().await.unwrap().len(), 1);
    let refused = agent.click(&tab, "e1").await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");
    assert!(refused.to_string().contains("while loading"), "{refused}");
    agent.answer_dialog(&tab, true, None).await.unwrap();
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, HostOp::AnswerDialog { .. })),
        "the answer reached the host"
    );

    // A replacement host reopens the tab, and its page alerts again.
    first.abort();
    let _ = first.await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let (calls, sender) = loop {
        match Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps).await {
            Ok(host) => break host,
            Err(e) => assert!(std::time::Instant::now() < deadline, "no new host: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let _second = serve(calls, sender, Arc::default());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let refused = loop {
        let result = agent.click(&tab, "e1").await;
        match result {
            Err(e) if e.code() == Some(ErrorCode::DialogOpen) => break e,
            other => assert!(std::time::Instant::now() < deadline, "{other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(refused.to_string().contains("while loading"), "{refused}");
    assert_eq!(
        agent.list_tabs().await.unwrap().len(),
        1,
        "the tab survived"
    );
    agent.answer_dialog(&tab, true, None).await.unwrap();
}

/// A change that opened a dialog ran, even when the dialog is closed again
/// before the caller reads its answer: it is classified when the host's
/// answer arrives.
#[tokio::test]
async fn a_dialog_closed_right_after_the_answer_still_means_the_call_ran() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "input", "dialogs"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            if let HostOp::Click { .. } = &call.call {
                let dialog = HostDialog {
                    kind: DialogKind::Alert,
                    message: "flash".into(),
                    default_prompt: None,
                    url: None,
                    id: None,
                };
                let event = HostEvent::DialogOpened { dialog };
                sender.event(&call.tab, event).await.unwrap();
                let refused = ErrorBody {
                    code: ErrorCode::DialogOpen,
                    message: "open".into(),
                };
                sender.reply(call.id, 1, Err(refused)).await.unwrap();
                // Gone again before the caller can look.
                sender
                    .event(&call.tab, HostEvent::DialogClosed)
                    .await
                    .unwrap();
            } else if let HostOp::Snapshot { .. } = &call.call {
                let snapshot = HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- button \"Ask\" [ref=e1]".into(),
                };
                sender.reply(call.id, 1, Ok(snapshot)).await.unwrap();
            } else {
                sender
                    .reply(call.id, 1, Ok(HostResult::Done))
                    .await
                    .unwrap();
            }
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    let ask = snapshot
        .split_once("[ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap();
    for _ in 0..20 {
        let clicked = agent.click(&tab, &ask).await;
        let Err(Error::DialogOpened(dialog)) = clicked else {
            panic!("the click ran and opened a dialog: {clicked:?}")
        };
        assert_eq!(dialog.message.text, "flash");
    }
}

/// The page opened a dialog on its own after the click was sent and before
/// it ran: the host says it refused the click, so nothing calls it done.
#[tokio::test]
async fn a_call_the_host_refused_for_a_newer_dialog_did_not_run() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "input", "dialogs"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match &call.call {
                HostOp::Click { .. } => {
                    let dialog = HostDialog {
                        kind: DialogKind::Alert,
                        message: "From a timer".into(),
                        default_prompt: None,
                        url: None,
                        id: None,
                    };
                    let event = HostEvent::DialogOpened { dialog };
                    sender.event(&call.tab, event).await.unwrap();
                    let refused = ErrorBody {
                        code: ErrorCode::DialogOpen,
                        message: "open".into(),
                    };
                    sender.refuse(call.id, 1, refused).await.unwrap();
                    continue;
                }
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- button \"Count\" [ref=e1]".into(),
                },
                _ => HostResult::Done,
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let count = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);
    let action = clast_browser_sdk::new_action_id();
    agent.set_action(action.clone());
    let refused = agent.click(&tab, &count).await.unwrap_err();
    assert!(matches!(refused, Error::Service(_)), "{refused:?}");
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen), "{refused}");
    assert!(refused.to_string().contains("From a timer"), "{refused}");
    let receipt = agent.automation().receipt(&action).await.unwrap();
    assert_eq!(
        receipt.state,
        clast_browser_sdk::ReceiptState::Failed,
        "{receipt:?}"
    );
    assert!(!receipt.dialog_open, "{receipt:?}");
}

/// #851: the person closed the dialog before the host saw the answer, and
/// the page opened another before the caller resumed. The new one stays.
#[tokio::test]
async fn a_dialog_opened_right_after_no_dialog_still_gates_the_tab() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "input", "dialogs"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    tokio::spawn(async move {
        let mut open: Option<&str> = None;
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock().unwrap().push(call.call.clone());
            let opened = |message: &str| HostEvent::DialogOpened {
                dialog: HostDialog {
                    kind: DialogKind::Alert,
                    message: message.into(),
                    default_prompt: None,
                    url: None,
                    id: None,
                },
            };
            let refused = |code| ErrorBody {
                code,
                message: "dialog".into(),
            };
            match &call.call {
                HostOp::Snapshot { .. } => {
                    let snapshot = HostResult::Snapshot {
                        held: None,
                        url: "http://fixture.test/a".into(),
                        content: "- button \"Ask\" [ref=e1]".into(),
                    };
                    sender.reply(call.id, 1, Ok(snapshot)).await.unwrap();
                }
                HostOp::Click { .. } => {
                    open = Some("first");
                    sender.event(&call.tab, opened("first")).await.unwrap();
                    let error = refused(ErrorCode::DialogOpen);
                    sender.reply(call.id, 1, Err(error)).await.unwrap();
                }
                // The person closed "first" unseen; the page opens "second"
                // right after the answer.
                HostOp::AnswerDialog { .. } if open == Some("first") => {
                    open = Some("second");
                    let error = refused(ErrorCode::NoDialog);
                    sender.reply(call.id, 1, Err(error)).await.unwrap();
                    sender.event(&call.tab, opened("second")).await.unwrap();
                }
                HostOp::AnswerDialog { .. } => {
                    open = None;
                    sender
                        .event(&call.tab, HostEvent::DialogClosed)
                        .await
                        .unwrap();
                    sender
                        .reply(call.id, 1, Ok(HostResult::Done))
                        .await
                        .unwrap();
                }
                _ => {
                    sender
                        .reply(call.id, 1, Ok(HostResult::Done))
                        .await
                        .unwrap();
                }
            }
        }
    });
    let mut agent = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let ask = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);
    let mut dialog_events = Vec::new();
    for _ in 0..20 {
        let Err(Error::DialogOpened(_)) = agent.click(&tab, &ask).await else {
            panic!("the click opened a dialog")
        };
        let error = agent.answer_dialog(&tab, true, None).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::NoDialog), "{error}");
        // "second" still gates the tab: refused here, never sent.
        let sent = log.lock().unwrap().len();
        let error = within("the gated click", agent.click(&tab, &ask))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::DialogOpen), "{error}");
        assert!(error.to_string().contains("second"), "{error}");
        assert_eq!(log.lock().unwrap().len(), sent, "nothing reached the host");
        agent.answer_dialog(&tab, true, None).await.unwrap();
        for _ in 0..4 {
            let event = next_event(&mut events, |e| {
                matches!(e, Event::DialogOpened { .. } | Event::DialogClosed { .. })
            })
            .await;
            dialog_events.push(match event {
                Event::DialogOpened { dialog, .. } => dialog.message.text,
                _ => "closed".to_owned(),
            });
        }
    }
    let round = ["first", "closed", "second", "closed"];
    assert_eq!(dialog_events, round.repeat(20));
}

/// #819: a host that declares `locate` resolves a workflow's selectors and
/// answers its visibility waits, on its own refs and the page they name.
#[tokio::test]
async fn selector_steps_reach_a_host_that_declares_locate() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "input", "locate"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    type Log = Arc<Mutex<Vec<(Option<u64>, HostOp)>>>;
    let log: Log = Arc::default();
    let seen = log.clone();
    let host_sender = sender.clone();
    let serve = tokio::spawn(async move {
        // The page navigates during the first `#done` lookup, and `#done`
        // shows up on the second check.
        let mut navigated = false;
        let mut checks = 0;
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock()
                .unwrap()
                .push((call.revision, call.call.clone()));
            let found = |r: Option<&str>| {
                Ok(HostResult::Found {
                    r#ref: r.map(str::to_owned),
                    more: false,
                })
            };
            let result = match &call.call {
                HostOp::Locate { selector } => match selector.as_str() {
                    "#save" => found(Some("e1")),
                    "#done" if !navigated => {
                        navigated = true;
                        Err(ErrorBody {
                            code: ErrorCode::StaleRevision,
                            message: "the page changed".into(),
                        })
                    }
                    "#done" => found(Some("e2")),
                    "button" => Ok(HostResult::Found {
                        r#ref: Some("e3".into()),
                        more: true,
                    }),
                    "p[" => Err(ErrorBody {
                        code: ErrorCode::BadRequest,
                        message: "the selector does not parse".into(),
                    }),
                    _ => found(None),
                },
                HostOp::IsVisible { .. } => {
                    checks += 1;
                    Ok(HostResult::Visible {
                        visible: checks > 1,
                    })
                }
                HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- paragraph: Saved".into(),
                }),
                _ => Ok(HostResult::Done),
            };
            host_sender.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "click", "selector": "#save" },
        { "step": "wait", "visible": { "selector": "#done" }, "timeout_ms": 5000 },
    ]))
    .unwrap();
    let report = agent.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.passed, 2);
    let calls: Vec<_> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, op)| !matches!(op, HostOp::OpenTab { .. } | HostOp::Snapshot { .. }))
        .cloned()
        .collect();
    let locate = |s: &str| (None, HostOp::Locate { selector: s.into() });
    let visible = (Some(1), HostOp::IsVisible { r#ref: "e2".into() });
    // The host gets its own refs back, a lookup the page navigated during
    // is retried, and a visibility check names the page its ref belongs to.
    assert_eq!(
        calls[..6],
        [
            locate("#save"),
            (Some(1), HostOp::Click { r#ref: "e1".into() }),
            locate("#done"),
            locate("#done"),
            visible.clone(),
            locate("#done"),
        ]
    );
    assert_eq!(calls[6], visible);

    let run = |selector: &str| {
        serde_json::from_value::<Vec<Step>>(serde_json::json!([
            { "step": "click", "selector": selector },
        ]))
        .unwrap()
    };
    let report = agent
        .automation()
        .workflow(&tab, run("#missing"))
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::NoMatch);
    let report = agent.automation().workflow(&tab, run("p[")).await.unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::BadRequest);
    // A selector more than one element matches clicks nothing.
    let report = agent
        .automation()
        .workflow(&tab, run("button"))
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::AmbiguousMatch);
    let clicked = log
        .lock()
        .unwrap()
        .iter()
        .any(|(_, op)| *op == HostOp::Click { r#ref: "e3".into() });
    assert!(!clicked);
    serve.abort();
}

/// Serves `#field` on a page that is replaced as each of the first `moves`
/// fills arrives; `refusal` is what the host answers those with.
async fn fill_on_a_moving_page(
    moves: u64,
    refusal: ErrorCode,
    step: impl Fn(&str) -> serde_json::Value,
) -> (clast_browser_sdk::WorkflowReport, Vec<HostOp>) {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "fill", "locate"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let log: Arc<Mutex<Vec<HostOp>>> = Arc::default();
    let seen = log.clone();
    let serve = tokio::spawn(async move {
        let mut revision = 1;
        // A new document has no field yet when it is first looked at.
        let mut loading = false;
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock().unwrap().push(call.call.clone());
            let result = match &call.call {
                HostOp::Snapshot { .. } => Ok(HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- textbox \"Name\" [ref=e1]".into(),
                }),
                HostOp::Locate { .. } => Ok(HostResult::Found {
                    r#ref: (!std::mem::take(&mut loading)).then(|| format!("e{revision}")),
                    more: false,
                }),
                HostOp::Fill { .. } if revision <= moves => {
                    revision += 1;
                    loading = true;
                    let url = "http://fixture.test/b".into();
                    let committed = HostEvent::Committed {
                        url,
                        revision_hint: revision,
                        can_go_back: true,
                        can_go_forward: false,
                        initiator: None,
                    };
                    sender.event(&call.tab, committed).await.unwrap();
                    Err(error(refusal, "the page changed"))
                }
                HostOp::Fill { text, .. } => Ok(HostResult::Filled {
                    value: text.clone(),
                }),
                _ => Ok(HostResult::Done),
            };
            sender.reply(call.id, revision, result).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap();
    let given = ref_of(&snapshot.content.text);
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([step(&given)])).unwrap();
    let report = agent.automation().workflow(&tab, steps).await.unwrap();
    serve.abort();
    let fills = log
        .lock()
        .unwrap()
        .iter()
        .filter(|op| matches!(op, HostOp::Fill { .. }))
        .cloned()
        .collect();
    (report, fills)
}

fn fill_op(r: &str) -> HostOp {
    HostOp::Fill {
        r#ref: r.into(),
        text: "abc".into(),
    }
}

/// A step's selector is resolved again when the document changed before the
/// host ran the step, also while the new document is still loading.
#[tokio::test]
async fn a_selector_step_refused_by_a_new_document_runs_there_once() {
    let by_selector =
        |_: &str| serde_json::json!({ "step": "fill", "selector": "#field", "text": "abc" });
    let (report, fills) = fill_on_a_moving_page(2, ErrorCode::StaleRevision, by_selector).await;
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.passed, 1);
    // The first two were refused unrun; the third is the only one that ran.
    assert_eq!(fills, [fill_op("e1"), fill_op("e2"), fill_op("e3")]);
}

/// A host's own `stale_ref` can follow input that ran (a fill whose page
/// navigated before its read-back), so the step is not repeated.
#[tokio::test]
async fn a_selector_step_that_may_have_run_is_not_repeated() {
    let by_selector =
        |_: &str| serde_json::json!({ "step": "fill", "selector": "#field", "text": "abc" });
    let (report, fills) = fill_on_a_moving_page(1, ErrorCode::StaleRef, by_selector).await;
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::StaleRef);
    assert_eq!(fills, [fill_op("e1")]);
}

#[tokio::test]
async fn a_given_ref_refused_by_a_new_document_stays_stale() {
    let by_ref = |r: &str| serde_json::json!({ "step": "fill", "ref": r, "text": "abc" });
    let (report, fills) = fill_on_a_moving_page(1, ErrorCode::StaleRevision, by_ref).await;
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::StaleRef);
    assert_eq!(fills, [fill_op("e1")]);
}

#[tokio::test]
async fn press_and_fill_reach_a_host_that_declares_them() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "press", "fill"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    // Each call's page revision and op.
    type Log = Arc<Mutex<Vec<(Option<u64>, HostOp)>>>;
    let log: Log = Arc::default();
    let seen = log.clone();
    let host_sender = sender.clone();
    let serve = tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock()
                .unwrap()
                .push((call.revision, call.call.clone()));
            let result = match &call.call {
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: None,
                    url: "http://fixture.test/a".into(),
                    content: "- textbox \"Name\" [ref=e1]".into(),
                },
                HostOp::Fill { text, .. } => HostResult::Filled {
                    value: text.to_uppercase(),
                },
                _ => HostResult::Done,
            };
            host_sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let identity = agent.last_identity().unwrap().clone();
    assert_eq!(identity.mode, BrowserMode::Visible);
    assert_eq!(identity.engine.as_deref(), Some("webkit"));
    assert!(identity.incarnation.is_some());
    let snapshot = agent.snapshot(&tab).await.unwrap();
    let field = snapshot
        .content
        .text
        .split_once("[ref=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(r, _)| r.to_owned())
        .unwrap();

    agent.press(&tab, Some(&field), "Mod+A").await.unwrap();
    assert_eq!(agent.last_identity(), Some(&identity));
    agent.press(&tab, None, "Enter").await.unwrap();
    assert_eq!(agent.last_identity(), Some(&identity));
    let value = agent.fill(&tab, &field, "abc").await.unwrap();
    assert_eq!(agent.last_identity(), Some(&identity));
    assert_eq!(value.text, "ABC", "the host's read-back, not the text sent");
    let error = agent.press(&tab, None, "Hyper+A").await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::BadRequest), "{error}");

    let calls = log.lock().unwrap().split_off(2);
    // The host gets its own ref and the chord as written, and a call that
    // uses a ref names the page it belongs to.
    assert_eq!(
        calls,
        [
            (
                Some(1),
                HostOp::Press {
                    r#ref: Some("e1".into()),
                    key: "Mod+A".into()
                }
            ),
            (
                None,
                HostOp::Press {
                    r#ref: None,
                    key: "Enter".into()
                }
            ),
            (
                Some(1),
                HostOp::Fill {
                    r#ref: "e1".into(),
                    text: "abc".into()
                }
            ),
        ]
    );

    let mut events = env.client(&token).await.subscribe().await.unwrap();
    sender
        .event(
            &tab.0,
            HostEvent::Committed {
                url: "http://fixture.test/b".into(),
                revision_hint: 2,
                can_go_back: true,
                can_go_forward: false,
                initiator: None,
            },
        )
        .await
        .unwrap();
    next_event(&mut events, |event| {
        matches!(event, Event::NavigationCommitted { .. })
    })
    .await;
    let calls = log.lock().unwrap().len();
    let err = agent.press(&tab, Some(&field), "Enter").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef));
    assert_eq!(agent.last_identity(), Some(&identity));
    let err = agent.fill(&tab, &field, "abc").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef));
    assert_eq!(agent.last_identity(), Some(&identity));
    assert_eq!(log.lock().unwrap().len(), calls);

    agent.close_tab(&tab).await.unwrap();
    let err = agent.press(&tab, None, "Enter").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed));
    assert_eq!(agent.last_identity(), Some(&identity));
    assert_eq!(agent.last_close_reason(), Some(CloseReason::Client));
    let err = agent.fill(&tab, &field, "abc").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed));
    assert_eq!(agent.last_identity(), Some(&identity));
    assert_eq!(agent.last_close_reason(), Some(CloseReason::Client));
    serve.abort();
}

#[tokio::test]
async fn an_agent_and_the_host_share_one_tab_id_and_revision() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();

    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    // The service minted the id and the host opened its view under it.
    assert_eq!(host.log.lock().unwrap()[0].tab, tab.0);
    assert_eq!(
        host.calls()[0],
        HostOp::OpenTab {
            url: Some("http://fixture.test/a".into())
        }
    );

    // Navigate: both sides name the same revision.
    agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
    let info = agent.tab_info(&tab).await.unwrap();
    assert_eq!(info.url, "http://fixture.test/b");
    assert_eq!(info.revision, host.revision(&tab.0).await);
    assert_eq!(info.revision, 2);

    // The person navigates in the host's own view: the service learns it
    // from the host's `committed` event, with the same revision.
    let fake = host.fake_tab(&tab.0);
    host.ctx
        .navigate(&fake, "http://fixture.test/c")
        .await
        .unwrap();
    next_event(
        &mut events,
        |e| matches!(e, Event::NavigationCommitted { url, .. } if url == "http://fixture.test/c"),
    )
    .await;
    let info = agent.tab_info(&tab).await.unwrap();
    assert_eq!(info.url, "http://fixture.test/c");
    assert_eq!(info.revision, host.revision(&tab.0).await);
    assert_eq!(info.revision, 3);

    // Snapshot and click: the refs belong to the shared revision.
    let snap = agent.snapshot(&tab).await.unwrap();
    assert_eq!(snap.revision, info.revision);
    assert_eq!(snap.url, "http://fixture.test/c");
    let r = ref_of(&snap.content.text);
    agent.click(&tab, &r).await.unwrap();
    let local = host.ctx.snapshot(&fake).await.unwrap();
    assert!(host.calls().contains(&HostOp::Click {
        r#ref: ref_of(&local.text)
    }));
    agent.navigate(&tab, "http://fixture.test/d").await.unwrap();
    let err = agent.click(&tab, &r).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    assert_eq!(agent.snapshot(&tab).await.unwrap().revision, 4);

    // Pick: the host's overlay picks, the stream carries it, the ref acts.
    agent.pick_start(&tab).await.unwrap();
    let picked = next_event(&mut events, |e| matches!(e, Event::Picked { .. })).await;
    let Event::Picked {
        tab: on,
        r#ref,
        revision,
        ..
    } = picked
    else {
        unreachable!()
    };
    assert_eq!((on.as_str(), revision), (tab.0.as_str(), 4));
    agent.click(&tab, &r#ref).await.unwrap();

    // The tab list is the service's and shows the same tab and revision.
    let tabs = agent.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!((&tabs[0].tab, tabs[0].revision), (&tab, 4));
    host.quit().await;
}

#[tokio::test]
async fn a_call_names_the_revision_it_expects() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let mut agent = env.client(&token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let r = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);

    // The page changes and the service has not heard yet: the host sees
    // the stale revision and does not act.
    host.mute.store(true, Ordering::SeqCst);
    let fake = host.fake_tab(&tab.0);
    host.ctx
        .navigate(&fake, "http://fixture.test/b")
        .await
        .unwrap();
    let err = agent.click(&tab, &r).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    host.quit().await;
}

#[tokio::test]
async fn visible_replies_keep_the_incarnation_through_reload_and_close() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let identity = agent.last_identity().unwrap().clone();
    assert_eq!(identity.mode, BrowserMode::Visible);
    assert_eq!(identity.engine.as_deref(), Some("webkit"));
    assert!(identity.incarnation.is_some());

    let before = agent.snapshot(&tab).await.unwrap();
    let old = ref_of(&before.content.text);
    agent.reload(&tab).await.unwrap();
    assert_eq!(agent.last_identity(), Some(&identity));
    let calls_after_reload = host.calls();
    for err in [
        agent.click(&tab, &old).await.unwrap_err(),
        agent.type_text(&tab, &old, "text").await.unwrap_err(),
        agent
            .screenshot_of(&tab, Area::Element(old))
            .await
            .unwrap_err(),
    ] {
        assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    }
    assert_eq!(agent.last_identity(), Some(&identity));
    assert_eq!(
        host.calls(),
        calls_after_reload,
        "no stale call reached the host"
    );
    let after = agent.snapshot(&tab).await.unwrap();
    assert!(after.revision > before.revision);
    agent
        .click(&tab, &ref_of(&after.content.text))
        .await
        .unwrap();

    let mut events = env.client(&token).await.subscribe().await.unwrap();
    host.sender.event(&tab.0, HostEvent::Closed).await.unwrap();
    next_event(&mut events, |e| matches!(e, Event::TabClosed { .. })).await;
    let err = agent.tab_info(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed));
    assert_eq!(agent.last_close_reason(), Some(CloseReason::Person));
    assert_eq!(agent.last_identity(), Some(&identity));

    let fresh = agent.open_tab(None).await.unwrap();
    assert_ne!(fresh, tab);
    assert_ne!(
        agent.last_identity().unwrap().incarnation,
        identity.incarnation
    );
    agent.close_tab(&fresh).await.unwrap();
    let err = agent.tab_info(&fresh).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed));
    assert_eq!(agent.last_close_reason(), Some(CloseReason::Client));

    // The shell closes a person's tab with the host token.
    let shown = agent.open_tab(None).await.unwrap();
    let mut shell = env.client(&env.host_token(&token)).await;
    shell.close_tab(&shown).await.unwrap();
    let err = agent.tab_info(&shown).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed));
    assert_eq!(agent.last_close_reason(), Some(CloseReason::Person));
    host.quit().await;
}

#[tokio::test]
async fn a_second_host_gets_host_taken_and_only_hosted_workspaces_take_hosts() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;

    let err = FakeHost::connect(&env.socket, &env.host_token(&token))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some(ErrorCode::HostTaken), "{err}");
    // The first host is unharmed.
    let mut agent = env.client(&token).await;
    agent.open_tab(Some("http://fixture.test/a")).await.unwrap();

    // Once it is gone, another may take over.
    first.quit().await;
    let mut retry = 0;
    let second = loop {
        match FakeHost::connect(&env.socket, &env.host_token(&token)).await {
            Ok(h) => break h,
            Err(e) if e.code() == Some(ErrorCode::HostTaken) && retry < 100 => {
                retry += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("{e}"),
        }
    };
    second.quit().await;

    // Only the host token hosts: never the agents' token (#814).
    let err = FakeHost::connect(&env.socket, &token).await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");

    // A default workspace has no host role, nor does the owner.
    let mut owner = env.client(&env.owner).await;
    let plain = owner.create_workspace().await.unwrap();
    let err = FakeHost::connect(&env.socket, &plain.token)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");
    let err = FakeHost::connect(&env.socket, &env.owner)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some(ErrorCode::Forbidden), "{err}");
    let err = FakeHost::connect(&env.socket, "nope").await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::Unauthorized), "{err}");
    // And the service's own engine still serves ordinary workspaces.
    let mut ws = env.client(&plain.token).await;
    ws.open_tab(Some("http://fixture.test/a")).await.unwrap();
}

#[tokio::test]
async fn a_workspace_without_a_host_answers_host_unavailable() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let mut agent = env.client(&token).await;
    let err = agent
        .open_tab(Some("http://fixture.test/a"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");
    assert!(agent.list_tabs().await.unwrap().is_empty());
    let err = agent.snapshot(&Tab("t1".into())).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab), "{err}");
}

#[tokio::test]
async fn a_hosted_session_lists_its_tabs_in_stats() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let _host = env.host(&token).await;
    let (_agent, tab) = with_tab(&env, &token).await;
    let mut owner = env.client(&env.owner).await;
    let stats = owner.browser().stats().await.unwrap();
    let tabs = stats.sessions[0].tabs.as_ref().expect("the host's tabs");
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert_eq!(tabs[0].tab, tab.0);
    assert!(tabs[0].loaded);
    assert_eq!(
        tabs[0].js_heap_used_bytes, None,
        "WebKit has no heap figure"
    );
}

/// Opens a tab on `host`'s workspace and returns it with its agent client.
async fn with_tab(env: &Env, token: &str) -> (Client, Tab) {
    let mut agent = env.client(token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    (agent, tab)
}

#[tokio::test]
async fn host_loss_answers_host_unavailable_and_outcome_unknown() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
    eventually!(
        "the title",
        agent.tab_info(&tab).await.unwrap().title.text == FAKE_TITLE
    );

    // A mutation and a read are in flight when the host goes: the change
    // may have run, the read did not matter.
    host.stall.store(true, Ordering::SeqCst);
    let (change, read) = (env.client(&token).await, env.client(&token).await);
    let (t1, t2) = (tab.clone(), tab.clone());
    let change = tokio::spawn(async move {
        let mut c = change;
        c.navigate(&t1, "http://fixture.test/never").await
    });
    let read = tokio::spawn(async move {
        let mut c = read;
        c.snapshot(&t2).await
    });
    eventually!("both calls reach the host", host.calls().len() >= 3);
    host.quit().await;
    let err = within("the change", change).await.unwrap().unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::OutcomeUnknown), "{err}");
    let err = within("the read", read).await.unwrap().unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");

    // Later calls never reach anyone: reads and changes alike say so.
    let err = agent.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");
    let err = agent
        .navigate(&tab, "http://fixture.test/c")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");
    let err = agent.click(&tab, "e1").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");
    let err = agent.open_tab(None).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");

    // The tab keeps what the service knew: id, URL, title.
    let info = agent.tab_info(&tab).await.unwrap();
    assert_eq!(
        (info.url.as_str(), info.title.text.as_str(), info.revision),
        ("http://fixture.test/b", FAKE_TITLE, 2)
    );
    assert_eq!(agent.list_tabs().await.unwrap()[0].tab, tab);
    assert_eq!(agent.usage().await.unwrap().loaded_tabs, 1);
}

/// An app whose tabs a window can watch. Without `pictures` it never answers
/// a screenshot.
async fn watchable_app(env: &Env, host_token: &str, pictures: bool) -> JoinHandle<()> {
    let caps = ["open", "navigate", "screenshot", "dialogs", "drive"];
    let (mut calls, sender) = Host::connect(&env.socket, host_token, "fake", &caps)
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match &call.call {
                HostOp::Screenshot { .. } if !pictures => continue,
                HostOp::Screenshot { .. } => HostResult::Screenshot {
                    png_base64: format!("{:08}", call.id),
                    element: None,
                    geometry: None,
                },
                _ => HostResult::Done,
            };
            if sender.reply(call.id, 1, Ok(result)).await.is_err() {
                return;
            }
        }
    })
}

#[tokio::test]
async fn a_watch_that_starts_as_its_app_goes_waits_for_the_next_one() {
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let first = watchable_app(&env, &grant.host_token, false).await;
    let mut agent = env.client(&grant.token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let watcher = env.client(&env.owner).await;
    let (session, watched) = (grant.workspace.clone(), tab.clone());
    let watch = tokio::spawn(async move { Watch::open(watcher, &session, &watched).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!watch.is_finished(), "it waits for the first picture");

    first.abort();
    eventually!("host loss", agent.workspace_capabilities().await.is_err());
    let _second = watchable_app(&env, &grant.host_token, true).await;
    let mut watch = within("the watch", watch).await.unwrap().unwrap();
    watch.next().await.unwrap().expect("a first picture");
}

#[tokio::test]
async fn a_watched_tab_waits_for_its_app_to_come_back() {
    let env = start().await;
    let mut owner = env.client(&env.owner).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let first = watchable_app(&env, &grant.host_token, true).await;
    let mut agent = env.client(&grant.token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let watcher = env.client(&env.owner).await;
    let mut watch = Watch::open(watcher, &grant.workspace, &tab).await.unwrap();
    watch.next().await.unwrap().expect("a first picture");
    let session = grant.workspace.as_str();
    owner.browser().watched_dialog(session, &tab).await.unwrap();

    first.abort();
    eventually!("host loss", agent.snapshot(&tab).await.is_err());
    eventually!(
        "the window hears that the app is away",
        owner
            .browser()
            .watched_dialog(session, &tab)
            .await
            .is_err_and(|error| error.code() == Some(ErrorCode::HostUnavailable))
    );
    let press = DriveInput::Key {
        key: "Enter".into(),
    };
    let sent = owner.browser().drive(session, &tab, press).await;
    let code = sent.unwrap_err().code();
    assert_eq!(code, Some(ErrorCode::HostUnavailable));
    // Several of the watch's captures fail meanwhile.
    let waits = async { while let Ok(Some(_)) = watch.next().await {} };
    let waits = tokio::time::timeout(Duration::from_secs(1), waits).await;
    waits.expect_err("the watch goes on");

    // One that begins meanwhile waits for the app too.
    let watcher = env.client(&env.owner).await;
    let (other, watched) = (grant.workspace.clone(), tab.clone());
    let begins = tokio::spawn(async move { Watch::open(watcher, &other, &watched).await });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let _second = watchable_app(&env, &grant.host_token, true).await;
    within("the second watch", begins).await.unwrap().unwrap();
    let back = owner.browser().watched_dialog(session, &tab).await.unwrap();
    assert!(!back.driving, "the key that failed took no control");
    agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
    within("a picture from the app that came back", watch.next())
        .await
        .unwrap()
        .expect("the watch goes on");
}

#[tokio::test]
async fn a_call_the_host_never_answers_times_out() {
    let env = start().await;
    env.service
        .set_host_timing(Duration::from_millis(200), Duration::from_millis(400));
    let token = env.hosted_workspace().await;
    let mut host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;

    host.stall.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let err = agent
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::OutcomeUnknown), "{err}");
    assert!(started.elapsed() >= Duration::from_millis(200));
    let err = agent.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");

    // Silent past the grace period, the host counts as gone: its connection
    // closes and later calls never leave the service.
    let serve = host.tasks.remove(1);
    within("the host connection to close", serve).await.unwrap();
    let err = agent
        .navigate(&tab, "http://fixture.test/c")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");
    assert_eq!(
        host.calls()
            .iter()
            .filter(|c| matches!(c, HostOp::Navigate { .. }))
            .count(),
        1,
        "only the first navigation ever reached the host"
    );
}

#[tokio::test]
async fn a_reattached_host_reopens_tabs_by_url_and_replays_nothing() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    agent.navigate(&tab, "http://fixture.test/b").await.unwrap();
    let before = agent.snapshot(&tab).await.unwrap();
    assert_eq!(before.revision, 2);

    first.quit().await;
    eventually!("host loss", agent.snapshot(&tab).await.is_err());
    // A change asked while nobody hosts never reaches a host, now or later.
    let err = agent
        .navigate(&tab, "http://fixture.test/lost")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");

    let second = env.host(&token).await;
    let after = agent.snapshot(&tab).await.unwrap();
    // The same tab came back at its last URL, as a new document.
    assert_eq!(after.url, "http://fixture.test/b");
    assert!(after.revision > before.revision, "{after:?} {before:?}");
    assert_eq!(
        agent.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url: "http://fixture.test/b".into()
        })
    );
    next_event(&mut events, |e| {
        matches!(
            e,
            Event::Notice {
                notice: Notice::Reloaded { .. }
            }
        )
    })
    .await;
    assert_eq!(
        second.calls(),
        [
            HostOp::OpenTab {
                url: Some("http://fixture.test/b".into())
            },
            HostOp::Snapshot {
                root: None,
                show_revealed_passwords: None
            }
        ],
        "the new host got one open per tab and no replayed navigation"
    );
    assert_eq!(second.log.lock().unwrap()[0].tab, tab.0);
    // The revision keeps growing from there, and the tab list agrees.
    agent.navigate(&tab, "http://fixture.test/c").await.unwrap();
    let list = agent.list_tabs().await.unwrap();
    assert_eq!(list[0].url, "http://fixture.test/c");
    assert!(list[0].revision > after.revision);
    second.quit().await;
}

#[tokio::test]
async fn a_sleeping_view_is_woken_before_the_next_call() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let before = agent.snapshot(&tab).await.unwrap();
    let identity = agent.last_identity().unwrap().clone();

    host.sender
        .event(
            &tab.0,
            HostEvent::View {
                state: ViewState::Asleep,
            },
        )
        .await
        .unwrap();
    eventually!(
        "the view to sleep",
        agent.usage().await.unwrap().unloaded_tabs == 1
    );
    // Reading what the service holds does not wake it.
    agent.tab_info(&tab).await.unwrap();
    assert!(!host.calls().contains(&HostOp::Wake));

    let after = agent.snapshot(&tab).await.unwrap();
    let calls = host.calls();
    assert_eq!(
        &calls[calls.len() - 2..],
        [
            HostOp::Wake,
            HostOp::Snapshot {
                root: None,
                show_revealed_passwords: None
            }
        ]
    );
    assert!(after.revision > before.revision);
    assert_eq!(agent.last_identity(), Some(&identity));
    assert_eq!(
        agent.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url: "http://fixture.test/a".into()
        })
    );
    assert_eq!(agent.usage().await.unwrap().unloaded_tabs, 0);
    let err = agent
        .click(&tab, &ref_of(&before.content.text))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    host.quit().await;
}

#[tokio::test]
async fn a_hosted_tab_keeps_its_open_and_resolved_notes_across_sleep() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let before = agent.snapshot(&tab).await.unwrap();
    let other = agent.open_tab(None).await.unwrap();
    let other_page = agent.snapshot(&other).await.unwrap();
    for (target, page, text) in [
        (&tab, &before, "Resolve this"),
        (&other, &other_page, "Keep this open"),
    ] {
        agent
            .notes()
            .create_note(
                target,
                &ref_of(&page.content.text),
                page.revision,
                text,
                false,
            )
            .await
            .unwrap();
    }
    let sent = agent.notes().send_notes().await.unwrap();
    let resolved = agent.notes().resolve_note(&sent[0].note).await.unwrap();
    let expected = [resolved, sent[1].clone()];

    host.sender
        .event(
            &tab.0,
            HostEvent::View {
                state: ViewState::Asleep,
            },
        )
        .await
        .unwrap();
    eventually!(
        "the tab to sleep",
        agent.usage().await.unwrap().unloaded_tabs == 1
    );
    assert_eq!(agent.notes().list_notes(true).await.unwrap(), expected);
    assert!(!host.calls().contains(&HostOp::Wake));
    assert!(agent.snapshot(&tab).await.unwrap().revision > before.revision);
    assert!(host.calls().contains(&HostOp::Wake));
    assert_eq!(agent.notes().list_notes(true).await.unwrap(), expected);
    host.quit().await;
}

#[tokio::test]
async fn a_ref_from_before_a_reattach_is_stale_in_the_new_host() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let (mut old, tab) = with_tab(&env, &token).await;
    let old_ref = ref_of(&old.snapshot(&tab).await.unwrap().content.text);
    let identity = old.last_identity().unwrap().clone();

    first.quit().await;
    eventually!("host loss", old.snapshot(&tab).await.is_err());
    let second = env.host(&token).await;

    // The new host numbers a different element the same way; a second client
    // sees its ref, scoped to the new host.
    let mut other = env.client(&token).await;
    let new_ref = ref_of(&other.snapshot(&tab).await.unwrap().content.text);
    assert_eq!(other.last_identity(), Some(&identity));
    assert_ne!(new_ref, old_ref, "{new_ref}");
    other.click(&tab, &new_ref).await.unwrap();

    // The first client's ref is from the old document: it never acts.
    let err = old.click(&tab, &old_ref).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let clicks = |h: &FakeHost| {
        let calls = h.calls();
        calls
            .iter()
            .filter(|c| matches!(c, HostOp::Click { .. }))
            .count()
    };
    assert_eq!(clicks(&second), 1);
    second.quit().await;
}

#[tokio::test]
async fn a_call_queued_behind_the_reopen_reports_the_reload() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    first.quit().await;
    eventually!("host loss", agent.snapshot(&tab).await.is_err());

    // The host holds its answer to the reopen while a snapshot queues up.
    let second = FakeHost::connect_with(&env.socket, &env.host_token(&token), true)
        .await
        .unwrap();
    let snapshot = tokio::spawn(async move {
        let snap = agent.snapshot(&tab).await;
        (snap, agent.take_notice())
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    second.hold_open.store(false, Ordering::SeqCst);
    let (snap, notice) = within("the snapshot", snapshot).await.unwrap();
    assert!(snap.is_ok());
    assert!(
        matches!(notice, Some(Notice::Reloaded { .. })),
        "{notice:?}"
    );
    second.quit().await;
}

#[tokio::test]
async fn a_large_capture_reply_does_not_disconnect_the_host() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let shot = agent.screenshot(&tab).await.unwrap();
    assert_eq!(shot.png.len(), 3 << 20);
    // Still connected.
    agent.snapshot(&tab).await.unwrap();
    host.quit().await;
}

/// A tab the host refuses to reopen closes with an unknown reason.
#[tokio::test]
async fn a_reopen_the_host_rejects_closes_the_tab() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let mut events = env.client(&token).await.subscribe().await.unwrap();
    first.quit().await;
    eventually!("host loss", agent.snapshot(&tab).await.is_err());

    // The second host refuses; wait for it to be asked, then for the verdict.
    let second = FakeHost::connect_rejecting(&env.socket, &env.host_token(&token)).await;
    next_event(
        &mut events,
        |e| matches!(e, Event::TabClosed { tab: t } if *t == tab.0),
    )
    .await;
    assert!(agent.list_tabs().await.unwrap().is_empty());
    let err = agent.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    assert_eq!(agent.last_close_reason(), Some(CloseReason::Unknown));
    second.quit().await;
}

/// A host that keeps talking but never answers its reopens is dropped all
/// the same.
#[tokio::test]
async fn a_host_that_never_answers_its_reopens_is_dropped_whatever_else_it_says() {
    let env = start().await;
    env.service
        .set_host_timing(Duration::from_millis(200), Duration::from_millis(200));
    let token = env.hosted_workspace().await;
    let first = env.host(&token).await;
    let (agent, tab) = with_tab(&env, &token).await;
    first.quit().await;

    let second = FakeHost::connect_with(&env.socket, &env.host_token(&token), true)
        .await
        .unwrap();
    let chatter = {
        let (sender, tab) = (second.sender.clone(), tab.0.clone());
        tokio::spawn(async move {
            loop {
                let title = HostEvent::Title {
                    url: "http://fixture.test/a".into(),
                    title: "busy".into(),
                };
                let _ = sender.event(&tab, title).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    };
    // Another host can take over once the silent one is dropped.
    within("the silent host to be dropped", async {
        loop {
            match FakeHost::connect(&env.socket, &env.host_token(&token)).await {
                Ok(h) => break h.quit().await,
                Err(e) if e.code() == Some(ErrorCode::HostTaken) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await;
    chatter.abort();
    second.hold_open.store(false, Ordering::SeqCst);
    second.quit().await;
    drop(agent);
}

/// A call that sat unread in the socket past its deadline is skipped, not
/// run: the deadline is a moment on the shared clock, not a time from receipt.
#[tokio::test]
async fn a_call_that_waited_in_the_socket_past_its_deadline_is_not_run() {
    let env = start().await;
    env.service
        .set_host_timing(Duration::from_millis(200), Duration::from_secs(30));
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;

    host.pause.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let err = agent
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::OutcomeUnknown), "{err}");
    // The host reads the line only now, after the service gave up.
    host.pause.store(false, Ordering::SeqCst);
    eventually!(
        "the host to read the call",
        host.calls()
            .iter()
            .any(|c| matches!(c, HostOp::Navigate { .. }))
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let info = host.ctx.tab_info(&host.fake_tab(&tab.0)).await.unwrap();
    assert_eq!(info.url, "http://fixture.test/a", "the late call ran");
    host.quit().await;
}

/// A big reply from the host and a big call to it cross on the connection;
/// neither side's write may wait for the other's read.
#[tokio::test]
async fn a_large_reply_and_a_large_call_cross_without_deadlock() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut shooter, tab) = with_tab(&env, &token).await;
    let mut typist = env.client(&token).await;
    let r = ref_of(&shooter.snapshot(&tab).await.unwrap().content.text);

    let shot = tokio::spawn({
        let tab = tab.clone();
        async move { shooter.screenshot(&tab).await.map(|s| s.png.len()) }
    });
    let typed = tokio::spawn({
        let tab = tab.clone();
        async move {
            let text = "y".repeat(768 << 10);
            typist.type_text(&tab, &r, &text).await
        }
    });
    assert_eq!(
        within("the screenshot", shot).await.unwrap().unwrap(),
        3 << 20
    );
    within("the paste", typed).await.unwrap().unwrap();
    host.quit().await;
}

/// A host that keeps sending events but never reads cannot hold the writer
/// for ever: it is dropped once a write has stalled past the deadline and the
/// grace period, and another host can take over.
#[tokio::test]
async fn a_host_that_sends_but_never_reads_is_dropped() {
    let env = start().await;
    env.service
        .set_host_timing(Duration::from_millis(200), Duration::from_millis(200));
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let r = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);

    host.pause.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let chatter = {
        let (sender, tab) = (host.sender.clone(), tab.0.clone());
        tokio::spawn(async move {
            loop {
                let title = HostEvent::Title {
                    url: "http://fixture.test/a".into(),
                    title: "busy".into(),
                };
                let _ = sender.event(&tab, title).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    };
    // Bigger than the socket buffers, so the write cannot finish.
    let err = agent
        .type_text(&tab, &r, &"y".repeat(768 << 10))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::OutcomeUnknown), "{err}");
    within("the stalled host to be dropped", async {
        loop {
            match FakeHost::connect(&env.socket, &env.host_token(&token)).await {
                Ok(h) => break h.quit().await,
                Err(e) if e.code() == Some(ErrorCode::HostTaken) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await;
    chatter.abort();
    let err = agent
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::HostUnavailable), "{err}");
    host.quit().await;
}

/// #813: a host that shows tabs (`select_tab`) needs the view on screen for
/// input. A detached view answers `view_not_mounted`, a sleeping one is not
/// woken for input, and `select_tab` waits for the person's lease and picker.
#[tokio::test]
async fn select_tab_shows_a_tab_and_input_needs_it_on_screen() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = [
        "open",
        "snapshot",
        "input",
        "press",
        "select_option",
        "paste",
        "pick",
        "select_tab",
        // #967: describing a journaled input's target never wakes a view.
        "describe",
    ];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let seen: Arc<Mutex<Vec<(String, HostOp)>>> = Arc::default();
    // The tab whose view the fake app keeps detached.
    let detached: Arc<Mutex<Option<String>>> = Arc::default();
    let (log, hidden, replies) = (seen.clone(), detached.clone(), sender.clone());
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            log.lock()
                .unwrap()
                .push((call.tab.clone(), call.call.clone()));
            let result = match &call.call {
                HostOp::Press { .. } if hidden.lock().unwrap().as_ref() == Some(&call.tab) => {
                    Err(ErrorBody {
                        code: ErrorCode::ViewNotMounted,
                        message: "detached".into(),
                    })
                }
                HostOp::SelectTab => {
                    hidden.lock().unwrap().take_if(|tab| *tab == call.tab);
                    Ok(HostResult::Done)
                }
                HostOp::Wake => Ok(HostResult::Reloaded {
                    url: "http://fixture.test/a".into(),
                }),
                _ => Ok(HostResult::Done),
            };
            replies.reply(call.id, 1, result).await.unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let shown = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let other = agent.open_tab(Some("http://fixture.test/b")).await.unwrap();
    let host_ops = |tab: &Tab| -> Vec<HostOp> {
        let log = seen.lock().unwrap();
        log.iter()
            .filter(|(t, _)| *t == tab.0)
            .map(|(_, op)| op.clone())
            .collect()
    };

    // The host's refusal reaches the agent as the same code.
    *detached.lock().unwrap() = Some(other.0.clone());
    let err = agent.press(&other, None, "Enter").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::ViewNotMounted), "{err}");
    agent.select_tab(&other).await.unwrap();
    agent.press(&other, None, "Enter").await.unwrap();
    assert_eq!(
        host_ops(&other)[1..],
        [
            HostOp::Press {
                r#ref: None,
                key: "Enter".into()
            },
            HostOp::SelectTab,
            HostOp::Press {
                r#ref: None,
                key: "Enter".into()
            },
        ]
    );

    // A sleeping view is not woken for input; selecting it wakes it first.
    sender
        .event(
            &other.0,
            HostEvent::View {
                state: ViewState::Asleep,
            },
        )
        .await
        .unwrap();
    eventually!(
        "the view to sleep",
        agent.usage().await.unwrap().unloaded_tabs == 1
    );
    let before = host_ops(&other).len();
    let err = agent.press(&other, None, "Enter").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::ViewNotMounted), "{err}");
    let err = agent.paste(&other, None, "x").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::ViewNotMounted), "{err}");
    let err = agent.select_option(&other, "e1", "m").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::ViewNotMounted), "{err}");
    assert_eq!(host_ops(&other).len(), before, "nothing reached the host");
    agent.select_tab(&other).await.unwrap();
    assert_eq!(
        host_ops(&other)[before..],
        [HostOp::Wake, HostOp::SelectTab]
    );
    assert!(
        matches!(agent.take_notice(), Some(Notice::Reloaded { tab, .. }) if tab == other.0),
        "the woken page is a new document"
    );

    // The person's lease on any tab, or a picker armed in one, keeps the
    // window as it is; nothing reaches the host.
    let mut shell = env.client(&env.host_token(&token)).await;
    shell.browser().take_over(&shown).await.unwrap();
    let before = seen.lock().unwrap().len();
    let err = agent.select_tab(&other).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
    shell.browser().hand_back(&shown).await.unwrap();
    shell.pick_start(&shown).await.unwrap();
    let err = agent.select_tab(&other).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::PickerActive), "{err}");
    assert_eq!(
        seen.lock().unwrap()[before..],
        [(
            shown.0.clone(),
            HostOp::PickStart {
                show_revealed_passwords: None
            }
        )]
    );
    shell.pick_cancel(&shown).await.unwrap();
    eventually!("the pick to end", agent.select_tab(&other).await.is_ok());

    // A lease on a tab the person closed meanwhile no longer counts.
    let gone = agent.open_tab(Some("http://fixture.test/c")).await.unwrap();
    shell.browser().take_over(&gone).await.unwrap();
    let err = agent.select_tab(&other).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
    sender.event(&gone.0, HostEvent::Closed).await.unwrap();
    eventually!(
        "the tab to close",
        agent.list_tabs().await.unwrap().len() == 2
    );
    agent.select_tab(&other).await.unwrap();
}

/// A takeover that starts while a selection waits for the host's answer
/// waits for it, so no selection switches the window after the person took
/// control; the next selection is refused.
#[tokio::test]
async fn a_takeover_waits_for_a_selection_in_flight() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "select_tab"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel();
    let replies = sender.clone();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            if call.call == HostOp::SelectTab {
                // Answered only when the test says so.
                held_tx.send(call.id).unwrap();
                continue;
            }
            replies
                .reply(call.id, 1, Ok(HostResult::Done))
                .await
                .unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let a = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let b = agent.open_tab(Some("http://fixture.test/b")).await.unwrap();
    let selecting = tokio::spawn({
        let b = b.clone();
        async move {
            let result = agent.select_tab(&b).await;
            (agent, result)
        }
    });
    let id = within("the select to reach the host", held_rx.recv())
        .await
        .unwrap();
    let mut shell = env.client(&env.host_token(&token)).await;
    let takeover = tokio::spawn({
        let a = a.clone();
        async move {
            let result = shell.browser().take_over(&a).await;
            (shell, result)
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!takeover.is_finished(), "the takeover waits for the select");
    sender.reply(id, 1, Ok(HostResult::Done)).await.unwrap();
    let (mut agent, selected) = selecting.await.unwrap();
    selected.unwrap();
    let (_shell, taken) = takeover.await.unwrap();
    taken.unwrap();
    let err = agent.select_tab(&b).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
}

/// A takeover that waits for an agent's call lets no selection switch the
/// window meanwhile, and keeps no other tab from the person.
#[tokio::test]
async fn a_selection_is_refused_while_a_takeover_waits() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let caps = ["open", "snapshot", "press", "select_tab"];
    let (mut calls, sender) = Host::connect(&env.socket, &env.host_token(&token), "webkit", &caps)
        .await
        .unwrap();
    let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel();
    let replies = sender.clone();
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            if matches!(call.call, HostOp::Press { .. }) {
                // Answered only when the test says so.
                held_tx.send(call.id).unwrap();
                continue;
            }
            replies
                .reply(call.id, 1, Ok(HostResult::Done))
                .await
                .unwrap();
        }
    });
    let mut agent = env.client(&token).await;
    let a = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let b = agent.open_tab(Some("http://fixture.test/b")).await.unwrap();
    let mut presser = env.client(&token).await;
    let pressing = tokio::spawn({
        let a = a.clone();
        async move { presser.press(&a, None, "Enter").await }
    });
    let id = within("the press to reach the host", held_rx.recv())
        .await
        .unwrap();
    let mut shell = env.client(&env.host_token(&token)).await;
    let takeover = tokio::spawn({
        let a = a.clone();
        async move {
            let result = shell.browser().take_over(&a).await;
            (shell, result)
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!takeover.is_finished(), "the takeover waits for the press");
    let err = agent.select_tab(&b).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Busy), "{err}");
    let mut other = env.client(&env.host_token(&token)).await;
    within("the other tab", other.browser().take_over(&b))
        .await
        .unwrap();
    other.browser().hand_back(&b).await.unwrap();

    sender.reply(id, 1, Ok(HostResult::Done)).await.unwrap();
    pressing.await.unwrap().unwrap();
    let (mut shell, taken) = takeover.await.unwrap();
    taken.unwrap();
    let err = agent.select_tab(&b).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
    shell.browser().hand_back(&a).await.unwrap();
    agent.select_tab(&b).await.unwrap();
}

/// A host that does not show tabs answers `unsupported` without a call,
/// and its sleeping views still wake for input.
#[tokio::test]
async fn select_tab_is_unsupported_on_a_host_that_does_not_show_tabs() {
    let env = start().await;
    let token = env.hosted_workspace().await;
    let host = env.host(&token).await;
    let (mut agent, tab) = with_tab(&env, &token).await;
    let r = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);
    let calls = host.calls().len();
    let err = agent.select_tab(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    assert_eq!(host.calls().len(), calls);

    host.sender
        .event(
            &tab.0,
            HostEvent::View {
                state: ViewState::Asleep,
            },
        )
        .await
        .unwrap();
    eventually!(
        "the view to sleep",
        agent.usage().await.unwrap().unloaded_tabs == 1
    );
    // The woken page is a new document: the old ref is stale, not refused.
    let err = agent.click(&tab, &r).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    assert!(host.calls().contains(&HostOp::Wake));
    host.quit().await;
}

/// Each host call's page revision and op.
type CallLog = Arc<Mutex<Vec<(Option<u64>, HostOp)>>>;

/// A hosted profile window with an agent joined by a grant and a profile
/// host to ask; the workspace's host declares `caps` and logs its calls.
struct LoginWindow {
    agent: Client,
    tab: Tab,
    field: String,
    profile: clast_browser_sdk::ProfileHost,
    calls: CallLog,
    _host: JoinHandle<()>,
}

async fn login_window(env: &Env, caps: &[&str]) -> LoginWindow {
    let grant = env
        .client(&env.owner)
        .await
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let (host_token, workspace) = (grant.host_token, grant.workspace);
    let (mut calls, sender) = Host::connect(&env.socket, &host_token, "webkit", caps)
        .await
        .unwrap();
    let log: CallLog = Arc::default();
    let seen = log.clone();
    let serve = tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            seen.lock()
                .unwrap()
                .push((call.revision, call.call.clone()));
            let result = match &call.call {
                HostOp::Snapshot { .. } => HostResult::Snapshot {
                    held: None,
                    url: "https://example.test/login".into(),
                    content: "- textbox \"Password\" [ref=e1]".into(),
                },
                HostOp::BindLogin { .. } => HostResult::LoginBound {
                    binding: "b1".into(),
                    origin: "https://example.test".into(),
                    site: "example.test".into(),
                    usernames: vec!["ada".into()],
                    field: Default::default(),
                },
                _ => HostResult::Done,
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    });
    env.service.set_auto_allow_join(false);
    let mut requests = env.client(&host_token).await.subscribe().await.unwrap();
    let mut host = env.client(&host_token).await;
    host.browser()
        .set_profile_joinable("Clast Browser")
        .await
        .unwrap();
    let profile = ProfileHost::attach(env.client(&env.owner).await)
        .await
        .unwrap();
    let socket = env.socket.clone();
    let joining = tokio::spawn(async move {
        let mut pairing = Client::pair(&socket).await.unwrap();
        pairing
            .request_join(&workspace, "Claude Code")
            .await
            .unwrap()
    });
    let request =
        match next_event(&mut requests, |e| matches!(e, Event::JoinRequested { .. })).await {
            Event::JoinRequested { request, .. } => request,
            _ => unreachable!(),
        };
    host.browser().answer_join(request, true).await.unwrap();
    let joined = joining.await.unwrap();
    let mut agent = env.client(&joined.token).await;
    let tab = agent
        .open_tab(Some("https://example.test/login"))
        .await
        .unwrap();
    let field = ref_of(&agent.snapshot(&tab).await.unwrap().content.text);
    LoginWindow {
        agent,
        tab,
        field,
        profile,
        calls: log,
        _host: serve,
    }
}

#[tokio::test]
async fn a_login_fill_binds_then_fills_through_a_host_that_declares_it() {
    let env = start().await;
    let mut window = login_window(&env, &["open", "snapshot", "fill_login"]).await;
    let (mut agent, tab, field) = (window.agent, window.tab, window.field);
    let filling = tokio::spawn(async move {
        let filled = agent.signin().fill_login(&tab, &field).await;
        (agent, filled)
    });
    let request = match within("the request", window.profile.next())
        .await
        .unwrap()
        .unwrap()
    {
        Event::LoginFillRequested {
            request, usernames, ..
        } => {
            assert_eq!(usernames, ["ada"]);
            request
        }
        other => panic!("expected a login fill request, got {other:?}"),
    };
    // The host has bound the field and nothing is filled while the person
    // decides.
    let ops: Vec<_> = window
        .calls
        .lock()
        .unwrap()
        .iter()
        .skip(2)
        .cloned()
        .collect();
    assert_eq!(ops, [(Some(1), HostOp::BindLogin { r#ref: "e1".into() })]);
    window
        .profile
        .allow_login_fill(request, clast_browser_sdk::SigninScope::ThisTime, None)
        .await
        .unwrap();
    let (_agent, filled) = within("the fill", filling).await.unwrap();
    let filled = filled.unwrap();
    assert_eq!(
        (&*filled.site, &*filled.username, &*filled.value),
        ("example.test", "ada", "[secret]")
    );
    let ops: Vec<_> = window
        .calls
        .lock()
        .unwrap()
        .iter()
        .skip(2)
        .cloned()
        .collect();
    assert_eq!(
        ops[1].1,
        HostOp::FillLogin {
            binding: "b1".into(),
            username: "ada".into()
        }
    );
    assert_eq!(ops.len(), 2);
}

#[tokio::test]
async fn a_login_fill_is_unsupported_on_a_host_that_does_not_declare_it() {
    let env = start().await;
    let window = login_window(&env, &["open", "snapshot"]).await;
    let (mut agent, tab, field) = (window.agent, window.tab, window.field);
    let err = agent.signin().fill_login(&tab, &field).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Unsupported), "{err}");
    assert_eq!(
        window.calls.lock().unwrap().len(),
        2,
        "no host call went out"
    );
}

/// A hosted tab has no frame stream: while a person drives it, the service
/// captures it at `view.drive_fps`, less often while it stays the same, and
/// at once after an input.
#[tokio::test]
async fn a_driven_hosted_tab_is_captured_at_the_persons_rate() {
    let env = start().await;
    let files = env._dir.path().join("files");
    std::fs::create_dir_all(&files).unwrap();
    let fps = |watch, drive| {
        let text = format!("[view]\nwatch_fps = {watch}\ndrive_fps = {drive}\n");
        std::fs::write(files.join("settings.toml"), text).unwrap();
    };
    let mut owner = env.client(&env.owner).await;
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let caps = ["open", "screenshot", "drive"];
    let (mut calls, sender) = Host::connect(&env.socket, &grant.host_token, "fake", &caps)
        .await
        .unwrap();
    // How many captures the host took, and whether each looks different.
    let shots: Arc<std::sync::atomic::AtomicU64> = Arc::default();
    let moving = Arc::new(AtomicBool::new(true));
    let (taken, moves) = (shots.clone(), moving.clone());
    tokio::spawn(async move {
        while let Ok(Some(call)) = calls.next_call().await {
            let result = match &call.call {
                HostOp::Screenshot { .. } => {
                    let n = taken.fetch_add(1, Ordering::SeqCst);
                    let image = if moves.load(Ordering::SeqCst) { n } else { 0 };
                    HostResult::Screenshot {
                        png_base64: format!("{image:08}"),
                        element: None,
                        geometry: None,
                    }
                }
                HostOp::Viewport => HostResult::Viewport {
                    width: 800.0,
                    height: 600.0,
                },
                _ => HostResult::Done,
            };
            sender.reply(call.id, 1, Ok(result)).await.unwrap();
        }
    });
    let mut agent = env.client(&grant.token).await;
    let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
    let click = DriveInput::Click {
        x: 1.0,
        y: 1.0,
        count: 1,
        extend: false,
    };
    let count = || shots.load(Ordering::SeqCst);

    // One capture a second while watched, many more once driven.
    fps(1, 60);
    let watcher = env.client(&env.owner).await;
    let mut watch = Watch::open(watcher, &grant.workspace, &tab).await.unwrap();
    let first = watch.next().await.unwrap().unwrap();
    assert_eq!(first.css_size, Some([800.0, 600.0]));
    let before = count();
    owner
        .browser()
        .drive(&grant.workspace, &tab, click.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while count() < before + 10 {
            watch.next().await.unwrap().unwrap();
        }
    })
    .await
    .expect("ten captures in less than the ten seconds a watch takes");
    owner
        .browser()
        .drive_end(&grant.workspace, &tab)
        .await
        .unwrap();
    drop(watch);

    // A still tab at one frame a second is captured after 1, 2, 4 and 7
    // seconds. An input ends the wait.
    moving.store(false, Ordering::SeqCst);
    fps(1, 1);
    let watcher = env.client(&env.owner).await;
    let _watch = Watch::open(watcher, &grant.workspace, &tab).await.unwrap();
    owner
        .browser()
        .drive(&grant.workspace, &tab, click.clone())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(4700)).await;
    let before = count();
    owner
        .browser()
        .drive(&grant.workspace, &tab, click)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(900), async {
        while count() == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("an input wakes the watch");
}

/// A hosted workspace with two tabs, whose host sends each drive input it
/// gets to the test, which answers it.
struct Driven {
    session: String,
    a: Tab,
    b: Tab,
    host: HostSender,
    inputs: tokio::sync::mpsc::UnboundedReceiver<(String, u64)>,
}

impl Driven {
    async fn start(env: &Env) -> Self {
        let mut owner = env.client(&env.owner).await;
        let grant = owner
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
            .await
            .unwrap();
        let (mut calls, host) =
            Host::connect(&env.socket, &grant.host_token, "fake", &["open", "drive"])
                .await
                .unwrap();
        let (sent, inputs) = tokio::sync::mpsc::unbounded_channel();
        let replies = host.clone();
        tokio::spawn(async move {
            while let Ok(Some(call)) = calls.next_call().await {
                if matches!(call.call, HostOp::Drive { .. }) {
                    let _ = sent.send((call.tab, call.id));
                    continue;
                }
                let done = Ok(HostResult::Done);
                replies.reply(call.id, 1, done).await.unwrap();
            }
        });
        let mut agent = env.client(&grant.token).await;
        Self {
            session: grant.workspace,
            a: agent.open_tab(Some("http://fixture.test/a")).await.unwrap(),
            b: agent.open_tab(Some("http://fixture.test/b")).await.unwrap(),
            host,
            inputs,
        }
    }

    /// The next input the host gets: its tab and call.
    async fn input(&mut self) -> (String, u64) {
        within("an input", self.inputs.recv()).await.unwrap()
    }

    async fn answer(&mut self, call: u64) {
        let done = Ok(HostResult::Done);
        self.host.reply(call, 1, done).await.unwrap();
    }

    /// Sends `input` to `tab` on a connection of its own, which stays open.
    async fn drive(
        &self,
        env: &Env,
        tab: &Tab,
        input: DriveInput,
    ) -> JoinHandle<(Client, clast_browser_sdk::Result<()>)> {
        let mut person = env.client(&env.owner).await;
        let (session, tab) = (self.session.clone(), tab.clone());
        tokio::spawn(async move {
            let done = person.browser().drive(&session, &tab, input).await;
            (person, done)
        })
    }
}

fn click() -> DriveInput {
    DriveInput::Click {
        x: 1.0,
        y: 1.0,
        count: 1,
        extend: false,
    }
}

/// A press in a hosted tab lands while the page of the tab before it hangs.
#[tokio::test]
async fn a_hanging_hosted_tab_keeps_no_press_from_the_next_one() {
    let env = start().await;
    let mut driven = Driven::start(&env).await;
    let (a, b) = (driven.a.clone(), driven.b.clone());
    let hanging = driven.drive(&env, &a, click()).await;
    let first = driven.input().await;
    assert_eq!(first.0, a.0);
    let next = driven.drive(&env, &b, click()).await;
    let second = driven.input().await;
    assert_eq!(second.0, b.0);
    driven.answer(second.1).await;
    next.await.unwrap().1.unwrap();
    assert!(!hanging.is_finished(), "the first page still hangs");
    driven.answer(first.1).await;
    hanging.await.unwrap().1.unwrap();
}
