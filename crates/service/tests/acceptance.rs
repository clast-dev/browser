//! Acceptance for #619, #610, #615, #612, #613, #614 and #906: the public SDK against a running
//! `clast-browserd` with real Chromium and the pages in `browser/fixtures/`,
//! served from the test. Assertions are what a client observes, plus the
//! process and port checks the tickets ask for.
//!
//! This suite keeps its own executable because its TCP listener probe
//! checks the test process's file descriptors.

#[path = "acceptance/certificate_hosts.rs"]
mod certificate_hosts;
#[path = "acceptance/clip.rs"]
mod clip;
#[cfg(unix)]
#[path = "acceptance/crash.rs"]
mod crash;
#[path = "acceptance/device.rs"]
mod device;
#[path = "acceptance/file_activity.rs"]
mod file_activity;
#[path = "acceptance/frames.rs"]
mod frames;
#[path = "acceptance/page_script.rs"]
mod page_script;
#[path = "acceptance/passwords.rs"]
mod passwords;
#[path = "../../../tests/support/processes.rs"]
mod processes;
#[path = "acceptance/request_rules.rs"]
mod request_rules;
#[path = "acceptance/tab_close.rs"]
mod tab_close;
#[path = "acceptance/test_setup.rs"]
mod test_setup;
#[path = "acceptance/test_sign_in.rs"]
mod test_sign_in;
mod viewport;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    Area, BrowserMode, Client, CloseReason, Dialog, DialogKind, Error, ErrorCode, Event, Evidence,
    EvidenceKind, JournalDay, Level, LoadState, NetworkFilter, Notice, Role, SecretValue,
    SessionState, SnapshotScope, Step, Subscription, Tab, Target, Text, UploadSource, Usage, Watch,
    WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn chromium_sets_and_resets_only_the_requested_tabs_viewport() {
    let service = Service::launch_sized(Some("800x600@2"), |_| {}).await;
    viewport::exercise(&mut service.workspace().await).await;
}

/// #612: a workflow sets a preset before it reads the page, which sees
/// the preset's CSS size and ratio; another tab keeps its size; a reset
/// step restores it; an unknown preset is refused before any step runs.
#[tokio::test]
async fn a_workflow_sets_a_viewport_preset_before_it_reads_the_page() {
    let (service, base) = (
        Service::launch_sized(Some("800x600@2"), |_| {}).await,
        fixtures().await,
    );
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();
    let other = ws.open_tab(None).await.unwrap();
    let other_size = viewport::pixels(&mut ws, &other).await;
    let page = format!("{base}/viewport-metrics.html");
    let run = |steps: serde_json::Value| serde_json::from_value::<Vec<Step>>(steps);

    let steps = run(serde_json::json!([
        { "step": "set_viewport", "preset": "phone" },
        { "step": "navigate", "url": page },
        { "step": "assert", "text": "393x852@3" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.passed, 3, "{report:?}");
    assert_eq!(viewport::pixels(&mut ws, &tab).await, (1179, 2556));
    assert_eq!(viewport::pixels(&mut ws, &other).await, other_size);

    let custom = run(serde_json::json!([
        { "step": "set_viewport", "width": 500, "height": 400, "scale": 1.5 },
        { "step": "navigate", "url": page },
        { "step": "assert", "text": "500x400@1.5" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, custom).await.unwrap();
    assert_eq!(report.passed, 3, "{report:?}");
    assert_eq!(viewport::pixels(&mut ws, &tab).await, (750, 600));

    let reset = run(serde_json::json!([
        { "step": "set_viewport", "reset": true },
        { "step": "navigate", "url": page },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, reset).await.unwrap();
    assert_eq!(report.passed, 2, "{report:?}");
    assert_eq!(viewport::pixels(&mut ws, &tab).await, (1600, 1200));

    for bad in [
        serde_json::json!([{ "step": "set_viewport", "preset": "watch" }]),
        serde_json::json!([{ "step": "set_viewport", "preset": "phone", "width": 10 }]),
        serde_json::json!([{ "step": "set_viewport", "width": 9000, "height": 10 }]),
        serde_json::json!([{ "step": "set_viewport", "width": 300 }]),
    ] {
        assert!(run(bad.clone()).is_err(), "{bad}");
    }
    assert_eq!(viewport::pixels(&mut ws, &tab).await, (1600, 1200));
}

#[tokio::test]
async fn invalid_viewport_values_are_bad_requests() {
    use clast_browser_sdk::Viewport;

    let service = Service::start().await;
    let mut client = service.workspace().await;
    let tab = client.open_tab(None).await.unwrap();
    for viewport in [
        Viewport::new(0, 800, 1.0),
        Viewport::new(800, 8193, 1.0),
        Viewport::new(800, 600, 0.0),
        Viewport::new(800, 600, -1.0),
        Viewport::new(800, 600, 4.1),
        Viewport::new(3000, 4000, 3.0),
    ] {
        let error = client.set_viewport(&tab, Some(viewport)).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::BadRequest), "{viewport:?}");
    }
}

#[tokio::test]
async fn chromium_emulates_media_independently_per_tab() {
    use clast_browser_sdk::{Capability, ColorScheme, MediaFeatures, ReducedMotion};

    let service = Service::start().await;
    let base = fixtures().await;
    let page = format!("{base}/media-preferences.html");
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut ws = Client::connect_negotiated(&service.socket, &grant.token)
        .await
        .unwrap();
    assert!(
        ws.workspace_capabilities()
            .await
            .unwrap()
            .capabilities
            .contains(&Capability::EmulateMedia)
    );
    let tab = ws.open_tab(None).await.unwrap();
    let sibling = ws.open_tab(Some(&page)).await.unwrap();
    let defaults = ws.snapshot(&sibling).await.unwrap().content.text;
    let host_dark = defaults.contains("First script: dark");
    let host_reduce = defaults.contains("/ reduce");
    let host_color = if host_dark { "dark" } else { "light" };
    let host_motion = if host_reduce {
        "reduce"
    } else {
        "no-preference"
    };
    let other_color = if host_dark {
        ColorScheme::Light
    } else {
        ColorScheme::Dark
    };
    let other_motion = if host_reduce {
        ReducedMotion::NoPreference
    } else {
        ReducedMotion::Reduce
    };
    let other_motion_name = if host_reduce {
        "no-preference"
    } else {
        "reduce"
    };
    let update = |color_scheme, reduced_motion| MediaFeatures {
        color_scheme,
        reduced_motion,
    };

    ws.emulate_media(
        &tab,
        update(Some(ColorScheme::Light), Some(ReducedMotion::NoPreference)),
    )
    .await
    .unwrap();
    ws.navigate(&tab, &page).await.unwrap();
    let first = media_snapshot(&mut ws, &tab, "light", "no-preference", "none").await;
    assert!(
        first.contains("First script: light / no-preference"),
        "{first}"
    );

    for (features, color, motion, events) in [
        (
            update(Some(ColorScheme::Dark), None),
            "dark",
            "no-preference",
            "dark",
        ),
        (
            update(None, Some(ReducedMotion::Reduce)),
            "dark",
            "reduce",
            "dark, reduce",
        ),
        (
            update(Some(ColorScheme::Light), None),
            "light",
            "reduce",
            "dark, reduce, light",
        ),
        (
            update(None, Some(ReducedMotion::NoPreference)),
            "light",
            "no-preference",
            "dark, reduce, light, no-preference",
        ),
    ] {
        ws.emulate_media(&tab, features).await.unwrap();
        media_snapshot(&mut ws, &tab, color, motion, events).await;
    }

    ws.emulate_media(
        &tab,
        update(Some(ColorScheme::Dark), Some(ReducedMotion::Reduce)),
    )
    .await
    .unwrap();
    ws.reload(&tab).await.unwrap();
    let reloaded = media_snapshot(&mut ws, &tab, "dark", "reduce", "none").await;
    assert!(
        reloaded.contains("First script: dark / reduce"),
        "{reloaded}"
    );
    assert_eq!(ws.snapshot(&sibling).await.unwrap().content.text, defaults);

    // Refuse the whole update if one field is invalid, even with a valid
    // change for the other. The typed SDK cannot send that request.
    use clast_browser_os::local::Stream;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut wire = BufReader::new(Stream::connect(&service.socket).await.unwrap());
    for (request, kind) in [
        (
            json!({"type": "hello", "protocol": clast_browser_protocol::PROTOCOL_VERSION, "token": grant.token}),
            "welcome",
        ),
        (
            json!({"type": "request", "id": 1, "op": {
                "op": "emulate_media", "tab": tab.0, "color_scheme": "light", "reduced_motion": "off"
            }}),
            "response",
        ),
    ] {
        wire.get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        wire.read_line(&mut line).await.unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["type"], kind);
        if kind == "response" {
            assert_eq!(reply["result"]["err"]["code"], "bad_request");
        }
    }
    let error = ws
        .emulate_media(&tab, MediaFeatures::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::BadRequest));
    media_snapshot(&mut ws, &tab, "dark", "reduce", "none").await;

    ws.emulate_media(&tab, update(Some(other_color), Some(other_motion)))
        .await
        .unwrap();
    ws.emulate_media(&tab, update(Some(ColorScheme::Default), None))
        .await
        .unwrap();
    ws.reload(&tab).await.unwrap();
    let cleared = media_snapshot(&mut ws, &tab, host_color, other_motion_name, "none").await;
    assert!(
        cleared.contains(&format!("First script: {host_color} / {other_motion_name}")),
        "{cleared}"
    );

    ws.emulate_media(&tab, update(Some(other_color), None))
        .await
        .unwrap();
    ws.emulate_media(
        &tab,
        update(Some(ColorScheme::Default), Some(ReducedMotion::Default)),
    )
    .await
    .unwrap();
    ws.reload(&tab).await.unwrap();
    let reset = media_snapshot(&mut ws, &tab, host_color, host_motion, "none").await;
    assert!(
        reset.contains(&format!("First script: {host_color} / {host_motion}")),
        "{reset}"
    );
    assert_eq!(ws.snapshot(&sibling).await.unwrap().content.text, defaults);
}

async fn media_snapshot(
    ws: &mut Client,
    tab: &Tab,
    color: &str,
    motion: &str,
    events: &str,
) -> String {
    let current = format!("Current: {color} / {motion}");
    let background = if color == "dark" {
        "rgb(24, 24, 24)"
    } else {
        "rgb(245, 245, 245)"
    };
    let duration = if motion == "reduce" { "0s" } else { "0.25s" };
    let css = format!("CSS: {background} / {duration}");
    let events = format!("Events: {events}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = ws.snapshot(tab).await.unwrap().content.text;
        if [&current, &css, &events]
            .into_iter()
            .all(|text| snapshot.contains(text))
        {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "wanted {current}, {css}, {events}; got {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A running service in its own temporary state directory.
struct Service {
    child: Child,
    socket: PathBuf,
    state: tempfile::TempDir,
}

impl Service {
    async fn start() -> Self {
        Self::start_with(&[]).await
    }

    async fn start_with(env: &[(&str, &str)]) -> Self {
        Self::launch(|cmd| {
            cmd.envs(env.iter().copied());
        })
        .await
    }

    async fn launch(configure: impl FnOnce(&mut Command)) -> Self {
        // The same on every machine: unset, it follows the main screen.
        Self::launch_sized(Some("800x600"), configure).await
    }

    /// With this `--window-size`, or the service's default for `None`.
    async fn launch_sized(size: Option<&str>, configure: impl FnOnce(&mut Command)) -> Self {
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let mut cmd = daemon(&socket, &state.path().join("state"));
        if let Some(size) = size {
            cmd.args(["--window-size", size]);
        }
        configure(&mut cmd);
        // Reaped if the wait below fails; handed to `Self` once listening.
        let mut reap = Reap(vec![cmd.spawn().unwrap()]);
        // The first run downloads the pinned Chromium.
        let deadline = Instant::now() + Duration::from_secs(600);
        while clast_browser_os::local::Stream::connect(&socket)
            .await
            .is_err()
        {
            if let Some(status) = reap.0[0].try_wait().unwrap() {
                panic!("clast-browserd exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let child = reap.0.pop().unwrap();
        Self {
            child,
            socket,
            state,
        }
    }

    fn owner_token(&self) -> String {
        std::fs::read_to_string(self.state.path().join("state/owner-token")).unwrap()
    }

    async fn workspace(&self) -> Client {
        let grant = Client::connect(&self.socket, &self.owner_token())
            .await
            .unwrap()
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        Client::connect(&self.socket, &grant.token).await.unwrap()
    }

    /// A new workspace's request connection and its event stream.
    async fn subscribed(&self) -> (Client, Subscription) {
        let grant = Client::connect(&self.socket, &self.owner_token())
            .await
            .unwrap()
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
            .await
            .unwrap();
        let events = Client::connect(&self.socket, &grant.token).await.unwrap();
        let events = events.subscribe().await.unwrap();
        let ws = Client::connect(&self.socket, &grant.token).await.unwrap();
        (ws, events)
    }

    /// Browser processes the service started (Chromium's own helpers are
    /// children of the browser, not of the service).
    fn browsers(&self) -> Vec<u32> {
        processes::all()
            .into_iter()
            .filter(|p| p.ppid == self.child.id() && p.command.contains("chrome-headless"))
            .map(|p| p.pid)
            .collect()
    }

    /// The browser and every process below it.
    fn browser_tree(&self) -> Vec<u32> {
        let all = processes::all();
        let mut tree = self.browsers();
        let mut i = 0;
        while i < tree.len() {
            let parent = tree[i];
            tree.extend(all.iter().filter(|p| p.ppid == parent).map(|p| p.pid));
            i += 1;
        }
        tree
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        processes::stop(&mut self.child);
    }
}

fn daemon(socket: &Path, state_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_clast-browserd"));
    cmd.arg("--socket")
        .arg(socket)
        .arg("--state-dir")
        .arg(state_dir)
        .stdout(Stdio::null());
    cmd
}

/// TCP sockets in LISTEN state owned by any of `pids`.
#[cfg(target_os = "linux")]
fn listening_tcp(pids: &[u32]) -> Vec<String> {
    let mut inodes = std::collections::HashSet::new();
    for pid in pids {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd.path())
                && let Some(inode) = link
                    .to_str()
                    .and_then(|l| l.strip_prefix("socket:["))
                    .and_then(|l| l.strip_suffix(']'))
            {
                inodes.insert(inode.to_owned());
            }
        }
    }
    let mut found = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let text = std::fs::read_to_string(table).unwrap_or_default();
        for row in text.lines().skip(1) {
            let f: Vec<_> = row.split_whitespace().collect();
            // st 0A = LISTEN; field 9 is the socket inode.
            if f.len() > 9 && f[3] == "0A" && inodes.contains(f[9]) {
                found.push(format!("{table} {}", f[1]));
            }
        }
    }
    found
}

#[cfg(windows)]
fn listening_tcp(pids: &[u32]) -> Vec<String> {
    let out = Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .output()
        .expect("netstat runs");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|row| {
            let f: Vec<_> = row.split_whitespace().collect();
            // Protocol, local address, foreign address, state, process.
            matches!(f[..], ["TCP", _, _, "LISTENING", pid]
                if pid.parse().is_ok_and(|pid| pids.contains(&pid)))
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(target_os = "macos")]
fn listening_tcp(pids: &[u32]) -> Vec<String> {
    let list: Vec<_> = pids.iter().map(u32::to_string).collect();
    let out = Command::new("lsof")
        .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-p", &list.join(",")])
        .output()
        .expect("lsof runs");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}

fn fixture_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures"))
}

/// Serves `browser/fixtures/` on 127.0.0.1; returns the base URL.
async fn fixtures() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let target = request.split_whitespace().nth(1).unwrap_or("/");
                let name = target
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .trim_start_matches('/');
                let page = (!name.is_empty() && !name.contains(['/', '\\']))
                    .then(|| std::fs::read_to_string(fixture_dir().join(name)).ok())
                    .flatten();
                let (status, body) = match page {
                    Some(body) => ("200 OK", body),
                    None if name == "no-content" => ("204 No Content", String::new()),
                    None => ("404 Not Found", String::new()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

/// The ref on the snapshot line that contains `needle`.
fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in\n{snapshot}"));
    let start = line.find("[ref=").expect("line has a ref") + 5;
    line[start..].split(']').next().unwrap().to_owned()
}

// #619

#[tokio::test]
async fn opens_a_fixture_page_and_reads_its_url_and_title() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let url = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();

    let info = ws.tab_info(&tab).await.unwrap();
    assert_eq!(info.url, url);
    assert_eq!(info.title.text, "Counter");
    assert_eq!(info.title.origin, base, "the title is page text: untrusted");
}

#[tokio::test]
async fn a_second_client_gets_a_browser_of_its_own() {
    let (service, base) = (Service::start().await, fixtures().await);
    // No call needed the browser yet (#924).
    assert!(service.browsers().is_empty());

    let mut first = service.workspace().await;
    first
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let mut second = service.workspace().await;
    let tab = second
        .open_tab(Some(&format!("{base}/other.html")))
        .await
        .unwrap();
    assert!(
        second
            .snapshot(&tab)
            .await
            .unwrap()
            .content
            .text
            .contains("Elsewhere")
    );

    assert_ne!(first.role(), second.role(), "separate workspaces");
    // #48: each session in its own Chromium, on its own profile.
    assert_eq!(service.browsers().len(), 2);
}

// #638

/// A server that accepts connections and never answers; returns its URL.
async fn never_answers() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hang", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    url
}

#[tokio::test]
async fn a_disconnected_clients_navigation_frees_its_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let before = ws.list_tabs().await.unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang = format!("http://{}/hang", listener.local_addr().unwrap());
    // Drop the client only after Chromium has started the navigation.
    let (_connection, _) = tokio::select! {
        accepted = tokio::time::timeout(Duration::from_secs(15), listener.accept()) => {
            accepted.expect("Chromium never connected").unwrap()
        }
        finished = ws.navigate(&tab, &hang) => panic!("the navigation finished: {finished:?}"),
    };
    drop(ws);

    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    // The server still owes a reply, and Chromium's navigation deadline is 30 s.
    let snap = tokio::time::timeout(Duration::from_secs(15), ws.snapshot(&tab))
        .await
        .expect("the tab stayed busy after its client left")
        .unwrap();
    assert_eq!(
        snap.url,
        format!("{base}/counter.html"),
        "the navigation stopped"
    );
    let after = ws.list_tabs().await.unwrap();
    let ids = |tabs: &[clast_browser_sdk::TabSummary]| -> Vec<Tab> {
        tabs.iter().map(|t| t.tab.clone()).collect()
    };
    assert_eq!(ids(&after), ids(&before), "no tab leaked or lost");
}

/// A trace stop whose client hangs up still writes its file, and that
/// file still counts against the workspace's 16 kept traces (Codex review
/// on #639).
#[tokio::test]
async fn a_dropped_trace_stop_still_prunes_old_traces() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let button = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Add one");
    let dir = service.state.path().join("state/traces");
    let traces = || -> Vec<PathBuf> {
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect()
    };
    for _ in 0..16 {
        ws.recording().chromium_trace_start(&tab).await.unwrap();
        ws.click(&tab, &button).await.unwrap();
        ws.recording().chromium_trace_stop(&tab).await.unwrap();
    }

    // Hang up at growing delays until one lands inside a stop: after the
    // service started it, before it answered.
    for delay in (1..=40).map(|i| Duration::from_millis(i * 2)) {
        ws.recording().chromium_trace_start(&tab).await.unwrap();
        ws.click(&tab, &button).await.unwrap();
        let before = traces();
        assert_eq!(before.len(), 16);
        if let Ok(reply) =
            tokio::time::timeout(delay, ws.recording().chromium_trace_stop(&tab)).await
        {
            reply.unwrap();
            continue; // answered: not a hang-up
        }
        drop(ws);
        ws = Client::connect(&service.socket, &grant.token)
            .await
            .unwrap();
        // A new .json means the engine published the whole file. Once
        // published, this attempt must also finish pruning on its own.
        let saved = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(new) = traces().into_iter().find(|p| !before.contains(p)) {
                    return new;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let Ok(saved) = saved else {
            // The request may have been dropped before the daemon took it.
            // End that trace before trying again, and surface any stop error.
            ws.recording().chromium_trace_stop(&tab).await.unwrap();
            continue;
        };
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
        assert!(!raw["traceEvents"].as_array().unwrap().is_empty());
        tokio::time::timeout(Duration::from_secs(15), async {
            while traces().len() != 16 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the hung-up stop's file was not pruned");
        return;
    }
    panic!("no hang-up landed inside a stop");
}

#[tokio::test]
async fn tabs_are_listed_with_titles_and_closed_by_id() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let counter = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let other = ws
        .open_tab(Some(&format!("{base}/other.html")))
        .await
        .unwrap();

    let tabs = ws.list_tabs().await.unwrap();
    let listed: Vec<_> = tabs
        .iter()
        .map(|t| (&t.tab, t.title.text.as_str()))
        .collect();
    assert_eq!(listed, [(&counter, "Counter"), (&other, "Other")]);

    ws.close_tab(&counter).await.unwrap();
    let left: Vec<_> = ws
        .list_tabs()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.tab)
        .collect();
    assert_eq!(left, std::slice::from_ref(&other));
    let err = ws.snapshot(&counter).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    assert_eq!(ws.last_close_reason(), Some(CloseReason::Client));
    ws.snapshot(&other).await.unwrap();
}

#[tokio::test]
async fn no_tcp_debugging_port_is_open() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    ws.open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();

    // The probe works: this test process does listen (the fixture server).
    assert!(!listening_tcp(&[std::process::id()]).is_empty());

    let tree = service.browser_tree();
    assert!(tree.len() > 1, "browser with helper processes: {tree:?}");
    let mut owned = tree.clone();
    owned.push(service.child.id());
    assert_eq!(listening_tcp(&owned), Vec::<String>::new());

    let args = processes::command(tree[0]);
    assert!(args.contains("--remote-debugging-pipe"), "{args}");
    assert!(!args.contains("--remote-debugging-port"), "{args}");
}

#[tokio::test]
async fn cookies_do_not_cross_workspaces() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut first = service.workspace().await;
    let mut second = service.workspace().await;

    let tab = first
        .open_tab(Some(&format!("{base}/cookies.html?set=first")))
        .await
        .unwrap();
    let jar = first.snapshot(&tab).await.unwrap().content.text;
    assert!(jar.contains("cookies: [probe=first]"), "{jar}");

    let tab = second
        .open_tab(Some(&format!("{base}/cookies.html")))
        .await
        .unwrap();
    let jar = second.snapshot(&tab).await.unwrap().content.text;
    assert!(jar.contains("cookies: []"), "{jar}");

    // Still there for the workspace that set it.
    let tab = first
        .open_tab(Some(&format!("{base}/cookies.html")))
        .await
        .unwrap();
    let jar = first.snapshot(&tab).await.unwrap().content.text;
    assert!(jar.contains("cookies: [probe=first]"), "{jar}");
}

// #610

#[tokio::test]
async fn click_by_ref_changes_the_page() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();

    let before = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(before.contains(r#"heading "Count: 0""#), "{before}");
    let button = ref_of(&before, r#"button "Add one""#);

    ws.click(&tab, &button).await.unwrap();

    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains(r#"heading "Count: 1""#), "{after}");
    assert_eq!(
        ref_of(&after, r#"button "Add one""#),
        button,
        "same element, same document: same ref"
    );
}

#[tokio::test]
async fn typing_by_ref_changes_the_input_value() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/form.html")))
        .await
        .unwrap();
    let input = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"textbox "Name""#,
    );

    ws.type_text(&tab, &input, "Ada").await.unwrap();

    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        snap.contains(&format!(r#"textbox "Name" [ref={input}]: "Ada""#)),
        "{snap}"
    );
    assert!(snap.contains("Hello Ada"), "input event fired: {snap}");
}

// #813

#[tokio::test]
async fn journal_records_only_the_agent_fill_and_click_and_omits_the_value() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = host
        .open_tab(Some(&format!("{base}/editing.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap();
    let value = "fictional-private-input";
    agent.set_action("fill-name");
    agent
        .fill(
            &tab,
            &ref_of(&snap.content.text, r#"textbox "Name""#),
            value,
        )
        .await
        .unwrap();
    agent
        .click(&tab, &ref_of(&snap.content.text, r#"checkbox "Agree""#))
        .await
        .unwrap();
    assert!(agent.click(&tab, "e9999").await.is_err());
    let day = journal_day_with_events(&mut owner, 2).await;
    let path = service
        .state
        .path()
        .join("state/journal")
        .join(format!("{}-{}.jsonl", day.day, day.session));
    let file = std::fs::read_to_string(path).unwrap();
    assert!(!file.contains(value));
    let events: Vec<clast_browser_sdk::JournalEvent> = file
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [fill, click] = events.as_slice() else {
        panic!("expected two journal events: {events:?}");
    };
    assert_eq!((fill.op.as_str(), click.op.as_str()), ("fill", "click"));
    assert_eq!(fill.action.as_deref(), Some("fill-name"));
    assert_eq!(fill.value.as_deref(), Some("{value_1}"));
    assert_eq!(fill.revision, Some(snap.revision));
    assert_eq!(
        fill.target.as_ref().unwrap().role.as_deref(),
        Some("textbox")
    );
    assert_eq!(
        click.target.as_ref().unwrap().name.as_deref(),
        Some("Agree")
    );
    assert_eq!(fill.id.len(), 32);
    assert_ne!(fill.id, click.id);
}

// #967

#[tokio::test]
async fn journal_targets_carry_label_text_and_test_id() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/journal-targets.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    let button = ref_of(&snap, r#"button "Send the form""#);
    let field = ref_of(&snap, r#"textbox "Email""#);
    let value = "fictional-typed-address";
    agent.click(&tab, &button).await.unwrap();
    agent.fill(&tab, &field, value).await.unwrap();
    // The button's text now holds the filled value.
    agent.click(&tab, &button).await.unwrap();
    let long = ref_of(&snap, r#"button "aaaa"#);
    agent.click(&tab, &long).await.unwrap();
    let lone = ref_of(&snap, r#"button "Lone surrogate""#);
    agent.click(&tab, &lone).await.unwrap();
    let day = journal_day_with_events(&mut owner, 6).await;
    let path = service
        .state
        .path()
        .join("state/journal")
        .join(format!("{}-{}.jsonl", day.day, day.session));
    let file = std::fs::read_to_string(path).unwrap();
    assert!(!file.contains(value), "{file}");
    let events: Vec<clast_browser_sdk::JournalEvent> = file
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [_open, click, fill, again, long, lone] = events.as_slice() else {
        panic!("expected six journal events: {events:?}");
    };
    // A lone surrogate the page put in a string becomes U+FFFD.
    let lone = lone.target.as_ref().unwrap();
    assert_eq!(lone.test_id.as_deref(), Some("x\u{FFFD}y"));
    assert_eq!(lone.text.as_deref(), Some("Lone surrogate"));
    // A cut inside a surrogate pair drops the half, not the description.
    let long = long.target.as_ref().unwrap();
    assert_eq!(long.test_id.as_deref(), Some("long"));
    assert_eq!(long.text.as_deref(), Some("a".repeat(63).as_str()));
    let click = click.target.as_ref().unwrap();
    assert_eq!(click.test_id.as_deref(), Some("send-button"));
    assert_eq!(click.label.as_deref(), Some("Send the form"));
    assert_eq!(click.text.as_deref(), Some("Send"));
    let fill = fill.target.as_ref().unwrap();
    assert_eq!(fill.label.as_deref(), Some("Email"), "{fill:?}");
    let again = again.target.as_ref().unwrap();
    assert_eq!(again.test_id.as_deref(), Some("send-button"));
    assert_eq!(again.text, None, "text holding the filled value is dropped");
}

async fn journal_day_with_events(owner: &mut Client, expected: u64) -> JournalDay {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let days = owner.automation().journal_list().await.unwrap();
        if let [day] = days.as_slice()
            && day.events == expected
        {
            return day.clone();
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected} journal events: {days:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn journal_scrubs_a_workflow_secret_from_another_tab_after_close() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let first = host
        .open_tab(Some(&format!("{base}/form.html")))
        .await
        .unwrap();
    let second = host
        .open_tab(Some(&format!("{base}/editing.html")))
        .await
        .unwrap();
    // Both values match accessible names in the second tab.
    for (client, secret) in [(&mut agent, "Agree"), (&mut host, "Notes")] {
        let report = client
            .automation()
            .workflow_with_secrets(
                &first,
                [Step::Fill {
                    target: Target::Selector("input".into()),
                    text: Text::Secret("pw".into()),
                }],
                [("pw".into(), SecretValue(secret.into()))].into(),
            )
            .await
            .unwrap();
        assert!(report.failed.is_none(), "{report:?}");
    }
    agent.close_tab(&first).await.unwrap();
    for target in [r#"checkbox "Agree""#, r#"textbox "Notes""#] {
        let snapshot = agent.snapshot(&second).await.unwrap();
        agent
            .click(&second, &ref_of(&snapshot.content.text, target))
            .await
            .unwrap();
    }
    let day = journal_day_with_events(&mut owner, 4).await;
    let path = service
        .state
        .path()
        .join("state/journal")
        .join(format!("{}-{}.jsonl", day.day, day.session));
    let file = std::fs::read_to_string(path).unwrap();
    assert!(!file.contains("Agree") && !file.contains("Notes"), "{file}");
    for line in file.lines().skip(2) {
        let click: clast_browser_sdk::JournalEvent = serde_json::from_str(line).unwrap();
        assert_eq!(click.target.unwrap().name.as_deref(), Some("[secret]"));
    }
}

#[tokio::test]
async fn journal_uses_a_scoped_snapshot_for_the_click_target_and_page() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/editing.html")))
        .await
        .unwrap();
    let snapshot = agent
        .snapshot_scoped(
            &tab,
            SnapshotScope {
                root: Some(Target::Selector("input[type=checkbox]".into())),
                ..SnapshotScope::default()
            },
        )
        .await
        .unwrap();
    agent
        .click(&tab, &ref_of(&snapshot.content.text, r#"checkbox "Agree""#))
        .await
        .unwrap();
    journal_day_with_events(&mut owner, 2).await;
    let (events, _) = owner
        .automation()
        .journal_show(&grant.workspace, None)
        .await
        .unwrap();
    let click = &events[1];
    assert_eq!(
        click.target.as_ref().and_then(|t| t.name.as_deref()),
        Some("Agree")
    );
    assert_eq!(click.url.as_deref(), Some(base.as_str()));
    assert_eq!(click.revision, Some(snapshot.revision));
}

#[tokio::test]
async fn fill_replaces_a_fields_whole_value_and_reads_it_back() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/editing.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;

    for (field, text) in [
        (r#"textbox "Name""#, "Ada"),
        (r#"textbox "Notes""#, "new notes"),
        (r#"textbox "Story""#, "new story"),
    ] {
        let value = ws.fill(&tab, &ref_of(&snap, field), text).await.unwrap();
        assert_eq!(value.text, text, "{field}");
    }
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        after.contains(r#"textbox "Name""#) && after.contains(r#": "Ada""#),
        "{after}"
    );
    assert!(
        !after.contains("Wrong name") && !after.contains("old "),
        "{after}"
    );

    for field in [r#"textbox "Name""#, r#"textbox "Story""#] {
        let cleared = ws.fill(&tab, &ref_of(&snap, field), "").await;
        assert_eq!(cleared.unwrap().text, "", "{field}");
    }

    // The value the page kept, not the text sent.
    let code = ws
        .fill(&tab, &ref_of(&snap, r#"textbox "Code""#), "abc")
        .await
        .unwrap();
    assert_eq!(code.text, "ABC");

    let err = ws
        .fill(&tab, &ref_of(&snap, r#"checkbox "Agree""#), "x")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotInteractable), "{err}");
}

// #820

#[tokio::test]
async fn select_option_chooses_by_value_or_label_with_change_events() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/controls.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let size = ref_of(&snap, r#""Size""#);

    let (value, label) = ws.select_option(&tab, &size, "Medium").await.unwrap();
    assert_eq!((value.text.as_str(), label.text.as_str()), ("m", "Medium"));
    // A value wins over another option's label.
    let (value, label) = ws.select_option(&tab, &size, "Small").await.unwrap();
    assert_eq!(
        (value.text.as_str(), label.text.as_str()),
        ("Small", "Tiny")
    );
    // The option already shown: no events.
    ws.select_option(&tab, &size, "Small").await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        after.contains(r#"text "input m change m input Small change Small""#),
        "{after}"
    );

    for (r, option) in [
        (&size, "Large"),
        (&size, "xl"),
        (&size, "Nope"),
        // In a disabled fieldset.
        (&ref_of(&snap, r#""Locked""#), "b"),
        (&ref_of(&snap, r#""Many""#), "b"),
        (&ref_of(&snap, r#"textbox "Note""#), "Small"),
    ] {
        let err = ws.select_option(&tab, r, option).await.unwrap_err();
        assert_eq!(
            err.code(),
            Some(ErrorCode::NotInteractable),
            "{option}: {err}"
        );
    }
    let unchanged = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        unchanged.contains("change Small") && !unchanged.contains("change l"),
        "{unchanged}"
    );
    // A focus handler that replaced the select leaves nothing to change:
    // the page's new select is not reported as chosen.
    let err = ws
        .select_option(&tab, &ref_of(&snap, r#""Swap""#), "b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    // An option the focus handler adds is there to choose.
    let lazy = ref_of(&snap, r#""Lazy""#);
    let (value, label) = ws.select_option(&tab, &lazy, "Later").await.unwrap();
    assert_eq!(
        (value.text.as_str(), label.text.as_str()),
        ("later", "Later")
    );
}

#[tokio::test]
async fn paste_sends_a_paste_event_and_inserts_what_the_page_did_not_handle() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/controls.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let note = ref_of(&snap, r#"textbox "Note""#);

    ws.paste(&tab, Some(&note), "hello").await.unwrap();
    // Without a ref, into the element that has focus.
    ws.paste(&tab, None, " world").await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        after.contains(&format!(r#"textbox "Note" [ref={note}]: "hello world""#)),
        "{after}"
    );
    // Synthetic events; the snapshot collapses the second payload's
    // leading space.
    assert!(
        after.contains("synthetic paste hello insertText synthetic paste world insertText"),
        "{after}"
    );

    // A page that handles the paste itself gets the payload and nothing
    // more is inserted.
    let rich = ref_of(&snap, r#"textbox "Rich""#);
    ws.paste(&tab, Some(&rich), "data").await.unwrap();
    let rich_after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(rich_after.contains("handled data"), "{rich_after}");
    assert!(!rich_after.contains("handled datadata"), "{rich_after}");

    // The event reaches the focused input inside an open shadow root,
    // which handles it, so nothing is inserted there.
    let inner = ref_of(&rich_after, r#"textbox "Inner""#);
    ws.paste(&tab, Some(&inner), "deep").await.unwrap();
    let shadow = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(shadow.contains("inner deep"), "{shadow}");
    assert!(
        shadow.contains(&format!("textbox \"Inner\" [ref={inner}]\n")),
        "{shadow}"
    );
}

/// Polls the page until its snapshot contains `want`: a file's bytes are
/// read back asynchronously.
async fn snapshot_with(ws: &mut Client, tab: &Tab, want: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snap = ws.snapshot(tab).await.unwrap().content.text;
        if snap.contains(want) || Instant::now() > deadline {
            return snap;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn upload_sends_file_contents_in_chunks_to_a_file_input() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/controls.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let (doc, docs) = (ref_of(&snap, r#""Doc""#), ref_of(&snap, r#""Docs""#));

    // 5 MB: ten chunks on the socket, five DevTools calls into the page.
    let bytes: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    let sum = bytes
        .iter()
        .fold(0u64, |s, &b| (s + u64::from(b)) % 1_000_000_007);
    let big = UploadSource {
        name: "big.bin".into(),
        mime: "application/octet-stream".into(),
        bytes,
    };
    ws.upload(&tab, &doc, std::slice::from_ref(&big))
        .await
        .unwrap();
    let want = format!("input doc big.bin:5000000:application/octet-stream:{sum}");
    let after = snapshot_with(&mut ws, &tab, &want).await;
    assert!(after.contains(&want), "{after}");

    let small = |name: &str, text: &str| UploadSource {
        name: name.into(),
        mime: "text/plain".into(),
        bytes: text.as_bytes().to_vec(),
    };
    let two = [small("a.txt", "a"), small("b.txt", "bb")];
    ws.upload(&tab, &docs, &two).await.unwrap();
    let want = "docs a.txt:1:text/plain:97,b.txt:2:text/plain:196";
    let after = snapshot_with(&mut ws, &tab, want).await;
    assert!(after.contains(want), "{after}");

    for (r, files) in [
        // One file only.
        (&doc, &two[..]),
        (&ref_of(&snap, r#""Off""#), &two[..1]),
        (&ref_of(&snap, r#"textbox "Note""#), &two[..1]),
    ] {
        let err = ws.upload(&tab, r, files).await.unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::NotInteractable), "{r}: {err}");
    }
    let unchanged = ws.snapshot(&tab).await.unwrap().content.text;
    assert_eq!(unchanged.matches("a.txt").count(), 1, "{unchanged}");
}

/// A file at the 50 MB limit reaches the page whole.
#[tokio::test]
async fn upload_takes_a_file_at_the_size_limit() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/controls.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let doc = ref_of(&snap, r#""Doc""#);
    let size = clast_browser_sdk::MAX_UPLOAD_BYTES;
    let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let sum = bytes
        .iter()
        .fold(0u64, |s, &b| (s + u64::from(b)) % 1_000_000_007);
    let file = UploadSource {
        name: "limit.bin".into(),
        mime: String::new(),
        bytes,
    };
    ws.upload(&tab, &doc, &[file]).await.unwrap();
    let want = format!("doc limit.bin:{size}::{sum}");
    let after = snapshot_with(&mut ws, &tab, &want).await;
    assert!(after.contains(&want), "{after}");
}

/// The dialog a call opened: such a call ran, and says so instead of
/// returning what it would have.
fn opened(result: Result<(), Error>) -> Dialog {
    match result {
        Err(Error::DialogOpened(dialog)) => *dialog,
        other => panic!("expected a dialog to open, got {other:?}"),
    }
}

/// An `up` that opens a dialog, with its move or its release, ends the hold:
/// the page sees the button go up and the next click runs.
#[tokio::test]
async fn an_up_that_opens_a_dialog_ends_the_hold() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialog-on-release.html")))
        .await
        .unwrap();
    for (button, message, seen) in [
        (r#"button "Drop""#, "Dropped", "drop up"),
        (r#"button "Slide""#, "Slid", "slide up 0"),
    ] {
        let snap = ws.snapshot(&tab).await.unwrap().content.text;
        let held = ref_of(&snap, button);
        let down = Gesture::Down { x: 3.0, y: 3.0 };
        ws.pointer(&tab, &held, down, Origin::Border, Unit::Px)
            .await
            .unwrap();
        let up = Gesture::Up { x: 20.0, y: 5.0 };
        let up = ws
            .pointer(&tab, &held, up, Origin::Border, Unit::Px)
            .await
            .map(drop);
        assert_eq!(opened(up).message.text, message);
        ws.answer_dialog(&tab, true, None).await.unwrap();
        let count = ref_of(&snap, r#"button "Count""#);
        let click = Gesture::Click { x: 3.0, y: 3.0 };
        ws.pointer(&tab, &count, click, Origin::Border, Unit::Px)
            .await
            .unwrap();
        let page = ws.snapshot(&tab).await.unwrap().content.text;
        assert_eq!(page.matches(seen).count(), 1, "{page}");
    }
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        page.contains("drop up count 1 slide up 0 count 2"),
        "{page}"
    );
}

/// A press whose `mousedown` opens a dialog still releases the button: the
/// release waits for the answer, since the blocked page would drop it.
#[tokio::test]
async fn a_click_whose_press_opens_a_dialog_releases_the_button_after_the_answer() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let press = ref_of(&snap, r#"button "Press""#);

    // A click, a pointer click, and a held press whose press failed.
    for n in 0..3 {
        let result = match n {
            0 => ws.click(&tab, &press).await,
            1 => {
                let click = Gesture::Click { x: 3.0, y: 3.0 };
                ws.pointer(&tab, &press, click, Origin::Border, Unit::Px)
                    .await
                    .map(drop)
            }
            _ => {
                let down = Gesture::Down { x: 3.0, y: 3.0 };
                ws.pointer(&tab, &press, down, Origin::Border, Unit::Px)
                    .await
                    .map(drop)
            }
        };
        assert_eq!(opened(result).message.text, "Pressed");
        ws.answer_dialog(&tab, true, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let page = ws.snapshot(&tab).await.unwrap().content.text;
            if page.matches("press up").count() > n {
                break;
            }
            assert!(Instant::now() < deadline, "button left down: {page}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn a_dialog_returns_at_once_refuses_changes_and_is_answered() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let (ask, count) = (
        ref_of(&snap, r#"button "Ask""#),
        ref_of(&snap, r#"button "Count""#),
    );

    // A click whose handler calls confirm() does not wait for it.
    let started = Instant::now();
    let dialog = opened(ws.click(&tab, &ask).await);
    assert!(started.elapsed() < Duration::from_secs(10), "waited for it");
    assert_eq!(dialog.kind, DialogKind::Confirm);
    assert_eq!(dialog.message.text, "Delete everything?");
    assert_eq!(dialog.default_prompt, None);
    let seen = events_until(&mut events, |e| matches!(e, Event::DialogOpened { .. })).await;
    assert!(
        matches!(seen.last(), Some(Event::DialogOpened { tab: t, dialog: d })
            if *t == tab.0 && d.message.text == "Delete everything?"),
        "{seen:#?}"
    );

    // Another change is refused before it runs, and says why.
    let started = Instant::now();
    let err = ws.click(&tab, &count).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("confirm") && message.contains("Delete everything?"),
        "{message}"
    );
    assert!(message.contains("untrusted-page-content"), "{message}");
    let err = ws.navigate(&tab, &format!("{base}/controls.html")).await;
    assert_eq!(err.unwrap_err().code(), Some(ErrorCode::DialogOpen));
    // Reads that need the blocked page fail fast, rather than hang.
    let err = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    let err = ws.screenshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    assert!(started.elapsed() < Duration::from_secs(10), "a read hung");
    // Reads that do not need it still work.
    let info = ws.tab_info(&tab).await.unwrap();
    assert!(info.url.ends_with("/dialogs.html"), "{}", info.url);
    assert_eq!(ws.list_tabs().await.unwrap().len(), 1);
    assert!(ws.inspect().console(&tab, None).await.is_ok());

    // Dismissing is a cancel: the page sees false, and never saw the
    // refused click.
    ws.answer_dialog(&tab, false, None).await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("confirm false"), "{after}");
    assert!(!after.contains("count"), "{after}");
    let seen = events_until(&mut events, |e| matches!(e, Event::DialogClosed { .. })).await;
    assert!(
        matches!(seen.last(), Some(Event::DialogClosed { tab: t }) if *t == tab.0),
        "{seen:#?}"
    );

    // Accepting is an OK; changes work again, with the same refs.
    opened(ws.click(&tab, &ask).await);
    ws.answer_dialog(&tab, true, None).await.unwrap();
    ws.click(&tab, &count).await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("confirm true"), "{after}");
    assert!(after.contains("count 1"), "{after}");

    // With none open, an answer is a typed error.
    let err = ws.answer_dialog(&tab, true, None).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NoDialog), "{err}");
}

#[tokio::test]
async fn an_alert_and_a_prompt_are_answered_with_their_kind_and_text() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let (warn, name, long) = (
        ref_of(&snap, r#"button "Warn""#),
        ref_of(&snap, r#"button "Name""#),
        ref_of(&snap, r#"button "Long""#),
    );

    let alert = opened(ws.click(&tab, &warn).await);
    assert_eq!(alert.kind, DialogKind::Alert);
    assert_eq!(alert.message.text, "Careful");
    ws.answer_dialog(&tab, true, None).await.unwrap();

    let prompt = opened(ws.click(&tab, &name).await);
    assert_eq!(prompt.kind, DialogKind::Prompt);
    assert_eq!(prompt.message.text, "Your name?");
    assert_eq!(
        prompt.default_prompt.map(|p| p.text),
        Some("anon".to_owned())
    );
    ws.answer_dialog(&tab, true, Some("Ada")).await.unwrap();
    opened(ws.click(&tab, &name).await);
    ws.answer_dialog(&tab, false, Some("ignored"))
        .await
        .unwrap();
    opened(ws.click(&tab, &name).await);
    // Accepting without text keeps the default.
    ws.answer_dialog(&tab, true, None).await.unwrap();
    // The default the page gave, not the copy cut for display.
    let shown = opened(ws.click(&tab, &long).await);
    assert!(
        shown.default_prompt.is_some_and(|p| p.text.len() < 10_000),
        "cut for display"
    );
    ws.answer_dialog(&tab, true, None).await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        after.contains("alert done prompt Ada prompt null prompt anon long 10000"),
        "{after}"
    );
}

#[tokio::test]
async fn pointer_input_opens_and_is_refused_under_a_dialog() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let (ask, count) = (
        ref_of(&snap, r#"button "Ask""#),
        ref_of(&snap, r#"button "Count""#),
    );
    let click = Gesture::Click { x: 3.0, y: 3.0 };
    let started = Instant::now();
    let opened = ws
        .pointer(&tab, &ask, click.clone(), Origin::Border, Unit::Px)
        .await;
    let Err(Error::DialogOpened(dialog)) = opened else {
        panic!("the pointer click opened a dialog: {opened:?}")
    };
    assert_eq!(dialog.kind, DialogKind::Confirm);
    assert!(started.elapsed() < Duration::from_secs(10), "waited for it");
    // Every pointer gesture is a change, refused before anything is sent.
    for gesture in [
        click,
        Gesture::Hover { x: 3.0, y: 3.0 },
        Gesture::Wheel {
            x: 3.0,
            y: 3.0,
            delta_x: 0.0,
            delta_y: 10.0,
        },
        Gesture::Drag {
            path: vec![[1.0, 1.0], [5.0, 5.0]],
        },
        Gesture::ScrollIntoView {},
    ] {
        let err = ws
            .pointer(&tab, &count, gesture, Origin::Border, Unit::Px)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    }
    ws.answer_dialog(&tab, true, None).await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        after.contains("confirm true") && !after.contains("count"),
        "{after}"
    );
}

/// A page that alerts while it loads still opened: the tab and its id are
/// the caller's, and the dialog is waiting there.
#[tokio::test]
async fn a_dialog_during_the_first_load_still_opens_the_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialog-on-load.html")))
        .await
        .expect("the open succeeds");
    let seen = events_until(&mut events, |e| matches!(e, Event::DialogOpened { .. })).await;
    assert!(
        matches!(seen.last(), Some(Event::DialogOpened { tab: t, .. }) if *t == tab.0),
        "{seen:#?}"
    );
    assert_eq!(ws.list_tabs().await.unwrap().len(), 1);
    let err = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    assert!(err.to_string().contains("loading"), "{err}");
    let err = ws.navigate(&tab, &format!("{base}/controls.html")).await;
    assert_eq!(err.unwrap_err().code(), Some(ErrorCode::DialogOpen));
    ws.answer_dialog(&tab, true, None).await.unwrap();
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("loaded"), "{page}");
}

/// A hold's teardown under a dialog must still release the key in the page.
#[tokio::test]
async fn a_held_key_is_released_in_the_page_when_its_holder_leaves_under_a_dialog() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut holder = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut other = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = holder
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = holder.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&snap, r#"textbox "Field""#);
    holder.click(&tab, &field).await.unwrap();
    holder.key_down(&tab, "a").await.unwrap();
    // Enter in the field alerts, and the field keeps the focus.
    opened(holder.press(&tab, None, "Enter").await);
    drop(holder);
    // The hold ends with its connection; then the answer is allowed.
    let deadline = Instant::now() + Duration::from_secs(10);
    while other.answer_dialog(&tab, true, None).await.is_err() {
        assert!(Instant::now() < deadline, "the hold never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = other.snapshot(&tab).await.unwrap().content.text;
        if page.contains("keyup a") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the page never saw the key up: {page}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A button held down across calls is released in the page once the dialog
/// that opened meanwhile is answered, when its holder leaves.
#[tokio::test]
async fn a_held_pointer_is_released_in_the_page_when_its_holder_leaves_under_a_dialog() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut holder = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut other = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = holder
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = holder.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&snap, r#"textbox "Field""#);
    let down = Gesture::Down { x: 3.0, y: 3.0 };
    holder
        .pointer(&tab, &field, down, Origin::Border, Unit::Px)
        .await
        .unwrap();
    // Enter in the field alerts; the button is still down.
    opened(holder.press(&tab, None, "Enter").await);
    drop(holder);
    let deadline = Instant::now() + Duration::from_secs(10);
    while other.answer_dialog(&tab, true, None).await.is_err() {
        assert!(Instant::now() < deadline, "the hold never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = other.snapshot(&tab).await.unwrap().content.text;
        if page.contains("mouseup") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the page never saw the mouseup: {page}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A picker whose connection leaves under a dialog must not leave its
/// overlay behind: once the dialog is answered the pick is over.
#[tokio::test]
async fn a_picker_that_leaves_under_a_dialog_is_cancelled_after_the_answer() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut picker = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut other = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let events = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut events = events.subscribe().await.unwrap();
    let tab = picker
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = picker.snapshot(&tab).await.unwrap().content.text;
    let (slow, count) = (
        ref_of(&snap, r#"button "Slow""#),
        ref_of(&snap, r#"button "Count""#),
    );
    picker.click(&tab, &slow).await.unwrap();
    picker.pick_start(&tab).await.unwrap();
    events_until(&mut events, |e| matches!(e, Event::DialogOpened { .. })).await;
    drop(picker);
    let deadline = Instant::now() + Duration::from_secs(10);
    while other.answer_dialog(&tab, true, None).await.is_err() {
        assert!(Instant::now() < deadline, "the picker never left");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The overlay is gone: a new pick starts, and input reaches the page.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match other.pick_start(&tab).await {
            Ok(()) => break,
            Err(e) => assert!(Instant::now() < deadline, "the pick is still running: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    other.pick_cancel(&tab).await.unwrap();
    other.click(&tab, &count).await.unwrap();
    let page = other.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("count 1"), "{page}");
}

/// A tab restored after an idle unload whose page alerts while it loads is
/// restored: the dialog is on it, and answering it works.
#[tokio::test]
async fn a_dialog_while_an_unloaded_tab_is_restored_keeps_the_tab() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/alert-on-restore.html")))
        .await
        .unwrap();
    ws.snapshot(&tab).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The restore alerts, so the call is refused, but the tab is back.
    let err = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    assert!(err.to_string().contains("again"), "{err}");
    ws.answer_dialog(&tab, true, None).await.unwrap();
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("restored"), "{page}");
}

#[tokio::test]
async fn a_key_that_opens_a_dialog_leaves_the_tab_free_for_its_answer() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&snap, r#"textbox "Field""#);

    let started = Instant::now();
    let dialog = opened(ws.press(&tab, Some(&field), "Enter").await);
    assert_eq!(dialog.message.text, "Entered");
    // The key event is still waiting in the browser; reads, the refusal and
    // the answer must not wait behind it.
    let err = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    let err = ws.press(&tab, None, "Enter").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    ws.answer_dialog(&tab, true, None).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "something hung"
    );
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("entered"), "{after}");
    ws.press(&tab, Some(&field), "a").await.unwrap();
}

#[tokio::test]
async fn a_dialog_the_page_opens_on_its_own_blocks_the_next_change() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let (later, count) = (
        ref_of(&snap, r#"button "Later""#),
        ref_of(&snap, r#"button "Count""#),
    );

    // The timer fires after the click returned.
    ws.click(&tab, &later).await.unwrap();
    let seen = events_until(&mut events, |e| matches!(e, Event::DialogOpened { .. })).await;
    assert!(
        matches!(seen.last(), Some(Event::DialogOpened { dialog, .. })
            if dialog.message.text == "From a timer"),
        "{seen:#?}"
    );
    let err = ws.click(&tab, &count).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::DialogOpen), "{err}");
    assert!(err.to_string().contains("From a timer"), "{err}");
    ws.answer_dialog(&tab, true, None).await.unwrap();
    ws.click(&tab, &count).await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("timer true count 1"), "{after}");
}

#[tokio::test]
async fn a_workflow_stops_at_the_step_that_opens_a_dialog() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let report = ws
        .automation()
        .workflow(
            &tab,
            vec![
                Step::Click {
                    target: Target::Selector("#count".into()),
                },
                Step::Click {
                    target: Target::Selector("#ask".into()),
                },
                Step::Click {
                    target: Target::Selector("#count".into()),
                },
            ],
        )
        .await
        .unwrap();
    // The second step ran and opened it; the third did not run.
    assert_eq!(report.passed, 1);
    let failed = report.failed.expect("stopped at a step");
    assert_eq!(failed.step, 2);
    assert_eq!(failed.error.code, ErrorCode::DialogOpen);
    assert!(
        failed.error.message.contains("Delete everything?"),
        "{}",
        failed.error.message
    );
    // A workflow on a tab with a dialog open is refused whole.
    let again = ws
        .automation()
        .workflow(
            &tab,
            vec![Step::Click {
                target: Target::Selector("#count".into()),
            }],
        )
        .await;
    assert_eq!(again.unwrap_err().code(), Some(ErrorCode::DialogOpen));
    ws.answer_dialog(&tab, true, None).await.unwrap();
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("count 1 confirm true"), "{after}");
    assert!(!after.contains("count 2"), "{after}");
}

#[tokio::test]
async fn navigating_away_from_a_page_that_asks_to_stay_opens_a_beforeunload_dialog() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/dialogs.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    // The click gives the page the user activation Chromium wants before
    // it shows the dialog.
    ws.click(&tab, &ref_of(&snap, r#"button "Guard""#))
        .await
        .unwrap();
    // The click can return before its handler sets `onbeforeunload`; a
    // navigation sent in between leaves without asking.
    let guarded = snapshot_with(&mut ws, &tab, "guarded").await;
    assert!(guarded.contains("guarded"), "{guarded}");
    let elsewhere = format!("{base}/controls.html");

    let started = Instant::now();
    let dialog = opened(ws.navigate(&tab, &elsewhere).await);
    assert!(started.elapsed() < Duration::from_secs(10), "waited for it");
    assert_eq!(dialog.kind, DialogKind::BeforeUnload);
    // Staying keeps the page, and the tab can be driven again.
    ws.answer_dialog(&tab, false, None).await.unwrap();
    assert!(
        ws.tab_info(&tab)
            .await
            .unwrap()
            .url
            .ends_with("/dialogs.html")
    );
    let again = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(again.contains("guarded"), "{again}");

    // Leaving lets the navigation finish.
    opened(ws.navigate(&tab, &elsewhere).await);
    ws.answer_dialog(&tab, true, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ws
        .tab_info(&tab)
        .await
        .unwrap()
        .url
        .ends_with("/controls.html")
    {
        assert!(Instant::now() < deadline, "the page never left");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let err = ws.answer_dialog(&tab, true, None).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NoDialog), "{err}");
}

#[tokio::test]
async fn press_edits_a_field_and_submits_with_trusted_keys() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/editing.html")))
        .await
        .unwrap();
    let name = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"textbox "Name""#,
    );

    // Select all and delete, then type and submit: what a person does to
    // correct a field. Focus leaves the caret at the start, so Delete
    // without the selection would leave "rong name".
    ws.press(&tab, Some(&name), "Mod+A").await.unwrap();
    ws.press(&tab, None, "Delete").await.unwrap();
    let field = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        field.contains(&format!("textbox \"Name\" [ref={name}]\n")),
        "emptied: {field}"
    );
    ws.type_text(&tab, &name, "Grace").await.unwrap();
    ws.press(&tab, None, "Enter").await.unwrap();

    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        snap.contains(&format!(r#"textbox "Name" [ref={name}]: "Grace""#)),
        "{snap}"
    );
    assert!(snap.contains(r#"text "Submitted Grace""#), "{snap}");
    assert!(
        snap.contains("trusted Enter") && !snap.contains("untrusted"),
        "{snap}"
    );

    let err = ws.press(&tab, None, "Hyper+A").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
}

#[tokio::test]
async fn held_keys_shape_later_keys_and_a_disconnect_leaves_none_down() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let connect = || Client::connect(&service.socket, &grant.token);
    let mut ws = connect().await.unwrap();
    let tab = ws
        .open_tab(Some(&format!("{base}/editing.html")))
        .await
        .unwrap();
    let name = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"textbox "Name""#,
    );
    let value_of = |snap: &str| {
        snap.lines()
            .find(|l| l.contains(&format!("[ref={name}]")))
            .unwrap()
            .to_owned()
    };

    ws.fill(&tab, &name, "").await.unwrap();
    ws.key_down(&tab, "Shift").await.unwrap();
    ws.key_down(&tab, "a").await.unwrap();
    ws.key_up(&tab, "a").await.unwrap();
    ws.key_up(&tab, "Shift").await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(value_of(&snap).ends_with(r#": "A""#), "{snap}");

    // A held modifier shapes an ordinary press too, and the press leaves it
    // down.
    ws.key_down(&tab, "Shift").await.unwrap();
    ws.press(&tab, None, "b").await.unwrap();
    ws.key_up(&tab, "Shift").await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(value_of(&snap).ends_with(r#": "AB""#), "{snap}");

    // A connection that leaves Shift down and goes away must not leave it
    // down for the next one.
    ws.key_down(&tab, "Shift").await.unwrap();
    let mut other = connect().await.unwrap();
    let busy = other.press(&tab, None, "a").await.unwrap_err();
    assert_eq!(busy.code(), Some(ErrorCode::InputBusy), "{busy}");
    drop(ws);
    let deadline = Instant::now() + Duration::from_secs(10);
    while other.press(&tab, None, "a").await.is_err() {
        assert!(Instant::now() < deadline, "the hold never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let snap = other.snapshot(&tab).await.unwrap().content.text;
    assert!(value_of(&snap).ends_with(r#": "ABa""#), "{snap}");
}

#[tokio::test]
async fn a_workflow_fills_and_presses() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "navigate", "url": format!("{base}/editing.html") },
        { "step": "fill", "selector": "#who", "text": "Ada" },
        { "step": "press", "selector": "#who", "key": "Enter" },
        { "step": "assert", "text": "Submitted Ada" },
        { "step": "press", "key": "Nope" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.passed, 4, "{report:?}");
    let failed = report.failed.unwrap();
    assert_eq!(failed.error.code, ErrorCode::BadRequest, "{failed:?}");
}

#[tokio::test]
async fn stale_ref_after_navigation_is_a_typed_error() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let button = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Add one");

    // Same page again: a new document with an identical button in the same
    // place. The old ref must not be matched to it by role or name.
    ws.navigate(&tab, &format!("{base}/counter.html"))
        .await
        .unwrap();
    let err = ws.click(&tab, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        snap.contains(r#"heading "Count: 0""#),
        "nothing clicked: {snap}"
    );
    assert_ne!(ref_of(&snap, "Add one"), button);

    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();

    let err = ws.click(&tab, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    // The new page's button got a fresh ref, never the old one.
    let other = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Elsewhere");
    assert_ne!(other, button);
    let err = ws.click(&tab, "e999").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownRef), "{err}");
}

// #659

#[tokio::test]
async fn back_forward_and_reload_move_through_the_tabs_history() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let (counter, other) = (format!("{base}/counter.html"), format!("{base}/other.html"));
    let tab = ws.open_tab(Some(&counter)).await.unwrap();
    let identity = ws.last_identity().unwrap().clone();
    assert_eq!(identity.engine.as_deref(), Some("chromium"));
    assert_eq!(identity.mode, BrowserMode::Headless);
    assert!(identity.incarnation.is_some());
    let first = ws.tab_info(&tab).await.unwrap();
    // The blank page a new tab starts on is not reachable.
    assert!(!first.can_go_back && !first.can_go_forward, "{first:?}");
    let err = ws.back(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NavigationFailed), "{err}");

    ws.navigate(&tab, &other).await.unwrap();
    let second = ws.tab_info(&tab).await.unwrap();
    assert!(second.can_go_back && !second.can_go_forward, "{second:?}");

    ws.back(&tab).await.unwrap();
    let back = ws.tab_info(&tab).await.unwrap();
    assert_eq!(
        (back.url.as_str(), back.title.text.as_str()),
        (counter.as_str(), "Counter")
    );
    assert!(back.can_go_forward, "{back:?}");
    assert!(![first.revision, second.revision].contains(&back.revision));

    ws.forward(&tab).await.unwrap();
    let forward = ws.tab_info(&tab).await.unwrap();
    assert_eq!(forward.url, other);
    assert!(![first.revision, second.revision, back.revision].contains(&forward.revision));
    let err = ws.forward(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NavigationFailed), "{err}");
    assert_eq!(ws.tab_info(&tab).await.unwrap().revision, forward.revision);

    // A reload is a new document: page state is gone.
    ws.back(&tab).await.unwrap();
    let button = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Add one");
    ws.click(&tab, &button).await.unwrap();
    let clicked = ws.snapshot(&tab).await.unwrap();
    assert!(
        clicked.content.text.contains(r#"heading "Count: 1""#),
        "{clicked:?}"
    );
    ws.reload(&tab).await.unwrap();
    let reloaded = ws.snapshot(&tab).await.unwrap();
    assert_ne!(reloaded.revision, clicked.revision);
    assert_eq!(reloaded.url, counter);
    assert!(
        reloaded.content.text.contains(r#"heading "Count: 0""#),
        "{reloaded:?}"
    );
    assert_eq!(ws.last_identity(), Some(&identity));
    assert_eq!(
        identity.incarnation,
        ws.list_tabs().await.unwrap()[0].incarnation
    );
    let err = ws.click(&tab, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    assert_eq!(ws.last_identity(), Some(&identity));
}

/// An iframe's own history entry commits nothing in the main frame; going
/// back over it must still finish promptly and keep the revision (review
/// finding on 3104c3e).
#[tokio::test]
async fn back_over_an_iframes_history_entry_finishes_and_keeps_the_revision() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let page = format!("{base}/frames.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let button = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Move frame");
    ws.click(&tab, &button).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let moved = loop {
        let info = ws.tab_info(&tab).await.unwrap();
        if info.can_go_back {
            break info;
        }
        assert!(Instant::now() < deadline, "the iframe never navigated");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    tokio::time::timeout(Duration::from_secs(5), ws.back(&tab))
        .await
        .expect("back over an iframe entry waited for a main-frame load")
        .unwrap();
    let back = ws.tab_info(&tab).await.unwrap();
    assert!(back.can_go_forward && !back.can_go_back, "{back:?}");
    assert_eq!((back.url, back.revision), (page, moved.revision));
    ws.click(&tab, &button).await.unwrap();
}

/// A form posted to its own URL is a second document under the same URL:
/// going back loads the first one, never ends on the history index alone
/// (Codex review on #683).
#[tokio::test]
async fn back_to_a_same_url_document_waits_for_its_load() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let page = format!("{base}/post.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let send = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Send");
    ws.click(&tab, &send).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let posted = loop {
        // Mid-commit the target reports an empty URL; wait for the page.
        let info = ws.tab_info(&tab).await.unwrap();
        if info.can_go_back && info.url == page {
            break info;
        }
        assert!(Instant::now() < deadline, "the form never posted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Send");

    ws.back(&tab).await.unwrap();
    let back = ws.tab_info(&tab).await.unwrap();
    assert_eq!(back.url, page);
    assert_ne!(
        back.revision, posted.revision,
        "back returned before the commit"
    );
    ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Send");
}

/// Dropping the initial blank entry must not drop history the page made
/// while loading (Codex review on #683).
#[tokio::test]
async fn history_a_page_makes_while_loading_is_kept() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let page = format!("{base}/pushstate.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let pushed = ws.tab_info(&tab).await.unwrap();
    assert_eq!(pushed.url, format!("{page}#pushed"));
    assert!(pushed.can_go_back, "{pushed:?}");

    ws.back(&tab).await.unwrap();
    let back = ws.tab_info(&tab).await.unwrap();
    assert_eq!((back.url, back.revision), (page, pushed.revision));
}

#[tokio::test]
async fn an_unloaded_tab_comes_back_at_a_new_revision() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let counter = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&counter)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&snap.content.text, "Add one");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let parked = ws.tab_info(&tab).await.unwrap();
    assert_eq!(parked.revision, snap.revision, "unloaded as it was");

    let again = ws.snapshot(&tab).await.unwrap();
    assert!(matches!(ws.take_notice(), Some(Notice::Reloaded { .. })));
    assert!(again.revision > parked.revision, "{again:?}");
    let err = ws.click(&tab, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let restored = ws.tab_info(&tab).await.unwrap();
    assert_eq!(restored.url, counter);
    assert!(restored.revision > parked.revision, "{restored:?}");
    // Its history is gone, the blank page it was restored from included.
    assert!(
        !restored.can_go_back && !restored.can_go_forward,
        "{restored:?}"
    );

    // A navigation that restores the tab at about:blank drops that page
    // too (Codex review on #683).
    tokio::time::sleep(Duration::from_secs(3)).await;
    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();
    assert!(matches!(ws.take_notice(), Some(Notice::Reloaded { .. })));
    let navigated = ws.tab_info(&tab).await.unwrap();
    assert!(!navigated.can_go_back, "{navigated:?}");
}

#[tokio::test]
async fn stop_ends_a_navigation_that_never_loads() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut loading = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut other = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let counter = format!("{base}/counter.html");
    let tab = loading.open_tab(Some(&counter)).await.unwrap();
    let before = loading.tab_info(&tab).await.unwrap().revision;

    let hang = never_answers().await;
    let stuck = {
        let tab = tab.clone();
        tokio::spawn(async move { loading.navigate(&tab, &hang).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    tokio::time::timeout(Duration::from_secs(2), other.stop(&tab))
        .await
        .expect("stop waited for the navigation it should end")
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(2), stuck)
        .await
        .expect("the stopped navigation kept waiting")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NavigationFailed), "{err}");

    // Nothing committed: same page, same revision.
    let info = other.tab_info(&tab).await.unwrap();
    assert_eq!((info.url, info.revision), (counter, before));
}

#[tokio::test]
async fn refs_from_an_older_revision_are_stale() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let counter = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&counter)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&snap.content.text, "Add one");
    assert_eq!(ws.tab_info(&tab).await.unwrap().revision, snap.revision);
    assert_eq!(ws.screenshot(&tab).await.unwrap().revision, snap.revision);

    // Input that does not navigate keeps the revision and the refs.
    ws.click(&tab, &button).await.unwrap();
    assert_eq!(ws.snapshot(&tab).await.unwrap().revision, snap.revision);
    // So does a same-document navigation: the document and its refs live on.
    ws.navigate(&tab, &format!("{counter}#below"))
        .await
        .unwrap();
    assert_eq!(ws.tab_info(&tab).await.unwrap().revision, snap.revision);
    ws.click(&tab, &button).await.unwrap();

    // Away and back. Chromium may restore the very same document from its
    // back-forward cache, but it is a new revision, so the old ref is stale.
    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();
    ws.back(&tab).await.unwrap();
    let restored = ws.snapshot(&tab).await.unwrap();
    assert_ne!(restored.revision, snap.revision);
    let count = |s: &clast_browser_sdk::Snapshot| {
        s.content
            .text
            .lines()
            .find(|l| l.contains("Count:"))
            .map(str::to_owned)
    };
    let err = ws.click(&tab, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let err = ws
        .screenshot_of(&tab, Area::Element(button.clone()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let after = ws.snapshot(&tab).await.unwrap();
    assert_eq!(count(&after), count(&restored), "nothing clicked");
    assert_eq!(after.revision, restored.revision);

    // A reload makes the refs of the revision before it stale too.
    let fresh = ref_of(&after.content.text, "Add one");
    ws.reload(&tab).await.unwrap();
    let err = ws.click(&tab, &fresh).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let err = ws.type_text(&tab, &fresh, "x").await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
}

#[tokio::test]
async fn traversing_fragment_history_keeps_the_revision_and_refs() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let url = format!("{base}/counter.html");
    let fragment = format!("{url}#below");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&snap.content.text, "Add one");
    ws.navigate(&tab, &fragment).await.unwrap();

    ws.back(&tab).await.unwrap();
    let back = ws.tab_info(&tab).await.unwrap();
    assert_eq!((back.url, back.revision), (url, snap.revision));
    ws.forward(&tab).await.unwrap();
    let forward = ws.tab_info(&tab).await.unwrap();
    assert_eq!((forward.url, forward.revision), (fragment, snap.revision));
    ws.click(&tab, &button).await.unwrap();
}

#[tokio::test]
async fn screenshot_has_the_viewport_size() {
    let base = fixtures().await;
    // Two sizes and densities: a capture of any fixed size cannot match
    // both.
    for (size, scale) in [((800, 600), 1), ((1000, 700), 2)] {
        let sized = format!("{}x{}@{scale}", size.0, size.1);
        let service = Service::launch_sized(Some(&sized), |_| {}).await;
        let mut ws = service.workspace().await;
        let tab = ws
            .open_tab(Some(&format!("{base}/form.html")))
            .await
            .unwrap();
        let snap = ws.snapshot(&tab).await.unwrap().content.text;
        let viewport = snap
            .split("viewport ")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or_else(|| panic!("no viewport line in {snap}"));
        let (w, h) = viewport.split_once('x').unwrap();
        let viewport: (u32, u32) = (w.parse().unwrap(), h.parse().unwrap());
        assert_eq!(viewport, size, "--window-size sets the viewport");

        let png = ws.screenshot(&tab).await.unwrap().png;
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
        // IHDR: width and height, big-endian, after the signature and the
        // chunk header.
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert_eq!((width, height), (size.0 * scale, size.1 * scale));
    }
}

/// #397: a tab nobody sized has a 16:9 viewport, and its screenshot the
/// main screen's pixels per point (1 where there is no screen).
#[tokio::test]
async fn a_headless_tab_without_a_size_is_16_to_9() {
    let service = Service::launch_sized(None, |_| {}).await;
    let mut ws = service.workspace().await;
    let page = "data:text/html,<p id=p></p><script>p.textContent = \
                `is ${innerWidth} ${innerHeight} ${devicePixelRatio} end`</script>";
    let tab = ws.open_tab(Some(page)).await.unwrap();
    let text = ws.snapshot(&tab).await.unwrap().content.text;
    let shown = text
        .split_once("is ")
        .unwrap()
        .1
        .split_once(" end")
        .unwrap()
        .0;
    let shown: Vec<f64> = shown.split(' ').map(|n| n.parse().unwrap()).collect();
    let [width, height, scale] = shown[..] else {
        panic!("{text}")
    };
    assert_eq!(width * 9.0, height * 16.0, "{shown:?}");
    #[cfg(not(target_os = "macos"))]
    assert_eq!((width, scale), (1280.0, 1.0));
    let png = ws.screenshot(&tab).await.unwrap().png;
    let pixels = u32::from_be_bytes(png[16..20].try_into().unwrap());
    assert_eq!(f64::from(pixels), width * scale);
}

/// The width and height of a tab's screenshot, in pixels.
async fn pixels(ws: &mut Client, tab: &Tab) -> (u32, u32) {
    let png = ws.screenshot(tab).await.unwrap().png;
    let at = |i: usize| u32::from_be_bytes(png[i..i + 4].try_into().unwrap());
    (at(16), at(20))
}

/// #611: Chromium's own 800x600 reaches no headless tab nobody sized,
/// however the tab came: the first, a later one, one the page opened, one
/// whose size an agent set and reset, and one in a browser started anew
/// after the engine slept.
#[tokio::test]
async fn every_headless_tab_nobody_sized_has_the_default_viewport() {
    let base = fixtures().await;
    let service = Service::launch_sized(None, |cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let first = ws
        .open_tab(Some(&format!("{base}/popup-click.html")))
        .await
        .unwrap();
    let default = pixels(&mut ws, &first).await;
    assert_eq!(default.0 * 9, default.1 * 16, "{default:?}");
    #[cfg(not(target_os = "macos"))]
    assert_eq!(default, (1280, 720));

    let later = ws.open_tab(None).await.unwrap();
    assert_eq!(pixels(&mut ws, &later).await, default, "a later tab");

    let page = ws.snapshot(&first).await.unwrap().content.text;
    ws.click(&first, &ref_of(&page, "Open two")).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let popup = loop {
        let tabs = ws.list_tabs().await.unwrap();
        if let Some(t) = tabs.into_iter().find(|t| t.url.ends_with("?one")) {
            break t.tab;
        }
        assert!(Instant::now() < deadline, "the click's tab opens");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        pixels(&mut ws, &popup).await,
        default,
        "a tab the page opened"
    );

    let phone = clast_browser_sdk::Viewport::new(393, 852, 3.0);
    ws.set_viewport(&later, Some(phone)).await.unwrap();
    assert_eq!(pixels(&mut ws, &later).await, (1179, 2556));
    ws.set_viewport(&later, None).await.unwrap();
    assert_eq!(pixels(&mut ws, &later).await, default, "a reset tab");

    for tab in ws.list_tabs().await.unwrap() {
        ws.close_tab(&tab.tab).await.unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browser never slept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let anew = ws.open_tab(None).await.unwrap();
    assert_eq!(
        pixels(&mut ws, &anew).await,
        default,
        "after the engine slept"
    );
}

// #615

/// Width, height and RGB pixels (row-major) of a PNG.
fn decode(png: &[u8]) -> (u32, u32, Vec<[u8; 3]>) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    let channels = info.color_type.samples();
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    let pixels = buf[..info.buffer_size()]
        .chunks(channels)
        .map(|p| [p[0], p[1], p[2]])
        .collect();
    (info.width, info.height, pixels)
}

#[tokio::test]
async fn element_screenshot_is_the_elements_border_box() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/shot.html")))
        .await
        .unwrap();
    // The button sits below the fold: 123x45 inside a 3px blue border.
    let target = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Target");
    let png = ws
        .screenshot_of(&tab, Area::Element(target))
        .await
        .unwrap()
        .png;
    let (width, height, pixels) = decode(&png);
    assert_eq!((width, height), (129, 51));
    // Every edge pixel is border and every inner one is fill: a capture
    // shifted by one pixel would show the white page on one side.
    let (blue, red) = ([0, 0, 255], [255, 0, 0]);
    for y in 0..height {
        for x in 0..width {
            let edge = x < 3 || y < 3 || x >= width - 3 || y >= height - 3;
            let want = if edge { blue } else { red };
            assert_eq!(pixels[(y * width + x) as usize], want, "pixel {x},{y}");
        }
    }

    let full = ws.screenshot_of(&tab, Area::FullPage).await.unwrap().png;
    let (_, full_height, _) = decode(&full);
    assert_eq!(full_height, 2500, "the full page, not the viewport");
    // A longer page is cut at Chromium's largest texture, not refused.
    ws.navigate(&tab, &format!("{base}/tall.html"))
        .await
        .unwrap();
    let full = ws.screenshot_of(&tab, Area::FullPage).await.unwrap().png;
    assert_eq!(decode(&full).1, 16384);
    // So is an element taller than that.
    let tall = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        "Long button",
    );
    let shot = ws
        .screenshot_of(&tab, Area::Element(tall))
        .await
        .unwrap()
        .png;
    assert_eq!(decode(&shot).1, 16384);

    let err = ws
        .screenshot_of(&tab, Area::Element("e999".into()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownRef), "{err}");
}

#[tokio::test]
async fn page_text_is_marked_untrusted() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();

    let snap = ws.snapshot(&tab).await.unwrap();
    assert_eq!(snap.content.origin, base);
    assert!(snap.content.nonce.len() >= 16);
    let marked = snap.content.marked();
    assert!(marked.starts_with(&format!(
        "<<<untrusted-page-content nonce={} origin={base}>>>\n",
        snap.content.nonce
    )));
    assert!(marked.contains(r#"button "Add one""#));
    assert!(marked.ends_with(&format!(
        "\n<<<end-untrusted-page-content nonce={}>>>",
        snap.content.nonce
    )));
}

#[tokio::test]
async fn real_browser_rejects_bad_tokens() {
    let service = Service::start().await;
    let err = Client::connect(&service.socket, "not-a-token")
        .await
        .err()
        .expect("wrong token connects");
    assert_eq!(err.code(), Some(ErrorCode::Unauthorized), "{err}");
    let owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    assert_eq!(owner.role(), &Role::Owner);
}

// Review findings on 8a04322

#[tokio::test]
async fn a_click_never_lands_on_an_element_that_replaced_its_target() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/swap.html")))
        .await
        .unwrap();
    let original = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Original");

    // Moving onto the button replaces it with another one under the pointer.
    let err = ws.click(&tab, &original).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(snap.contains("nothing clicked"), "{snap}");
}

#[tokio::test]
async fn page_script_cannot_fool_the_hit_check() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    // The page patches elementFromPoint to swap the button right after a
    // hit test. The check runs in an isolated world, so the patch never
    // runs and the original is clicked.
    let tab = ws
        .open_tab(Some(&format!("{base}/guard.html?mode=wrap")))
        .await
        .unwrap();
    let original = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"button "Original""#,
    );
    ws.click(&tab, &original).await.unwrap();
    let log = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(log.contains("original clicked"), "{log}");
}

#[tokio::test]
async fn a_click_is_a_click_where_a_person_would_click() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    // A button that forwards to a hidden input works as it does for a person.
    let tab = ws
        .open_tab(Some(&format!("{base}/delegate.html")))
        .await
        .unwrap();
    let upload = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"button "Upload""#,
    );
    ws.click(&tab, &upload).await.unwrap();
    let log = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(log.contains("delegated"), "{log}");
}

#[tokio::test]
async fn a_button_inside_a_closed_shadow_root_is_clickable() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/closed-shadow.html")))
        .await
        .unwrap();
    let inside = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"button "Inside""#,
    );
    ws.click(&tab, &inside).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(snap.contains("inside clicked"), "{snap}");
}

#[tokio::test]
async fn an_element_wider_than_the_viewport_is_clicked_where_visible() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/wide.html")))
        .await
        .unwrap();
    let link = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"link "Wide link""#,
    );
    ws.click(&tab, &link).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(snap.contains("wide clicked"), "{snap}");
}

#[tokio::test]
async fn a_page_that_redirects_itself_finishes_loading() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let redirect = format!("{base}/redirect.html");
    // Opening includes a cold Chromium start as well as the redirect.
    let tab = tokio::time::timeout(Duration::from_secs(60), ws.open_tab(Some(&redirect)))
        .await
        .expect("opening the redirect never finished")
        .unwrap();
    assert_eq!(
        ws.tab_info(&tab).await.unwrap().url,
        format!("{base}/other.html")
    );
}

/// Reads the service's recorded console output without waking the tab.
async fn wait_for_console(ws: &mut Client, tab: &Tab, message: &str) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let log = ws.inspect().console(tab, None).await.unwrap();
            if log.messages.iter().any(|entry| entry.text.text == message) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the page never logged {message:?}"));
}

#[tokio::test]
async fn a_page_stuck_in_script_times_out_instead_of_hanging() {
    // This deadline also applies to setup calls such as Page.enable.
    let service = Service::start_with(&[("CLAST_BROWSER_CDP_TIMEOUT_MS", "10000")]).await;
    let page = "data:text/html,<button onclick=\"setTimeout(() => { \
                console.log('entering the loop'); for (;;) {} \
                }, 200)\">Hang</button>";
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(Some(page)).await.unwrap();
    let hang = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"button "Hang""#,
    );
    // Starts an endless loop on the page's main thread 200 ms later.
    ws.click(&tab, &hang).await.unwrap();
    wait_for_console(&mut ws, &tab, "entering the loop").await;

    // Acting on the page needs that thread, so the next click cannot be
    // answered. It must end as a typed timeout, not wait forever.
    let err = tokio::time::timeout(Duration::from_secs(30), ws.click(&tab, &hang))
        .await
        .expect("click never answered")
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Timeout), "{err}");
}

#[tokio::test]
async fn a_second_daemon_leaves_the_running_one_alone() {
    let service = Service::start().await;
    let token = service.owner_token();
    let mut ws = service.workspace().await;
    ws.open_tab(None).await.unwrap();

    // Reaped even if the assertion below fires (the regression it catches).
    let mut second = Reap(vec![
        daemon(&service.socket, &service.state.path().join("state"))
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = second.0[0].try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "second daemon kept running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(!status.success());

    // Same socket, same owner token, still answering.
    assert_eq!(service.owner_token(), token);
    let owner = Client::connect(&service.socket, &token).await.unwrap();
    assert_eq!(owner.role(), &Role::Owner);
    assert_eq!(service.browsers().len(), 1);
}

#[tokio::test]
async fn daemons_racing_for_one_socket_leave_exactly_one_running() {
    // Different state directories, same socket path, started together.
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("shared.sock");
    // Both stopped at the end, or when an assertion below fails.
    let mut daemons = Reap(Vec::new());
    for d in ["a", "b"] {
        // Pushed one by one: if the second spawn fails, the first is reaped.
        daemons.0.push(
            daemon(&socket, &dir.path().join(d))
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
    }

    let deadline = Instant::now() + Duration::from_secs(60);
    let (loser_status, state) = loop {
        if let Some(s) = daemons.0[0].try_wait().unwrap() {
            break (s, ["b", "a"]);
        }
        if let Some(s) = daemons.0[1].try_wait().unwrap() {
            break (s, ["a", "b"]);
        }
        assert!(Instant::now() < deadline, "both daemons kept running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(!loser_status.success());

    // The survivor owns the socket and answers its own owner token.
    let mut token = None;
    while Instant::now() < deadline {
        if let Ok(t) = std::fs::read_to_string(dir.path().join(state[0]).join("owner-token"))
            && Client::connect(&socket, &t).await.is_ok()
        {
            token = Some(t);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        token.is_some(),
        "the surviving daemon does not answer on the socket"
    );
    assert!(
        !dir.path().join(state[1]).join("owner-token").exists(),
        "the losing daemon wrote an owner token"
    );
}

// #615: console and network evidence

#[tokio::test]
async fn console_errors_and_failed_requests_show_through_the_sdk() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/evidence.html")))
        .await
        .unwrap();
    // The page's fetch and its timer run after load.
    let deadline = Instant::now() + Duration::from_secs(10);
    let failed = loop {
        let failed = ws
            .inspect()
            .network(
                &tab,
                NetworkFilter {
                    failed_only: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .requests;
        let thrown = ws
            .inspect()
            .console(&tab, Some(Level::Error))
            .await
            .unwrap()
            .messages
            .len()
            == 2;
        if !failed.is_empty() && thrown {
            break failed;
        }
        assert!(Instant::now() < deadline, "no failed request in time");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].url, format!("{base}/missing.json"));
    assert_eq!(failed[0].status, Some(404));

    let log = ws.inspect().console(&tab, None).await.unwrap();
    assert!(!log.missed_events);
    let all = log.messages;
    let lines: Vec<_> = all
        .iter()
        .map(|m| (m.level, m.text.text.as_str()))
        .collect();
    assert_eq!(
        lines[..3],
        [
            (Level::Info, "hello from evidence"),
            (Level::Warning, "careful"),
            (Level::Error, "boom from evidence 42"),
        ]
    );
    assert!(lines[3].1.contains("thrown from evidence"), "{lines:?}");
    assert_eq!(all[0].text.origin, base, "console text is page text");

    let errors = ws
        .inspect()
        .console(&tab, Some(Level::Error))
        .await
        .unwrap()
        .messages;
    assert_eq!(errors.len(), 2, "only errors: {errors:?}");
    let warnings = ws
        .inspect()
        .console(&tab, Some(Level::Warning))
        .await
        .unwrap()
        .messages;
    assert_eq!(warnings.len(), 3, "warnings and errors: {warnings:?}");
    assert_eq!(all[2].url, Some(format!("{base}/evidence.html")));
}

#[tokio::test]
async fn a_response_body_is_page_text_cut_to_the_size_asked() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let url = format!("{base}/evidence.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let doc = ws
        .inspect()
        .network(
            &tab,
            NetworkFilter {
                url_contains: Some("evidence.html"),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .requests;
    assert_eq!(doc.len(), 1, "{doc:?}");
    assert_eq!(
        (doc[0].resource_type.as_str(), doc[0].status),
        ("Document", Some(200))
    );

    let full = ws
        .inspect()
        .response_body(&tab, &doc[0].id, None)
        .await
        .unwrap();
    let text = full.text.expect("an HTML body is text");
    assert!(!full.truncated && text.text.contains("boom from evidence"));
    assert_eq!(text.origin, base);

    let cut = ws
        .inspect()
        .response_body(&tab, &doc[0].id, Some(15))
        .await
        .unwrap();
    assert!(cut.truncated);
    assert_eq!(cut.text.unwrap().text, "<!doctype html>");

    // An id from another tab, or none at all, is refused.
    let other = ws.open_tab(None).await.unwrap();
    let err = ws
        .inspect()
        .response_body(&other, &doc[0].id, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownRequest), "{err}");
}

#[tokio::test]
async fn a_trace_names_a_deliberate_long_task_and_keeps_to_its_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let mut other = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/longtask.html")))
        .await
        .unwrap();

    ws.recording().chromium_trace_start(&tab).await.unwrap();
    // #48: another session traces at the same time, in its own browser.
    let theirs = other.open_tab(None).await.unwrap();
    other
        .recording()
        .chromium_trace_start(&theirs)
        .await
        .unwrap();
    // A cross-site navigation moves the tab to a new renderer process.
    let base = base.replace("127.0.0.1", "localhost");
    let page = format!("{base}/longtask.html");
    ws.navigate(&tab, &page).await.unwrap();
    // Another workspace's page loads while the trace runs.
    other
        .open_tab(Some(&format!("{base}/other.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    ws.click(&tab, &ref_of(&snap.content.text, "Spin"))
        .await
        .unwrap();
    let trace = ws.recording().chromium_trace_stop(&tab).await.unwrap();

    let long = trace
        .long_tasks
        .iter()
        .find(|t| t.function.as_ref().map(|f| f.text.as_str()) == Some("deliberateLongTask"))
        .unwrap_or_else(|| panic!("no long task names the function: {trace:#?}"));
    assert!(long.duration_ms >= 200.0, "{long:?}");
    assert_eq!(long.url.as_deref(), Some(page.as_str()));
    assert_eq!(long.function.as_ref().unwrap().origin, base, "page text");
    let load = &trace.load;
    assert!(
        load.dom_content_loaded_ms.is_some() && load.load_ms.is_some(),
        "{load:?}"
    );
    assert!(load.dom_content_loaded_ms <= load.load_ms, "{load:?}");
    assert!(trace.duration_ms >= long.duration_ms, "{trace:?}");
    // The click's work, not the scheduler's wrappers around it. Not always
    // first: contributors count every page in the trace, and on a loaded
    // host the other page's layout took longer than the click.
    let click = trace
        .contributors
        .iter()
        .find(|c| c.activity == "EventDispatch")
        .unwrap_or_else(|| panic!("no contributor is the click: {trace:?}"));
    assert!(click.total_ms >= 200.0, "{click:?}");
    assert!(
        trace.contributors.iter().all(|c| c.activity != "RunTask"),
        "{trace:?}"
    );

    // The raw trace is valid trace JSON, private, and holds nothing of the
    // other workspace.
    let file = std::path::Path::new(&trace.file);
    assert!(file.starts_with(service.state.path().join("state/traces")));
    let raw = std::fs::read_to_string(file).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(!json["traceEvents"].as_array().unwrap().is_empty());
    assert!(raw.contains("deliberateLongTask"));
    assert!(
        !raw.contains("other.html"),
        "another workspace's page is in the trace"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    // A stop without a start fails; the other session's trace ends apart.
    let err = ws.recording().chromium_trace_stop(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Engine), "{err}");
    let theirs = other
        .recording()
        .chromium_trace_stop(&theirs)
        .await
        .unwrap();
    let raw = std::fs::read_to_string(&theirs.file).unwrap();
    assert!(!raw.contains("deliberateLongTask"), "{}", theirs.file);
}

#[tokio::test]
async fn a_recording_of_a_scripted_interaction_is_a_playable_movie() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let add = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "Add one");

    let before = Instant::now();
    ws.recording().chromium_record_start(&tab).await.unwrap();
    let started = Instant::now();
    // One recording per tab.
    let err = ws
        .recording()
        .chromium_record_start(&tab)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Busy), "{err}");
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        ws.click(&tab, &add).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let stopping = Instant::now();
    let rec = ws.recording().chromium_record_stop(&tab).await.unwrap();
    let after = Instant::now();

    // As long as the recording ran: at least from the start's reply to the
    // stop's request, at most from the start's request to the stop's reply.
    let ms = |d: Duration| d.as_millis() as u64;
    let (least, most) = (ms(stopping - started), ms(after - before));
    assert!(
        (least..=most).contains(&rec.duration_ms),
        "{rec:?} not in {least}..={most} ms"
    );
    // The first paint and one for each click, at least.
    assert!(rec.frames >= 4, "{rec:?}");
    assert!(!rec.truncated);

    let file = Path::new(&rec.file);
    assert!(file.starts_with(service.state.path().join("state/recordings")));
    assert_eq!(file.extension().unwrap(), "mov");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    let movie = std::fs::read(file).unwrap();
    let (duration_ms, frames) = read_movie(&movie);
    assert_eq!(duration_ms, rec.duration_ms);
    assert_eq!(frames.len() as u64, rec.frames);
    for f in &frames {
        assert!(f.starts_with(&[0xFF, 0xD8]) && f.ends_with(&[0xFF, 0xD9]));
    }
    // Plays: ffmpeg decodes every frame and sees the same duration. Skipped
    // where ffmpeg is not installed; the structure is checked above.
    if let Ok(probe) = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "stream=codec_name,nb_read_frames:format=duration",
        ])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(file)
        .output()
    {
        let out = String::from_utf8_lossy(&probe.stdout);
        assert!(
            probe.status.success() && probe.stderr.is_empty(),
            "{probe:?}"
        );
        assert!(out.contains("codec_name=mjpeg"), "{out}");
        assert!(
            out.contains(&format!("nb_read_frames={}", rec.frames)),
            "{out}"
        );
        let secs: f64 = out
            .lines()
            .find_map(|l| l.strip_prefix("duration="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (secs * 1000.0 - rec.duration_ms as f64).abs() < 2.0,
            "{out}"
        );
    }

    // A stop without a recording fails; a new one can start.
    let err = ws.recording().chromium_record_stop(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Engine), "{err}");
    // Closing a tab discards its recording and the unfinished file.
    ws.recording().chromium_record_start(&tab).await.unwrap();
    let dir = service.state.path().join("state/recordings");
    let count = || std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(count(), 2, "the finished movie and the one being written");
    ws.close_tab(&tab).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while count() > 1 {
        assert!(Instant::now() < deadline, "the unfinished file stayed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(file.exists());
}

/// A QuickTime movie's duration (ms) and its frames, from its `mvhd` and
/// its sample size and offset tables.
fn read_movie(data: &[u8]) -> (u64, Vec<&[u8]>) {
    fn child<'a>(mut data: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        loop {
            assert!(data.len() >= 8, "no {kind:?} atom");
            let be = |r: std::ops::Range<usize>| {
                data[r].iter().fold(0u64, |a, &b| a << 8 | u64::from(b)) as usize
            };
            let (size, head) = match be(0..4) {
                1 => (be(8..16), 16),
                n => (n, 8),
            };
            if &data[4..8] == kind {
                return &data[head..size];
            }
            data = &data[size..];
        }
    }
    let be =
        |b: &[u8], i: usize, n: usize| b[i..i + n].iter().fold(0u64, |a, &x| a << 8 | u64::from(x));
    let moov = child(data, b"moov");
    let mvhd = child(moov, b"mvhd");
    assert_eq!(be(mvhd, 12, 4), 1000, "millisecond timescale");
    let stbl = [b"trak", b"mdia", b"minf", b"stbl"]
        .iter()
        .fold(moov, |d, k| child(d, k));
    let (stsz, co64) = (child(stbl, b"stsz"), child(stbl, b"co64"));
    let count = be(stsz, 8, 4) as usize;
    let frames = (0..count)
        .map(|i| {
            let size = be(stsz, 12 + 4 * i, 4) as usize;
            let off = be(co64, 8 + 8 * i, 8) as usize;
            &data[off..off + size]
        })
        .collect();
    (be(mvhd, 16, 4), frames)
}

/// Stops the given daemons when dropped (SIGTERM, then SIGKILL after 10 s),
/// so a failing test leaves no daemon or browser behind. Owns the `Child`
/// handles and signals only children not yet reaped, so a recycled pid is
/// never hit.
struct Reap(Vec<Child>);

impl Drop for Reap {
    fn drop(&mut self) {
        for child in &mut self.0 {
            processes::stop(child);
        }
    }
}

// #612

#[tokio::test]
async fn a_token_cannot_address_another_workspaces_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut first = service.workspace().await;
    let mut second = service.workspace().await;
    let url = format!("{base}/counter.html");
    let tab = first.open_tab(Some(&url)).await.unwrap();

    // The same id from the other workspace names nothing there.
    let err = second.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab), "{err}");
    let err = second.close_tab(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::UnknownTab), "{err}");
    assert!(second.list_tabs().await.unwrap().is_empty());

    // Its own first tab gets the same id and stays its own.
    let own = second
        .open_tab(Some(&format!("{base}/other.html")))
        .await
        .unwrap();
    assert_eq!(own, tab);
    second
        .navigate(&own, &format!("{base}/form.html"))
        .await
        .unwrap();
    assert_eq!(first.tab_info(&tab).await.unwrap().url, url);
}

#[tokio::test]
async fn a_tab_being_traced_is_never_unloaded() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    ws.recording().chromium_trace_start(&tab).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Unloading would have closed the traced session and lost the trace.
    ws.recording().chromium_trace_stop(&tab).await.unwrap();
    assert_eq!(ws.take_notice(), None, "the tab stayed loaded");
    // Once the trace stopped, the tab unloads like any other.
    tokio::time::sleep(Duration::from_secs(3)).await;
    ws.snapshot(&tab).await.unwrap();
    assert!(
        matches!(ws.take_notice(), Some(Notice::Reloaded { .. })),
        "unloaded after the trace"
    );
}

#[tokio::test]
async fn a_tab_being_recorded_is_never_unloaded() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    ws.recording().chromium_record_start(&tab).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Unloading would have ended the screencast and discarded the movie.
    let rec = ws.recording().chromium_record_stop(&tab).await.unwrap();
    assert_eq!(ws.take_notice(), None, "the tab stayed loaded");
    assert!(rec.duration_ms >= 3000, "{rec:?}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    ws.snapshot(&tab).await.unwrap();
    assert!(
        matches!(ws.take_notice(), Some(Notice::Reloaded { .. })),
        "unloaded after the recording"
    );
}

/// CPU seconds Chromium's processes used over `window`, idle meanwhile.
#[cfg(target_os = "linux")]
async fn browser_cpu(service: &Service, window: Duration) -> f64 {
    let ticks = || -> u64 {
        service
            .browser_tree()
            .iter()
            .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok())
            .filter_map(|stat| {
                // Fields after the parenthesized name; utime and stime are
                // the 14th and 15th of the whole line.
                let rest = stat.rsplit_once(") ")?.1;
                let f: Vec<_> = rest.split_whitespace().collect();
                Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
            })
            .sum()
    };
    let before = ticks();
    tokio::time::sleep(window).await;
    // Linux reports in clock ticks of 1/100 s (USER_HZ).
    ticks().saturating_sub(before) as f64 / 100.0
}

fn heading_of(snapshot: &str) -> &str {
    snapshot
        .lines()
        .find(|l| l.contains("Freezes:"))
        .unwrap_or_else(|| panic!("no freeze line in\n{snapshot}"))
}

fn frames_of(snapshot: &str) -> u64 {
    let line = snapshot
        .lines()
        .find(|l| l.contains("Frames: "))
        .unwrap_or_else(|| panic!("no frames line in\n{snapshot}"));
    let n = line.split("Frames: ").nth(1).unwrap();
    n.trim_end_matches('"')
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// #19: an idle animating tab freezes after `--freeze-after` and stops
/// using CPU; its next call wakes it, with its page state, and it runs
/// again.
#[tokio::test]
async fn an_idle_tab_freezes_and_its_next_call_wakes_it() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--freeze-after", "3s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/busy.html")))
        .await
        .unwrap();
    #[cfg(target_os = "linux")]
    let running = {
        tokio::time::sleep(Duration::from_millis(300)).await;
        browser_cpu(&service, Duration::from_secs(2)).await
    };
    // Frozen within a check period (a quarter of `--freeze-after`).
    tokio::time::sleep(Duration::from_secs(3)).await;
    #[cfg(target_os = "linux")]
    {
        let frozen = browser_cpu(&service, Duration::from_secs(2)).await;
        assert!(
            frozen < 0.1 && frozen * 4.0 < running,
            "frozen {frozen}s against running {running}s of CPU in 2s"
        );
    }
    #[cfg(not(target_os = "linux"))]
    tokio::time::sleep(Duration::from_secs(2)).await;

    let woken = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        heading_of(&woken).contains("Freezes: 1, resumes: 1"),
        "{woken}"
    );
    assert_eq!(ws.take_notice(), None, "woken, not reloaded");
    // Shown and animating again, not only resumed.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let later = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(frames_of(&later) > frames_of(&woken), "{woken}\n{later}");
}

/// #19: a touched tab rests frozen and never unloads by the timer; an
/// untouched one freezes and still unloads.
#[tokio::test]
async fn a_touched_tab_stays_frozen_and_an_untouched_one_unloads() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--freeze-after", "1s", "--unload-idle-after", "3s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let url = format!("{base}/busy.html");
    let (touched, untouched) = (
        ws.open_tab(Some(&url)).await.unwrap(),
        ws.open_tab(Some(&url)).await.unwrap(),
    );
    let snap = ws.snapshot(&touched).await.unwrap().content.text;
    ws.click(&touched, &ref_of(&snap, r#"button "Click""#))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;

    let kept = ws.snapshot(&touched).await.unwrap().content.text;
    assert_eq!(ws.take_notice(), None, "touched: frozen, still loaded");
    assert!(kept.contains("Clicks: 1"), "{kept}");
    // More than once if a loaded host took over a second to send the click.
    assert!(!heading_of(&kept).contains("Freezes: 0"), "{kept}");
    ws.snapshot(&untouched).await.unwrap();
    assert!(
        matches!(ws.take_notice(), Some(Notice::Reloaded { .. })),
        "untouched: unloaded"
    );
}

/// #19: a workflow wakes a frozen tab as it starts, so a first `sleep`
/// step lets the page run instead of keeping it frozen until the next call.
#[tokio::test]
async fn a_workflow_wakes_a_frozen_tab_before_its_first_step() {
    let service = Service::launch(|cmd| {
        cmd.args(["--freeze-after", "1s"]);
    })
    .await;
    let page = "data:text/html,<h1>Lifecycle</h1><script>\
                document.addEventListener('freeze', () => console.log('frozen'));\
                document.addEventListener('resume', () => requestAnimationFrame(\
                    () => console.log('drew a frame after resume')));</script>";
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let connect = || Client::connect(&service.socket, &grant.token);
    let mut ws = connect().await.unwrap();
    let mut observer = connect().await.unwrap();
    let tab = ws.open_tab(Some(page)).await.unwrap();
    wait_for_console(&mut observer, &tab, "frozen").await;
    let workflow = ws
        .automation()
        .workflow(&tab, vec![Step::Sleep { ms: 5000 }]);
    tokio::pin!(workflow);
    // A snapshot would itself wake the tab. Read the recorded frame marker
    // so the only call that could have made the page run was the workflow.
    tokio::select! {
        biased;
        () = wait_for_console(&mut observer, &tab, "drew a frame after resume") => {}
        report = &mut workflow => panic!("the sleep ended before the page drew: {report:?}"),
    }
    assert_eq!(workflow.await.unwrap().passed, 1);
}

/// #19: a recorded tab is never frozen, as it is never unloaded.
#[tokio::test]
async fn a_tab_being_recorded_is_never_frozen() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--freeze-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/busy.html")))
        .await
        .unwrap();
    ws.recording().chromium_record_start(&tab).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    ws.recording().chromium_record_stop(&tab).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(heading_of(&snap).contains("Freezes: 0"), "{snap}");
}

#[tokio::test]
async fn an_idle_tab_unloads_and_its_next_call_reloads_it() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let url = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let before = ws.snapshot(&tab).await.unwrap().content.text;
    let button = ref_of(&before, r#"button "Add one""#);
    ws.click(&tab, &button).await.unwrap();
    assert_eq!(
        ws.take_notice(),
        None,
        "a loaded tab answers without notice"
    );

    // Input keeps the page past the timer (#939), until it navigates.
    let unload = || tokio::time::sleep(Duration::from_secs(3));
    unload().await;
    let kept = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(kept.contains(r#"heading "Count: 1""#), "{kept}");
    assert_eq!(ws.take_notice(), None, "touched: still loaded");
    ws.navigate(&tab, &url).await.unwrap();
    let before = ws.snapshot(&tab).await.unwrap().content.text;
    let button = ref_of(&before, r#"button "Add one""#);
    unload().await;

    // Listing does not need the page: still listed, not reloaded.
    let tabs = ws.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(
        (tabs[0].url.as_str(), tabs[0].title.text.as_str()),
        (url.as_str(), "Counter")
    );
    assert_eq!(ws.take_notice(), None);

    // The next call reloads it and says so. The old ref belongs to the
    // unloaded document: stale, never matched to the reloaded button.
    let err = ws.click(&tab, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    assert_eq!(
        ws.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url: url.clone()
        })
    );
    let after = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(
        after.contains(r#"heading "Count: 0""#),
        "the page reloaded: {after}"
    );
    assert_eq!(ws.take_notice(), None, "loaded again: no second notice");
    let fresh = ref_of(&after, r#"button "Add one""#);
    assert_ne!(fresh, button, "ref numbers are never reused");

    // A navigation does not load the old page first.
    unload().await;
    let other = format!("{base}/other.html");
    ws.navigate(&tab, &other).await.unwrap();
    assert_eq!(
        ws.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url: "about:blank".into()
        })
    );
    assert_eq!(ws.tab_info(&tab).await.unwrap().url, other);

    // An unloaded tab closes like any other.
    unload().await;
    ws.close_tab(&tab).await.unwrap();
    assert!(ws.list_tabs().await.unwrap().is_empty());
    let err = ws.snapshot(&Tab(tab.0.clone())).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    assert_eq!(ws.last_close_reason(), Some(CloseReason::Client));
}

fn usage(loaded: u64, unloaded: u64, max: Option<u64>) -> Usage {
    Usage {
        loaded_tabs: loaded,
        unloaded_tabs: unloaded,
        max_loaded_tabs: max,
    }
}

#[tokio::test]
async fn a_tab_past_the_budget_unloads_the_least_recently_used_one() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--max-loaded-tabs", "2", "--unload-idle-after", "off"]);
    })
    .await;
    let mut ws = service.workspace().await;
    assert_eq!(ws.usage().await.unwrap(), usage(0, 0, Some(2)));

    let counter = format!("{base}/counter.html");
    let a = ws.open_tab(Some(&counter)).await.unwrap();
    let add = ref_of(
        &ws.snapshot(&a).await.unwrap().content.text,
        r#"button "Add one""#,
    );
    ws.click(&a, &add).await.unwrap();
    let b = ws
        .open_tab(Some(&format!("{base}/other.html")))
        .await
        .unwrap();
    // `a` is used after `b`, so `b` is the least recently used.
    ws.snapshot(&a).await.unwrap();
    assert_eq!(ws.usage().await.unwrap(), usage(2, 0, Some(2)));

    let c = ws.open_tab(None).await.unwrap();
    assert_eq!(ws.usage().await.unwrap(), usage(2, 1, Some(2)));
    let kept = ws.snapshot(&a).await.unwrap().content.text;
    assert!(
        kept.contains(r#"heading "Count: 1""#),
        "a kept its page: {kept}"
    );
    assert_eq!(ws.take_notice(), None);

    // Loading `b` again counts against the budget too: it unloads `c`,
    // now the least recently used, and the client hears about `b`.
    ws.snapshot(&b).await.unwrap();
    assert_eq!(
        ws.take_notice(),
        Some(Notice::Reloaded {
            tab: b.0.clone(),
            url: format!("{base}/other.html")
        })
    );
    assert_eq!(ws.usage().await.unwrap(), usage(2, 1, Some(2)));
    let tabs = ws.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 3, "unloaded tabs stay listed");
    ws.snapshot(&c).await.unwrap();
    assert!(
        matches!(ws.take_notice(), Some(Notice::Reloaded { tab, .. }) if tab == c.0),
        "c had been unloaded"
    );
}

/// #12: the owner's `stats` reads the browser's processes and each tab's
/// heap without loading, waking or using a tab; `usage` stays as it was.
#[tokio::test]
async fn stats_report_processes_and_a_heavy_tabs_heap() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--max-loaded-tabs", "2", "--unload-idle-after", "off"])
            .args(["--freeze-after", "1s"]);
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let asleep = owner.browser().stats().await.unwrap();
    assert_eq!(asleep.browser, None, "stats start no browser");
    assert_eq!(
        asleep
            .measured_processes()
            .map(|p| p.pid)
            .collect::<Vec<_>>(),
        [service.child.id()]
    );

    let mut ws = service.workspace().await;
    let unloaded = ws.open_tab(None).await.unwrap();
    let tab = ws
        .open_tab(Some(&format!("{base}/other.html")))
        .await
        .unwrap();
    ws.open_tab(None).await.unwrap();
    let heap = |stats: &clast_browser_sdk::Stats, tab: &Tab| {
        let tabs = stats.sessions[0].tabs.as_ref().unwrap();
        tabs.iter().find(|t| t.tab == tab.0).unwrap().clone()
    };
    let light = owner.browser().stats().await.unwrap();
    let processes = light.browser.as_ref().unwrap().processes.clone().unwrap();
    let measured: std::collections::HashSet<_> =
        light.measured_processes().map(|p| p.pid).collect();
    assert_eq!(measured.len(), processes.len() + 1);
    assert!(measured.contains(&service.child.id()));
    assert!(
        !measured.contains(&std::process::id()),
        "the caller is outside the browser"
    );
    assert!(
        heap(&light, &unloaded)
            .process_cost_unavailable
            .unwrap()
            .contains("Unloaded")
    );
    assert!(
        heap(&light, &tab)
            .process_cost_unavailable
            .unwrap()
            .contains("share")
    );
    assert!(
        processes.iter().any(|p| p.kind == "browser"),
        "{processes:?}"
    );
    assert!(
        processes.iter().any(|p| p.kind == "renderer"),
        "{processes:?}"
    );
    assert!(processes.iter().all(|p| p.cpu_percent.is_some()));
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(processes.iter().all(|p| p.memory_bytes.unwrap() > 0));
    }
    assert!(!heap(&light, &unloaded).loaded, "the budget unloaded it");
    assert_eq!(heap(&light, &unloaded).js_heap_used_bytes, None);
    let before = heap(&light, &tab).js_heap_used_bytes.unwrap();

    ws.navigate(&tab, &format!("{base}/heavy.html"))
        .await
        .unwrap();
    // Past the freeze: a frozen tab still answers, and stays unloaded.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let heavy = tokio::time::timeout(Duration::from_secs(20), owner.browser().stats())
        .await
        .expect("a frozen tab does not stall stats")
        .unwrap();
    let after = heap(&heavy, &tab).js_heap_used_bytes.unwrap();
    assert!(after > before + (32 << 20), "{before} -> {after}");
    let session = &heavy.sessions[0];
    let summed = session.tabs.as_ref().unwrap();
    let summed: u64 = summed.iter().filter_map(|t| t.js_heap_used_bytes).sum();
    assert_eq!(session.js_heap_used_bytes, Some(summed));
    assert_eq!(ws.usage().await.unwrap(), usage(2, 1, Some(2)));
    ws.close_tab(&tab).await.unwrap();
    let closed = owner.browser().stats().await.unwrap();
    assert!(
        !closed.sessions[0]
            .tabs
            .as_ref()
            .unwrap()
            .iter()
            .any(|t| t.tab == tab.0)
    );
}

#[tokio::test]
async fn a_tab_past_the_budget_is_refused_while_every_loaded_one_is_in_use() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        // The default 30 s call deadline: a shorter one also bounds a cold
        // browser's first navigation, which a loaded Windows runner once took
        // more than 10 s to answer (#592).
        cmd.args(["--max-loaded-tabs", "1"]);
    })
    .await;
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut busy = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut other = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = busy
        .open_tab(Some(&format!("{base}/hang.html")))
        .await
        .unwrap();
    let hang = ref_of(
        &busy.snapshot(&tab).await.unwrap().content.text,
        r#"button "Hang""#,
    );
    busy.click(&tab, &hang).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // This click cannot be answered while the page loops: the tab stays in
    // use until the call times out.
    let stuck = tokio::spawn(async move { busy.click(&tab, &hang).await });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let err = other.open_tab(None).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::OverBudget), "{err}");
    assert_eq!(other.usage().await.unwrap(), usage(1, 0, Some(1)));

    let err = stuck.await.unwrap().unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Timeout), "{err}");
    // Idle now: the next tab takes its place.
    let fresh = other.open_tab(None).await.unwrap();
    assert_eq!(other.usage().await.unwrap(), usage(1, 1, Some(1)));
    assert_eq!(other.tab_info(&fresh).await.unwrap().url, "about:blank");
}

#[tokio::test]
async fn without_a_budget_usage_reports_no_cap() {
    let service = Service::start().await;
    let mut ws = service.workspace().await;
    ws.open_tab(None).await.unwrap();
    assert_eq!(ws.usage().await.unwrap(), usage(1, 0, None));
}

#[tokio::test]
async fn a_crash_reaches_its_session_once_and_the_next_call_runs_in_a_new_browser() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut a, mut b) = (service.workspace().await, service.workspace().await);
    let url = format!("{base}/counter.html");
    let tab_a = a.open_tab(Some(&url)).await.unwrap();
    let [old] = service.browsers()[..] else {
        panic!("one browser: {:?}", service.browsers())
    };
    let tab_b = b.open_tab(Some(&url)).await.unwrap();
    let [b_browser] = (service.browsers().into_iter())
        .filter(|pid| *pid != old)
        .collect::<Vec<_>>()[..]
    else {
        panic!("a browser of B's own: {:?}", service.browsers())
    };

    processes::kill(old);
    // A hears of the crash once; that call does not run.
    let err = a.snapshot(&tab_a).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BrowserCrashed), "{err}");
    // #48: B's browser is its own, and runs on.
    b.snapshot(&tab_b).await.unwrap();
    assert_eq!(b.take_notice(), None);

    // A's next call runs in a new browser. Its old tabs are gone, and new
    // ids never alias them.
    assert!(a.list_tabs().await.unwrap().is_empty());
    let err = a.snapshot(&tab_a).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::TabClosed), "{err}");
    assert_eq!(a.last_close_reason(), Some(CloseReason::BrowserExit));
    let fresh = a.open_tab(Some(&url)).await.unwrap();
    assert_ne!(fresh, tab_a);
    let text = a.snapshot(&fresh).await.unwrap().content.text;
    assert!(text.contains(r#"heading "Count: 0""#), "{text}");
    assert_eq!(a.take_notice(), None);
    let mut now = service.browsers();
    now.sort();
    assert!(
        now.len() == 2 && now.contains(&b_browser) && !now.contains(&old),
        "{now:?}"
    );
}

/// The owner reading a crashed session's tabs starts no browser and leaves
/// the crash for the session's agent to hear.
#[tokio::test]
async fn listing_a_crashed_sessions_tabs_leaves_the_crash_to_its_agent() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let [old] = service.browsers()[..] else {
        panic!("one browser: {:?}", service.browsers())
    };
    let session = owner.browser().list_sessions().await.unwrap().remove(0);

    processes::kill(old);
    let _ = owner.browser().session_tabs(&session.id).await;
    let _ = owner.browser().session_tabs(&session.id).await;
    // The killed one may not be reaped yet; no other may start.
    let now = service.browsers();
    assert!(now.iter().all(|pid| *pid == old), "{old} then {now:?}");
    let err = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BrowserCrashed), "{err}");
}

/// #12: a renderer stuck in a script leaves only its own tab's heap
/// unknown, within the read deadline, not the 30 s CDP timeout.
#[tokio::test]
async fn stats_do_not_wait_on_a_hung_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut ws = service.workspace().await;
    let hung = ws
        .open_tab(Some(&format!("{base}/hang.html")))
        .await
        .unwrap();
    let hang = ref_of(
        &ws.snapshot(&hung).await.unwrap().content.text,
        r#"button "Hang""#,
    );
    ws.click(&hung, &hang).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    let stats = owner.browser().stats().await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    let session = &stats.sessions[0];
    let tab = &session.tabs.as_ref().unwrap()[0];
    assert!(tab.loaded);
    assert_eq!(tab.js_heap_used_bytes, None, "{tab:?}");
    assert_eq!(session.js_heap_used_bytes, None, "unknown, not understated");
}

#[tokio::test]
async fn a_call_in_flight_when_the_browser_dies_is_its_crash_report() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let (_other, mut others) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/hang.html")))
        .await
        .unwrap();
    let hang = ref_of(
        &ws.snapshot(&tab).await.unwrap().content.text,
        r#"button "Hang""#,
    );
    // The page's main thread loops 200 ms later; the next click waits on it.
    ws.click(&tab, &hang).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let [pid] = service.browsers()[..] else {
        panic!("one browser")
    };
    let killer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        processes::kill(pid);
    });
    let err = ws.click(&tab, &hang).await.unwrap_err();
    killer.await.unwrap();
    assert_eq!(err.code(), Some(ErrorCode::BrowserCrashed), "{err}");
    // Every stream hears of it now, without another call (Codex review on
    // #673).
    let exited = |e: &Event| *e == Event::BrowserExited { crashed: true };
    events_until(&mut events, exited).await;
    events_until(&mut others, exited).await;
    // Heard once already: the next call runs, and nobody hears it again.
    let new = ws.open_tab(None).await.unwrap();
    let seen = events_until(
        &mut events,
        |e| matches!(e, Event::TabOpened { tab, .. } if *tab == new.0),
    )
    .await;
    assert!(!seen.iter().any(exited), "{seen:#?}");
}

/// #939: an idle tab unloads, the browser sleeps `engine_sleep_after` after
/// that, and the tab is still there under its id: its next call starts a new
/// browser and reloads it, with the notice an unloaded tab gets.
#[tokio::test]
async fn the_browser_sleeps_once_no_tab_is_loaded_and_keeps_its_tabs() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]);
    })
    .await;
    let (mut ws, mut events) = service.subscribed().await;
    let url = format!("{base}/counter.html");
    let opened = clast_browser_sdk::new_action_id();
    ws.set_action(&opened);
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let since = |point| NetworkFilter {
        since: Some(point),
        ..Default::default()
    };
    let log = ws.inspect().network(&tab, since(&opened)).await.unwrap();
    assert!(log.requests.iter().any(|r| r.url == url), "{log:?}");
    let cursor = log.cursor.unwrap();
    // A tab closed before the sleep keeps its id retired after it.
    let closed = ws.open_tab(None).await.unwrap();
    ws.close_tab(&closed).await.unwrap();
    assert_eq!(service.browsers().len(), 1);

    // Polling usage keeps no page loaded, so it does not keep it awake.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browser never slept");
        ws.usage().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Still listed, as it was, without starting a browser for the page.
    let tabs = ws.usage().await.unwrap();
    assert_eq!((tabs.loaded_tabs, tabs.unloaded_tabs), (0, 1));
    let tabs = ws.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!((&tabs[0].tab, tabs[0].url.as_str()), (&tab, url.as_str()));
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let session = owner.browser().list_sessions().await.unwrap().remove(0);
    let tabs = owner.browser().session_tabs(&session.id).await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!((&tabs[0].tab, tabs[0].url.as_str()), (&tab, url.as_str()));
    assert_eq!(tabs[0].title.text, "Counter");
    assert!(service.browsers().is_empty());
    assert_eq!(ws.take_notice(), None, "a sleep is no restart");
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(snap.contains(r#"heading "Count: 0""#), "{snap}");
    assert_eq!(
        ws.take_notice(),
        Some(Notice::Reloaded {
            tab: tab.0.clone(),
            url: url.clone()
        })
    );
    assert_eq!(service.browsers().len(), 1);
    // Its record of requests started over, so no earlier point is in it.
    for point in [&opened, &cursor] {
        let refused = ws.inspect().network(&tab, since(point)).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::UnknownCursor), "{refused}");
    }

    // A tab opened after the sleep never takes the adopted one's id, and
    // the stream never heard the tab end.
    let next = ws.open_tab(None).await.unwrap();
    assert!(next != tab && next != closed, "{next:?} reuses an id");
    let seen = events_until(
        &mut events,
        |e| matches!(e, Event::TabOpened { tab, .. } if *tab == next.0),
    )
    .await;
    assert!(
        !seen.iter().any(|e| matches!(e, Event::BrowserExited { .. })
            || matches!(e, Event::TabClosed { tab: t, .. } if *t == tab.0)),
        "{seen:#?}"
    );
}

/// #25: two sessions signed in to the same site as different accounts are
/// still signed in as before once their browsers slept and woke: each keeps
/// its own session cookie and localStorage, and only its own. Each session
/// has a browser of its own (#48).
#[tokio::test]
async fn sessions_keep_their_own_logins_across_a_browser_sleep() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]);
    })
    .await;
    let mut alice = service.workspace().await;
    let mut bob = service.workspace().await;
    // Each session's browser is counted as soon as its page loads: the other
    // one may sleep after 1 s while a loaded runner opens this page (#334).
    let mut first = Vec::new();
    for (ws, user) in [(&mut alice, "alice"), (&mut bob, "bob")] {
        let tab = ws
            .open_tab(Some(&format!("{base}/storage.html?set={user}")))
            .await
            .unwrap();
        let page = ws.snapshot(&tab).await.unwrap().content.text;
        let signed_in = format!("cookies: [probe={user}] storage: [{user}]");
        assert!(page.contains(&signed_in), "{page}");
        first.push(new_browser(&service, &first));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browsers never slept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A page that sets nothing reads each session's own account back, each
    // in a new browser of its own.
    let mut seen = first.clone();
    for (ws, user) in [(&mut alice, "alice"), (&mut bob, "bob")] {
        let tab = ws
            .open_tab(Some(&format!("{base}/storage.html")))
            .await
            .unwrap();
        let page = ws.snapshot(&tab).await.unwrap().content.text;
        let signed_in = format!("cookies: [probe={user}] storage: [{user}]");
        assert!(page.contains(&signed_in), "{page}");
        seen.push(new_browser(&service, &seen));
    }
}

/// The one browser running now that is not in `known`: the browser of the
/// session whose page just loaded. A browser in `known` may have slept since.
fn new_browser(service: &Service, known: &[u32]) -> u32 {
    let running = service.browsers();
    let new: Vec<u32> = running
        .iter()
        .copied()
        .filter(|pid| !known.contains(pid))
        .collect();
    assert_eq!(
        new.len(),
        1,
        "one browser per session: {running:?}, known {known:?}"
    );
    new[0]
}

/// A workspace that stays asleep while another wakes a browser keeps its
/// tabs when that browser crashes, and a ref issued before its sleep stays
/// stale after it wakes (Codex review on #979).
#[tokio::test]
async fn a_sleeping_workspace_survives_another_ones_crash_with_stale_refs() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]);
    })
    .await;
    let (mut a, mut a_events) = service.subscribed().await;
    let mut b = service.workspace().await;
    let url = format!("{base}/counter.html");
    let tab_a = a.open_tab(Some(&url)).await.unwrap();
    let before = a.snapshot(&tab_a).await.unwrap().content.text;
    let button = ref_of(&before, r#"button "Add one""#);
    let tab_b = b.open_tab(Some(&url)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !service.browsers().is_empty() {
        assert!(Instant::now() < deadline, "the idle browser never slept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // B wakes a browser of its own, which crashes.
    b.snapshot(&tab_b).await.unwrap();
    let pids = service.browsers();
    assert_eq!(pids.len(), 1);
    processes::kill(pids[0]);
    assert!(b.snapshot(&tab_b).await.is_err(), "B hears of its crash");

    // A never joined that browser: its tab is still there.
    let tabs = a.list_tabs().await.unwrap();
    assert_eq!((tabs.len(), &tabs[0].tab), (1, &tab_a));
    let after = a.snapshot(&tab_a).await.unwrap().content.text;
    assert!(matches!(a.take_notice(), Some(Notice::Reloaded { .. })));
    let err = a.click(&tab_a, &button).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
    assert_ne!(ref_of(&after, r#"button "Add one""#), button);

    let next = a.open_tab(None).await.unwrap();
    let seen = events_until(
        &mut a_events,
        |e| matches!(e, Event::TabOpened { tab, .. } if *tab == next.0),
    )
    .await;
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::BrowserExited { .. })),
        "{seen:#?}"
    );
}

/// #939: a tab that got input is never unloaded by the timer, so it keeps
/// the browser awake.
#[tokio::test]
async fn a_touched_tab_keeps_the_browser_awake() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    ws.click(&tab, &ref_of(&page, r#"button "Add one""#))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(service.browsers().len(), 1);
    assert_eq!(ws.usage().await.unwrap().loaded_tabs, 1);
}

/// #939: `off` turns each timer off: without the unload timer no tab is
/// ever unloaded, and without the sleep timer the browser stays with its
/// tabs unloaded.
#[tokio::test]
async fn each_idle_timer_can_be_turned_off() {
    let base = fixtures().await;
    let url = format!("{base}/counter.html");
    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "off", "--engine-sleep-after", "1s"]);
    })
    .await;
    let mut ws = service.workspace().await;
    ws.open_tab(Some(&url)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(service.browsers().len(), 1);
    assert_eq!(ws.usage().await.unwrap().loaded_tabs, 1);
    drop(service);

    let service = Service::launch(|cmd| {
        cmd.args(["--unload-idle-after", "1s", "--engine-sleep-after", "off"]);
    })
    .await;
    let mut ws = service.workspace().await;
    ws.open_tab(Some(&url)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while ws.usage().await.unwrap().unloaded_tabs != 1 {
        assert!(Instant::now() < deadline, "the tab never unloaded");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(service.browsers().len(), 1);
}

/// #906: a session whose agent left settles, unloading its tabs, and keeps
/// the browser past its idle timers. Revived, its tab is at its last URL and
/// its cookie and localStorage value are still there. (A browser that slept
/// loses them until #942.)
#[tokio::test]
async fn a_settled_session_outlives_the_idle_timers_and_revives_signed_in() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args([
            "--engine-sleep-after",
            "off",
            "--session-settle-after",
            "500ms",
        ]);
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let id = grant.workspace.clone();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let url = format!("{base}/storage.html?set=kept");
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let kept = "cookies: [probe=kept] storage: [kept]";
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains(kept), "{page}");
    drop(agent);

    // The person's app is no agent: its calls neither revive nor count.
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let sessions = owner.browser().list_sessions().await.unwrap();
        let state = sessions.iter().find(|s| s.id == id).unwrap().state;
        if state == SessionState::Settled && host.usage().await.unwrap().unloaded_tabs == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "never settled: {state:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(service.browsers().len(), 1, "the settled session keeps it");

    owner.browser().revive_session(&id).await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let sessions = owner.browser().list_sessions().await.unwrap();
    let state = sessions.iter().find(|s| s.id == id).unwrap().state;
    assert_eq!(state, SessionState::Active);
    let tabs = agent.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!((&tabs[0].tab, tabs[0].url.as_str()), (&tab, url.as_str()));
    // A page that sets nothing reads both back.
    let fresh = agent
        .open_tab(Some(&format!("{base}/storage.html")))
        .await
        .unwrap();
    let page = agent.snapshot(&fresh).await.unwrap().content.text;
    assert!(page.contains(kept), "{page}");
    // The old tab loads its last URL again on its next use.
    agent.snapshot(&tab).await.unwrap();
    assert_eq!(agent.usage().await.unwrap().loaded_tabs, 2);
}

/// Settling unloads only tabs no call used for `settle_after`: a tab used
/// since, as by an agent that revived the session, stays loaded (codex
/// review on 3f82443a).
#[tokio::test]
async fn settling_leaves_a_recently_used_tab_loaded() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--session-settle-after", "2s"]);
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let url = format!("{base}/counter.html");
    agent.open_tab(Some(&url)).await.unwrap();
    let used = agent.open_tab(Some(&url)).await.unwrap();
    drop(agent);

    // The person's app keeps one tab in use; it is no agent.
    let mut host = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        host.snapshot(&used).await.unwrap();
        assert_eq!(host.take_notice(), None, "the used tab was unloaded");
        let sessions = owner.browser().list_sessions().await.unwrap();
        let state = sessions
            .iter()
            .find(|s| s.id == grant.workspace)
            .unwrap()
            .state;
        if state == SessionState::Settled && host.usage().await.unwrap().unloaded_tabs == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "never settled: {state:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let usage = host.usage().await.unwrap();
    assert_eq!((usage.loaded_tabs, usage.unloaded_tabs), (1, 1));
}

/// An open session keeps the idle browser, but not a crashed one: with no
/// call after the crash, the idle pass still tells the stream (codex
/// review on 7a1de0b1).
#[tokio::test]
async fn a_crash_with_no_call_after_it_is_still_announced() {
    let service = Service::launch(|cmd| {
        cmd.args(["--engine-sleep-after", "1s"]);
    })
    .await;
    let (mut ws, mut events) = service.subscribed().await;
    ws.open_tab(None).await.unwrap();
    let [pid] = service.browsers()[..] else {
        panic!("one browser")
    };
    processes::kill(pid);
    events_until(&mut events, |e| {
        *e == Event::BrowserExited { crashed: true }
    })
    .await;
}

/// #614: five steps in one call against a real page: type and click by
/// selector, wait for a delayed element, assert the text it shows.
#[tokio::test]
async fn a_workflow_types_clicks_waits_and_asserts_in_one_call() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();
    let url = format!("{base}/workflow.html");
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "navigate", "url": url },
        { "step": "type", "selector": "#who", "text": "Ada" },
        { "step": "click", "selector": "#save" },
        { "step": "wait", "visible": { "selector": "#done" }, "timeout_ms": 5000 },
        { "step": "assert", "text": "Saved Ada" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.passed, 5);
    assert_eq!(report.url.as_deref(), Some(url.as_str()));
    assert_eq!(report.title.unwrap().text, "Workflow");
    let kinds: Vec<_> = report.evidence.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [EvidenceKind::Snapshot, EvidenceKind::Screenshot]);
    match ws
        .automation()
        .evidence(&report.evidence[0].handle)
        .await
        .unwrap()
    {
        Evidence::Snapshot(snap) => assert!(snap.content.text.contains("Saved Ada")),
        other => panic!("{other:?}"),
    }
    match ws
        .automation()
        .evidence(&report.evidence[1].handle)
        .await
        .unwrap()
    {
        Evidence::Screenshot(shot) => assert!(shot.png.starts_with(b"\x89PNG"), "not a PNG"),
        other => panic!("{other:?}"),
    }

    // A failing assertion stops the workflow: the click after it never runs.
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "navigate", "url": url },
        { "step": "assert", "visible": { "selector": "#done" } },
        { "step": "click", "selector": "#save" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.passed, 1);
    let failed = report.failed.unwrap();
    assert_eq!(
        (failed.step, failed.error.code),
        (2, ErrorCode::AssertionFailed)
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(!snap.contains("Saved"), "the click ran: {snap}");

    // A wait can span the navigation a click starts: checks that race the
    // new document count as "not yet".
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "click", "selector": "a" },
        { "step": "wait", "visible": { "selector": "#h" } },
        { "step": "assert", "text": "Count: 0" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.url, Some(format!("{base}/counter.html")));

    // A selector that matches nothing fails its step; a broken one is a bad
    // request, not a missing element.
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "click", "selector": "#missing" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::NoMatch);
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "assert", "visible": { "selector": "p[" } },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::BadRequest);

    // A step that acts on one element refuses a selector several elements
    // match, before any input; a condition checks the first match.
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "assert", "visible": { "selector": "h1, button" } },
        { "step": "click", "selector": "h1, button" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    let failed = report.failed.unwrap();
    assert_eq!(
        (failed.step, failed.error.code),
        (2, ErrorCode::AmbiguousMatch)
    );
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "click", "selector": "button" },
        { "step": "assert", "text": "Count: 1" },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
}

// #658: event subscription

/// Events from `events` until one matches `last`, which is included.
async fn events_until(events: &mut Subscription, last: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), events.next())
            .await
            .unwrap_or_else(|_| panic!("no matching event in time; saw {seen:#?}"))
            .unwrap()
            .expect("the stream is open");
        let done = last(&event);
        seen.push(event);
        if done {
            return seen;
        }
    }
}

/// Adds the events that still come until a second passes without one.
async fn settle(events: &mut Subscription, seen: &mut Vec<Event>) {
    while let Ok(event) = tokio::time::timeout(Duration::from_secs(1), events.next()).await {
        seen.push(event.unwrap().expect("the stream is open"));
    }
}

/// Position of the first event that matches, failing with all of them.
fn position(events: &[Event], matches: impl Fn(&Event) -> bool) -> usize {
    events
        .iter()
        .position(matches)
        .unwrap_or_else(|| panic!("missing event in {events:#?}"))
}

#[tokio::test]
async fn a_subscriber_sees_navigation_title_and_load_events_in_order() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let (mut other, mut others) = service.subscribed().await;

    let url = format!("{base}/events.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let t = tab.0.clone();
    let complete =
        |e: &Event| matches!(e, Event::LoadState { tab, state: LoadState::Complete } if *tab == t);
    let mut seen = events_until(&mut events, |e| complete(e)).await;
    // The blank page a tab starts on loads first; take the fixture's load.
    let committed = |u: &str| {
        let (t, u) = (t.clone(), u.to_owned());
        move |e: &Event| matches!(e, Event::NavigationCommitted { tab, url } if *tab == t && *url == u)
    };
    if !seen.iter().any(committed(&url)) {
        seen.extend(events_until(&mut events, |e| complete(e)).await);
    }
    let opened = position(
        &seen,
        |e| matches!(e, Event::TabOpened { tab, .. } if *tab == t),
    );
    assert_eq!(opened, 0, "a tab's first event is its opening: {seen:#?}");
    let started = position(
        &seen,
        |e| matches!(e, Event::NavigationStarted { tab, url: u } if *tab == t && *u == url),
    );
    // The blank page before it has load states of its own.
    let commit = position(&seen, committed(&url));
    let interactive = commit
        + position(
            &seen[commit..],
            |e| matches!(e, Event::LoadState { tab, state: LoadState::Interactive } if *tab == t),
        );
    let done = seen.len() - 1;
    assert!(
        opened < started && started < commit && commit < interactive && interactive < done,
        "{seen:#?}"
    );
    let titled = |want: &'static str| {
        let t = t.clone();
        move |e: &Event| matches!(e, Event::TitleChanged { tab, title, .. } if *tab == t && title.text == want)
    };
    if !seen.iter().any(titled("Events")) {
        events_until(&mut events, titled("Events")).await;
    }

    // A script renames the page and moves within it: no new document.
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    ws.click(&tab, &ref_of(&snap, "Rename")).await.unwrap();
    let moved = format!("{url}#moved");
    let seen = events_until(
        &mut events,
        |e| matches!(e, Event::UrlChanged { tab, url } if *tab == t && *url == moved),
    )
    .await;
    if !seen.iter().any(titled("Renamed")) {
        events_until(&mut events, titled("Renamed")).await;
    }
    for e in &seen {
        assert!(
            !matches!(
                e,
                Event::NavigationCommitted { .. } | Event::LoadState { .. }
            ),
            "a move within the document is no load: {seen:#?}"
        );
        if let Event::TitleChanged { title, .. } = e {
            assert_eq!(title.origin, base, "titles are page text");
        }
    }

    let next = format!("{base}/other.html");
    ws.navigate(&tab, &next).await.unwrap();
    let seen = events_until(&mut events, |e| complete(e)).await;
    position(&seen, committed(&next));

    // A response with no content commits nothing: the navigation fails on
    // the stream too, instead of leaving the tab loading.
    let empty = format!("{base}/no-content");
    let _ = ws.navigate(&tab, &empty).await;
    let seen = events_until(
        &mut events,
        |e| matches!(e, Event::NavigationFailed { tab, url } if *tab == t && *url == empty),
    )
    .await;
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::NavigationCommitted { .. } | Event::LoadState { .. }
        )),
        "{seen:#?}"
    );

    // Back to the first document, fresh or from the back-forward cache:
    // the stream's latest title is the page's own again (Codex review on
    // #673).
    ws.back(&tab).await.unwrap();
    let shown = ws.tab_info(&tab).await.unwrap().title.text;
    let title_now = |e: &Event| matches!(e, Event::TitleChanged { tab, title, .. } if *tab == t && title.text == shown);
    events_until(&mut events, title_now).await;
    ws.close_tab(&tab).await.unwrap();
    events_until(&mut events, |e| *e == Event::TabClosed { tab: t.clone() }).await;

    // The other workspace's stream stayed silent, and works for its own.
    let quiet = tokio::time::timeout(Duration::from_millis(500), others.next()).await;
    assert!(
        quiet.is_err(),
        "another workspace's events leaked: {quiet:?}"
    );
    let mine = other.open_tab(None).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(30), others.next())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&first, Some(Event::TabOpened { tab, .. }) if *tab == mine.0),
        "{first:?}"
    );
}

/// A tab announced as opened can be listed and closed while its first page
/// still loads (Codex critic on #673).
#[tokio::test]
async fn an_opened_tab_is_usable_while_its_first_page_loads() {
    let (service, hang) = (Service::start().await, never_answers().await);
    let token = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap()
        .token;
    let connect = || Client::connect(&service.socket, &token);
    let mut events = connect().await.unwrap().subscribe().await.unwrap();
    let mut opener = connect().await.unwrap();
    let opening = tokio::spawn(async move { opener.open_tab(Some(&hang)).await });

    let seen = events_until(&mut events, |e| matches!(e, Event::TabOpened { .. })).await;
    let Some(Event::TabOpened { tab, .. }) = seen.last().cloned() else {
        unreachable!()
    };
    let mut ws = connect().await.unwrap();
    let listed = ws.list_tabs().await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].tab.0, tab);
    ws.close_tab(&Tab(tab.clone())).await.unwrap();
    events_until(&mut events, |e| *e == Event::TabClosed { tab: tab.clone() }).await;
    let opened = tokio::time::timeout(Duration::from_secs(40), opening)
        .await
        .expect("the open ends")
        .unwrap();
    assert!(opened.is_err(), "{:?}", opened.map(|t| t.0));
}

/// Serves one page: the first request at once, every later one only once
/// `release` is notified. `held` hears of each held request.
async fn page_held_on_revisit(
    release: std::sync::Arc<tokio::sync::Notify>,
    held: tokio::sync::mpsc::UnboundedSender<()>,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/held", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let visits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        while let Ok((mut stream, _)) = listener.accept().await {
            let (release, held, visits) = (release.clone(), held.clone(), visits.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let page = buf[..n].starts_with(b"GET /held ");
                let order = std::sync::atomic::Ordering::SeqCst;
                if page && visits.fetch_add(1, order) > 0 {
                    let _ = held.send(());
                    release.notified().await;
                }
                let body = "<!doctype html><title>Held</title><p>held</p>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    url
}

/// A tab closed while it is being loaded again sends nothing after its
/// `tab_closed` (Codex review on #673).
#[tokio::test]
async fn a_tab_closed_during_its_reload_stays_quiet() {
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let (held_tx, mut held) = tokio::sync::mpsc::unbounded_channel();
    let url = page_held_on_revisit(release.clone(), held_tx).await;
    let service = Service::launch(|cmd| {
        cmd.args(["--max-loaded-tabs", "1", "--unload-idle-after", "off"]);
    })
    .await;
    let token = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap()
        .token;
    let connect = || Client::connect(&service.socket, &token);
    let mut events = connect().await.unwrap().subscribe().await.unwrap();
    let mut ws = connect().await.unwrap();
    let a = ws.open_tab(Some(&url)).await.unwrap();
    ws.open_tab(None).await.unwrap(); // unloads `a`

    // Loading `a` again blocks on the held response; close it meanwhile.
    let mut reloader = connect().await.unwrap();
    let tab = a.clone();
    let reload = tokio::spawn(async move { reloader.snapshot(&tab).await });
    tokio::time::timeout(Duration::from_secs(30), held.recv())
        .await
        .expect("the reload reached the server");
    ws.close_tab(&a).await.unwrap();
    events_until(&mut events, |e| *e == Event::TabClosed { tab: a.0.clone() }).await;
    release.notify_waiters();
    let reloaded = tokio::time::timeout(Duration::from_secs(30), reload)
        .await
        .unwrap()
        .unwrap();
    assert!(reloaded.is_err(), "the closed tab did not come back");

    // Whatever else comes in the next seconds never names `a`.
    let mut after = Vec::new();
    while let Ok(event) = tokio::time::timeout(Duration::from_secs(2), events.next()).await {
        after.push(event.unwrap().expect("the stream is open"));
    }
    let names_a = |e: &Event| {
        matches!(
            e,
            Event::TabOpened { tab, .. } | Event::TabClosed { tab }
                | Event::NavigationStarted { tab, .. } | Event::NavigationCommitted { tab, .. }
                | Event::NavigationFailed { tab, .. } | Event::UrlChanged { tab, .. }
                | Event::TitleChanged { tab, .. } | Event::LoadState { tab, .. }
                if *tab == a.0
        )
    };
    assert!(
        !after.iter().any(names_a),
        "events after the close: {after:#?}"
    );
}

// #664: a note whose element is gone at the new revision says so.
#[tokio::test]
async fn an_answer_flags_an_element_that_is_gone() {
    use clast_browser_sdk::{NoteImage, NoteStatus};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let page = format!("{base}/picked-div.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let link = ref_of(&snap.content.text, r#"link "Project settings""#);
    let note = ws
        .notes()
        .create_note(&tab, &link, snap.revision, "rename this", false)
        .await
        .unwrap();
    let request = ws.notes().send_notes().await.unwrap()[0]
        .request_revision
        .unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();

    // #950: on another page the note is not missing; it is elsewhere.
    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();
    let err = ws
        .notes()
        .answer_note_at(&note.note, request, "here?")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::WrongPage), "{err}");
    assert!(err.to_string().contains(&page), "{err}");
    ws.back(&tab).await.unwrap();
    let answered = ws
        .notes()
        .answer_note_at(&note.note, request, "back")
        .await
        .unwrap();
    assert!(!answered.answer.unwrap().element_missing);

    let snap = ws.snapshot(&tab).await.unwrap();
    ws.click(&tab, &ref_of(&snap.content.text, r#"button "Remove it""#))
        .await
        .unwrap();
    let reopened = ws.notes().reopen_note(&note.note).await.unwrap();
    let stale = ws
        .notes()
        .answer_note_at(&note.note, request, "removed it")
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::NoteState));
    let request = reopened.request_revision.unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();
    let answered = ws
        .notes()
        .answer_note_at(&note.note, request, "removed it")
        .await
        .unwrap();
    let answer = answered.answer.expect("answered");
    assert!(answer.element_missing, "{answer:?}");
    assert!(answer.url.ends_with("/picked-div.html"), "{answer:?}");
    let shot = ws
        .notes()
        .note_image(&note.note, NoteImage::Answer)
        .await
        .unwrap();
    assert_eq!(shot.revision, answer.revision);
    let (w, h, _) = decode(&shot.png);
    assert!(w > 0 && h > 0, "the viewport instead");

    // Reopening keeps the answer, so the flag is not lost.
    let reopened = ws.notes().reopen_note(&note.note).await.unwrap();
    assert_eq!(reopened.status, NoteStatus::Open);
    assert!(reopened.answer.is_some_and(|a| a.element_missing));
}

/// #501: a call that waits behind another one in the tab when the person
/// takes it does not reach the page once its turn comes.
#[tokio::test]
async fn a_change_queued_in_chromium_is_refused_after_a_takeover() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let connect = |token| Client::connect(&service.socket, token);
    let mut person = connect(&grant.host_token).await.unwrap();
    let mut first = connect(&grant.token).await.unwrap();
    let tab = first
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();

    let (hang, loading) = (never_answers().await, tab.clone());
    let load = tokio::spawn(async move { first.navigate(&loading, &hang).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut second = connect(&grant.token).await.unwrap();
    let mut third = connect(&grant.token).await.unwrap();
    let (to, url) = (tab.clone(), format!("{base}/other.html"));
    let again = tab.clone();
    let queued = [
        tokio::spawn(async move { second.navigate(&to, &url).await }),
        tokio::spawn(async move { third.reload(&again).await }),
    ];
    tokio::time::sleep(Duration::from_millis(500)).await;

    let started = Instant::now();
    person.browser().take_over(&tab).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "waited for it");
    assert!(!load.is_finished() && !queued.iter().any(|call| call.is_finished()));
    person.stop(&tab).await.unwrap();
    load.await
        .unwrap()
        .expect_err("the person stopped the load");
    for call in queued {
        let refused = call.await.unwrap().expect_err("it ran under the person");
        assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));
    }
    let shown = person.tab_info(&tab).await.unwrap();
    assert_eq!(shown.url, format!("{base}/counter.html"));
}

/// The death of a leased tab takes precedence over the lease.
#[tokio::test]
async fn a_leased_tab_that_closes_itself_frees_its_lease() {
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut person = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = person
        .open_tab(Some(&format!("{base}/selfclose.html")))
        .await
        .unwrap();
    person.browser().take_over(&tab).await.unwrap();
    let snapshot = person.snapshot(&tab).await.unwrap().content.text;
    person
        .click(&tab, &ref_of(&snapshot, r#"button "Close me""#))
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let err = agent.navigate(&tab, &format!("{base}/other.html")).await;
        match err.expect_err("the tab closed itself").code() {
            Some(ErrorCode::TabClosed) => {
                assert_eq!(agent.last_close_reason(), Some(CloseReason::Page));
                break;
            }
            code => {
                assert_eq!(code, Some(ErrorCode::UnderHumanControl));
                assert!(Instant::now() < deadline, "the lease outlived its tab");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

// #815: scoped snapshots

#[tokio::test]
async fn a_scoped_snapshot_returns_part_of_the_page_and_counts_the_rest() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/scoped.html")))
        .await
        .unwrap();
    let full = ws.snapshot(&tab).await.unwrap();
    assert_eq!(full.omitted, 0);
    let total = full.content.text.lines().count() as u64;
    assert!(
        full.content.text.contains("\"Job 100\""),
        "{}",
        full.content.text
    );

    let form = ws
        .snapshot_scoped(
            &tab,
            SnapshotScope {
                root: Some(Target::Selector("form".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let text = &form.content.text;
    assert!(text.starts_with("- form \"Order\"\n"), "{text}");
    assert!(text.contains("textbox \"Prompt\""), "{text}");
    assert!(text.contains("button \"Generate\""), "{text}");
    assert!(!text.contains("Job"), "{text}");
    assert_eq!(form.omitted, 0, "a root cuts nothing within its subtree");
    assert_eq!(form.revision, full.revision);

    let controls = ws
        .snapshot_scoped(
            &tab,
            SnapshotScope {
                interactive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let text = &controls.content.text;
    assert!(
        text.lines().all(|l| l.contains("[ref=")),
        "only controls:\n{text}"
    );
    for control in [
        "textbox \"Prompt\"",
        "combobox \"Size\"",
        "button \"Generate\"",
    ] {
        assert!(text.contains(control), "{control} in\n{text}");
    }
    assert_eq!(
        controls.omitted,
        total - text.lines().count() as u64,
        "the omitted count is what the full snapshot had beyond these"
    );

    // A ref from the scoped snapshot acts like any other.
    ws.click(&tab, &ref_of(text, "button \"Generate\""))
        .await
        .unwrap();

    let shallow = ws
        .snapshot_scoped(
            &tab,
            SnapshotScope {
                depth: Some(1),
                max_items: Some(3),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(shallow.content.text.lines().count(), 3);
    assert!(
        shallow.content.text.contains("list [+"),
        "{}",
        shallow.content.text
    );
    assert_eq!(shallow.omitted, total - 3);
}

#[tokio::test]
async fn one_draggable_element_drops_on_another_through_their_refs() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/drag.html")))
        .await
        .unwrap();
    let scope = SnapshotScope {
        interactive: true,
        ..Default::default()
    };
    let controls = ws.snapshot_scoped(&tab, scope).await.unwrap();
    let text = &controls.content.text;
    let (a, b) = (ref_of(text, "group \"A\""), ref_of(text, "group \"B\""));
    assert_eq!(
        *text,
        format!("- group \"A\" [draggable] [ref={a}]\n- group \"B\" [draggable] [ref={b}]\n")
    );

    for (card, gesture) in [
        (&a, Gesture::Down { x: 0.5, y: 0.5 }),
        (&a, Gesture::Move { x: 0.6, y: 0.5 }),
        (&b, Gesture::Move { x: 0.5, y: 0.5 }),
        (&b, Gesture::Up { x: 0.5, y: 0.5 }),
    ] {
        ws.pointer(&tab, card, gesture, Origin::Content, Unit::Frac)
            .await
            .unwrap();
    }
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("drop:b=card dragend:a=move"), "{page}");
}

#[tokio::test]
async fn a_removed_root_is_stale_and_a_hidden_one_is_empty() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/scoped.html")))
        .await
        .unwrap();
    let text = ws.snapshot(&tab).await.unwrap().content.text;
    let (prompt, size) = (
        ref_of(&text, "textbox \"Prompt\""),
        ref_of(&text, "combobox \"Size\""),
    );
    let root = |r: &str| SnapshotScope {
        root: Some(Target::Ref(r.into())),
        ..Default::default()
    };

    ws.click(&tab, &ref_of(&text, "button \"Hide size\""))
        .await
        .unwrap();
    let hidden = ws.snapshot_scoped(&tab, root(&size)).await.unwrap();
    assert_eq!(hidden.content.text, "", "hidden like in the full snapshot");

    ws.click(&tab, &ref_of(&text, "button \"Remove prompt\""))
        .await
        .unwrap();
    let err = ws.snapshot_scoped(&tab, root(&prompt)).await.unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::StaleRef), "{err}");
}

// #666: element picker

/// The next pick event of `tab`, with the events before it.
async fn pick_result(events: &mut Subscription, tab: &str) -> Event {
    let seen = events_until(
        events,
        |e| matches!(e, Event::Picked { tab: t, .. } | Event::PickCancelled { tab: t } if t == tab),
    )
    .await;
    seen.into_iter().last().unwrap()
}

/// A person's click on the button (the pick is what takes it), then the
/// ref the pick returns: the snapshot's own for that element, accepted by
/// click, with the page unchanged by the picking click itself.
#[tokio::test]
async fn a_picked_element_is_a_ref_snapshot_and_click_accept() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&snap.content.text, "Add one");

    ws.pick_start(&tab).await.unwrap();
    let again = ws.pick_start(&tab).await.unwrap_err();
    assert_eq!(again.code(), Some(ErrorCode::Busy), "{again}");
    ws.click(&tab, &button).await.unwrap();
    let Event::Picked {
        r#ref,
        bounds,
        revision,
        ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick");
    };
    assert_eq!(r#ref, button, "the snapshot's ref for the same element");
    assert_eq!(revision, snap.revision);
    assert!(bounds.width > 0.0 && bounds.height > 0.0, "{bounds:?}");
    let text = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("Count: 0"), "the page never saw the click");

    // The pick is over: the page takes clicks again, by the returned ref.
    ws.click(&tab, &r#ref).await.unwrap();
    let text = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("Count: 1"), "{text}");

    // Another pick works, and cancelling it is an event too.
    ws.pick_start(&tab).await.unwrap();
    ws.pick_cancel(&tab).await.unwrap();
    assert_eq!(
        pick_result(&mut events, &tab.0).await,
        Event::PickCancelled { tab: tab.0.clone() }
    );
    ws.pick_cancel(&tab).await.unwrap();
    let console = ws.inspect().console(&tab, None).await.unwrap();
    assert!(console.messages.is_empty(), "{console:?}");
}

#[tokio::test]
async fn a_chromium_pick_of_a_plain_heading_can_pin_a_note() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/picked-heading.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let heading = snap
        .content
        .text
        .lines()
        .find(|line| line.contains(r#"heading "Count: 0""#))
        .expect("the snapshot shows the heading");
    assert!(!heading.contains("[ref="), "{heading}");
    let link = ref_of(&snap.content.text, r#"link "Pick target""#);
    let remove = ref_of(&snap.content.text, r#"button "Remove heading""#);

    // CDP input aimed at the link's center lands on its plain heading.
    ws.pick_start(&tab).await.unwrap();
    ws.click(&tab, &link).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick the heading");
    };
    assert_eq!(revision, snap.revision);
    assert_ne!(r#ref, link);
    assert_ne!(r#ref, remove);
    // Move to the destructive button. Undo must still be able to resolve
    // the first pick and pin it without triggering the link or the button.
    ws.pick_start(&tab).await.unwrap();
    ws.click(&tab, &remove).await.unwrap();
    assert!(matches!(pick_result(&mut events, &tab.0).await,
        Event::Picked { r#ref: second, .. } if second == remove));
    ws.pick_start(&tab).await.unwrap();
    let restored = ws
        .snapshot_scoped(
            &tab,
            clast_browser_sdk::SnapshotScope {
                root: Some(clast_browser_sdk::Target::Ref(r#ref.clone())),
                depth: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(restored.revision, revision);
    assert!(restored.content.text.contains("Count: 0"));
    let note = ws
        .notes()
        .create_note(&tab, &r#ref, revision, "Check the heading", true)
        .await
        .unwrap();
    ws.pick_cancel(&tab).await.unwrap();
    assert!(matches!(
        pick_result(&mut events, &tab.0).await,
        Event::PickCancelled { .. }
    ));
    assert_eq!(note.r#ref, r#ref);
    assert!(note.screenshot);

    let request = ws.notes().send_notes().await.unwrap()[0]
        .request_revision
        .unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();
    let answer = ws
        .notes()
        .answer_note_at(&note.note, request, "Still here")
        .await
        .unwrap();
    assert!(!answer.answer.unwrap().element_missing);
    ws.click(&tab, &remove).await.unwrap();
    let answer = ws
        .notes()
        .answer_note_at(&note.note, request, "Removed it")
        .await
        .unwrap()
        .answer
        .unwrap();
    assert_eq!(answer.revision, revision, "removal did not navigate");
    assert!(answer.element_missing);
}

#[tokio::test]
async fn linked_chromium_notes_each_keep_their_own_capture() {
    use clast_browser_sdk::{JoinRole, NoteImage};

    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let app = owner
        .browser()
        .issue_grant(&grant.workspace, "Notes", JoinRole::App)
        .await
        .unwrap();
    let mut person = Client::connect(&service.socket, &app.token).await.unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/note-group.html")))
        .await
        .unwrap();
    let page = agent.snapshot(&tab).await.unwrap();
    for (name, words) in [
        ("Save", "Make Save taller"),
        ("Archive", "Make Archive wider"),
    ] {
        let r = ref_of(&page.content.text, &format!("button \"{name}\""));
        person
            .notes()
            .create_note(&tab, &r, page.revision, words, true)
            .await
            .unwrap();
    }
    let sent = person.notes().send_tab_notes(&tab).await.unwrap();
    let ids = sent
        .iter()
        .map(|note| note.note.clone())
        .collect::<Vec<_>>();
    let group = person.notes().link_notes(&ids).await.unwrap();
    assert!(
        group
            .iter()
            .all(|note| note.group.as_ref() == Some(&ids[0]))
    );
    let mut captures = Vec::new();
    for note in &group {
        let revision = note.request_revision.unwrap();
        agent
            .notes()
            .acknowledge_note_at(&note.note, revision)
            .await
            .unwrap();
        let answered = agent
            .notes()
            .answer_note_once(&note.note, revision, "Both changed")
            .await
            .unwrap();
        assert_eq!(answered.group.as_ref(), Some(&ids[0]));
        assert!(!answered.answer.unwrap().element_missing);
        let pinned = person
            .notes()
            .note_image(&note.note, NoteImage::Pinned)
            .await
            .unwrap();
        let answer = person
            .notes()
            .note_image(&note.note, NoteImage::Answer)
            .await
            .unwrap();
        let target = pinned.note_capture.unwrap().target;
        assert_eq!(answer.note_capture.unwrap().target, target);
        assert!(answer.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        captures.push((target, answer.png));
    }
    assert_ne!(captures[0].0, captures[1].0);
    assert_ne!(captures[0].1, captures[1].1);
    let unlinked = owner
        .notes()
        .unlink_note_in(&grant.workspace, &ids[0])
        .await
        .unwrap();
    assert!(
        unlinked
            .iter()
            .all(|note| note.group.is_none() && note.answer.is_some())
    );
}

/// #821, #822: a note on a plain `div` the snapshot never names finds the
/// `div` again after a reload and after navigating away and back, by the
/// DOM anchor the pick recorded, and is labelled from that DOM.
#[tokio::test]
async fn a_picked_plain_div_survives_a_reload_and_a_round_trip() {
    use clast_browser_sdk::{NoteCaptureTarget, NoteImage};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let page = format!("{base}/picked-div.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let link = ref_of(&snap.content.text, r#"link "Project settings""#);

    ws.pick_start(&tab).await.unwrap();
    ws.click(&tab, &link).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick the div");
    };
    assert_ne!(r#ref, link);
    let note = ws
        .notes()
        .create_note(&tab, &r#ref, revision, "Rename this", true)
        .await
        .unwrap();
    assert_eq!(
        note.element.text,
        r#"div "Project settings" under heading "Projects""#
    );
    let before = ws
        .notes()
        .note_image(&note.note, NoteImage::Pinned)
        .await
        .unwrap()
        .note_capture
        .expect("a pinned capture identifies its target");
    assert!(matches!(before.target, NoteCaptureTarget::Element(_)));
    let geometry = before.geometry.expect("Chromium measures the crop");
    assert_eq!(&geometry.crop[2..], &[200., 50.]);
    assert!(geometry.viewport[0] > 200. && geometry.viewport[1] > 50.);
    assert_eq!(geometry.scale, 1.);
    let request = ws.notes().send_notes().await.unwrap()[0]
        .request_revision
        .unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();

    // The capture is the 200x50 div, not the viewport.
    let answer_is_the_div = async |ws: &mut Client, text: &str| {
        let answer = ws
            .notes()
            .answer_note_at(&note.note, request, text)
            .await
            .unwrap()
            .answer
            .unwrap();
        assert!(answer.revision > revision, "{answer:?}");
        assert!(!answer.element_missing, "{text}: {answer:?}");
        let shot = ws
            .notes()
            .note_image(&note.note, NoteImage::Answer)
            .await
            .unwrap();
        assert_eq!(shot.note_capture.as_ref(), Some(&before), "{text}");
        let (w, h, _) = decode(&shot.png);
        assert_eq!((w, h), (200, 50), "{text}");
    };
    ws.reload(&tab).await.unwrap();
    answer_is_the_div(&mut ws, "after a reload").await;

    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();
    ws.back(&tab).await.unwrap();
    answer_is_the_div(&mut ws, "after a round trip").await;

    let snap = ws.snapshot(&tab).await.unwrap();
    ws.click(&tab, &ref_of(&snap.content.text, r#"button "Remove it""#))
        .await
        .unwrap();
    let answer = ws
        .notes()
        .answer_note_at(&note.note, request, "removed")
        .await
        .unwrap()
        .answer
        .unwrap();
    assert!(answer.element_missing, "{answer:?}");
    let fallback = ws
        .notes()
        .note_image(&note.note, NoteImage::Answer)
        .await
        .unwrap()
        .note_capture
        .expect("the viewport fallback records its kind");
    assert_eq!(fallback.target, NoteCaptureTarget::Viewport);
    let viewport = fallback.geometry.expect("Chromium measures the viewport");
    assert_eq!(&viewport.crop[2..], &viewport.viewport);
}

/// #357: a reply is about an element as it is at the pick, with what a menu
/// or a hover shows then. The note's own element and its earlier rounds stay.
#[tokio::test]
async fn a_reply_shows_the_state_that_was_picked_for_it() {
    use clast_browser_sdk::NoteImage;
    const TEAL: [u8; 3] = [0x20, 0x7b, 0x7b];
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let page = format!("{base}/note-states.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let options = ref_of(&snap.content.text, r#"button "Options""#);
    let note = ws
        .notes()
        .create_note(&tab, &options, snap.revision, "Check the menu", true)
        .await
        .unwrap();
    let id = note.note.clone();
    let mut request = ws.notes().send_notes().await.unwrap()[0]
        .request_revision
        .unwrap();
    let pinned = ws.notes().note_image(&id, NoteImage::Pinned).await.unwrap();
    let answer = async |ws: &mut Client, request| {
        let ack = ws.notes().acknowledge_note_at(&id, request).await;
        ack.unwrap();
        let answered = ws.notes().answer_note_at(&id, request, "Done").await;
        answered.unwrap()
    };
    answer(&mut ws, request).await;

    // The pick's click leaves the menu open. It closes right after.
    ws.click(&tab, &options).await.unwrap();
    ws.pick_start(&tab).await.unwrap();
    let open = ws.snapshot(&tab).await.unwrap().content.text;
    let item = ref_of(&open, r#"menuitem "Archive""#);
    ws.click(&tab, &item).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick in the menu");
    };
    let picked = ws.notes().pick_for_note(&id, &tab, &r#ref, revision).await;
    let picked = picked.unwrap();
    assert_eq!(ws.notes().list_notes(true).await.unwrap()[0].pick, None);
    ws.press(&tab, None, "Tab").await.unwrap();
    let closed = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(!closed.contains("Archive"), "{closed}");
    let shot = ws.notes().note_pick_image(&id, picked.pick).await.unwrap();
    assert!(decode(&shot.png).2.contains(&TEAL));

    let reply = ws
        .notes()
        .reply_note_on(&id, request, "This is cut off", Some(picked.pick))
        .await
        .unwrap();
    assert_eq!(reply.pick.as_ref(), Some(&picked));
    assert_eq!(
        (&reply.r#ref, &reply.element.text),
        (&note.r#ref, &note.element.text)
    );
    assert_eq!(reply.history[0].pick, None);
    let still = ws.notes().note_image(&id, NoteImage::Pinned).await.unwrap();
    assert_eq!(still.png, pinned.png);

    // The answer is a picture of the picked element too, once it is open.
    request = reply.request_revision.unwrap();
    ws.click(&tab, &options).await.unwrap();
    let answered = answer(&mut ws, request).await.answer.unwrap();
    assert!(!answered.element_missing);
    let shot = ws.notes().note_image(&id, NoteImage::Answer).await.unwrap();
    assert!(decode(&shot.png).2.contains(&TEAL));

    // One that is gone by the time of its picture is refused, and the text
    // can still go alone.
    ws.pick_start(&tab).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    let gone = ref_of(&snap, r#"button "Vanishing""#);
    ws.click(&tab, &gone).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick the button");
    };
    let refused = ws.notes().pick_for_note(&id, &tab, &r#ref, revision).await;
    assert_eq!(refused.unwrap_err().code(), Some(ErrorCode::StaleRef));
    let reply = ws.notes().reply_note(&id, request, "Never mind").await;
    let reply = reply.unwrap();
    assert_eq!(reply.pick, None);
    assert_eq!(reply.history[1].pick.as_ref(), Some(&picked));
}

/// #529: a note's badge follows its picked element through a reload, is
/// drawn through the shared overlay, and no screenshot shows it.
#[tokio::test]
async fn a_note_marker_returns_to_its_element_after_a_reload() {
    use clast_browser_sdk::MarkerOutline;

    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let page = format!("{base}/picked-div.html");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let link = ref_of(&snap.content.text, r#"link "Project settings""#);
    ws.pick_start(&tab).await.unwrap();
    ws.click(&tab, &link).await.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick the div");
    };
    let outline = MarkerOutline::Picked {
        r#ref: r#ref.clone(),
        revision,
        others: Vec::new(),
    };
    ws.notes()
        .set_note_markers_outlined(&tab, &[], Some(outline))
        .await
        .unwrap();
    let note = ws
        .notes()
        .create_note(&tab, &r#ref, revision, "Rename this", false)
        .await
        .unwrap();
    let ids = [note.note];
    let placed = ws.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(placed.drawn, ids);

    ws.reload(&tab).await.unwrap();
    let clean = ws.screenshot(&tab).await.unwrap().png;
    let placed = ws.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(placed.drawn, ids, "the saved anchor finds the div again");
    let shot = ws.screenshot(&tab).await.unwrap().png;
    assert!(shot == clean, "a screenshot leaves the marker out");

    let snap = ws.snapshot(&tab).await.unwrap();
    assert!(
        !snap.content.text.contains(&ids[0]),
        "{}",
        snap.content.text
    );
    ws.click(&tab, &ref_of(&snap.content.text, r#"button "Remove it""#))
        .await
        .unwrap();
    let placed = ws.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(placed.missing, ids);
    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();
    let placed = ws.notes().set_note_markers(&tab, &ids).await.unwrap();
    assert_eq!(placed.elsewhere, ids);
}

/// #821: of two identical `div`s under one heading, the picked one is
/// found again by its place after a reload; once it is removed, the other
/// moves into that place but never inherits the note.
#[tokio::test]
async fn a_removed_pick_never_hands_its_note_to_a_lookalike() {
    use clast_browser_sdk::NoteImage;

    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/picked-twins.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    ws.pick_start(&tab).await.unwrap();
    ws.click(&tab, &ref_of(&snap.content.text, r#"link "Edit""#))
        .await
        .unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events, &tab.0).await
    else {
        panic!("the click did not pick the div");
    };
    let note = ws
        .notes()
        .create_note(&tab, &r#ref, revision, "This one", true)
        .await
        .unwrap();
    let request = ws.notes().send_notes().await.unwrap()[0]
        .request_revision
        .unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, request)
        .await
        .unwrap();

    ws.reload(&tab).await.unwrap();
    let answer = ws
        .notes()
        .answer_note_at(&note.note, request, "reloaded")
        .await
        .unwrap();
    assert!(!answer.answer.unwrap().element_missing);

    // The ordinal is enough to return a capture, but cannot prove alignment.
    let before = ws
        .notes()
        .note_image(&note.note, NoteImage::Pinned)
        .await
        .unwrap();
    let after = ws
        .notes()
        .note_image(&note.note, NoteImage::Answer)
        .await
        .unwrap();
    assert_ne!(
        before.note_capture.unwrap().target,
        after.note_capture.unwrap().target
    );

    let snap = ws.snapshot(&tab).await.unwrap();
    ws.click(
        &tab,
        &ref_of(&snap.content.text, r#"button "Remove the first""#),
    )
    .await
    .unwrap();
    let answer = ws
        .notes()
        .answer_note_at(&note.note, request, "removed")
        .await
        .unwrap();
    assert!(
        answer.answer.unwrap().element_missing,
        "a lookalike inherited the note"
    );
}

/// A pick ends with its document: the page navigating cancels it.
#[tokio::test]
async fn a_navigation_cancels_the_pick() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    ws.pick_start(&tab).await.unwrap();
    ws.navigate(&tab, &format!("{base}/other.html"))
        .await
        .unwrap();
    assert_eq!(
        pick_result(&mut events, &tab.0).await,
        Event::PickCancelled { tab: tab.0.clone() }
    );
    ws.pick_start(&tab).await.unwrap();
}

/// A tab evicted under the cap while it picks still settles its pick, and
/// ending the pick of an unloaded tab does not load it again.
#[tokio::test]
async fn an_unloaded_tab_settles_its_pick_and_stays_unloaded() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--max-loaded-tabs", "1", "--unload-idle-after", "off"]);
    })
    .await;
    let token = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap()
        .token;
    let connect = || Client::connect(&service.socket, &token);
    let mut events = connect().await.unwrap().subscribe().await.unwrap();
    let mut ws = connect().await.unwrap();
    let a = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    ws.pick_start(&a).await.unwrap();
    ws.open_tab(None).await.unwrap(); // unloads `a`

    assert_eq!(
        pick_result(&mut events, &a.0).await,
        Event::PickCancelled { tab: a.0.clone() }
    );
    let before = ws.usage().await.unwrap();
    assert_eq!((before.loaded_tabs, before.unloaded_tabs), (1, 1));
    ws.pick_cancel(&a).await.unwrap();
    let after = ws.usage().await.unwrap();
    assert_eq!(after, before, "a cancel loaded the tab again");
}

/// Picking inside a closed shadow root names the element there, with the
/// snapshot's own ref for it, not the component's host.
#[tokio::test]
async fn a_pick_inside_a_closed_shadow_root_names_the_inner_element() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/closed-shadow.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let inside = ref_of(&snap.content.text, "Inside");

    ws.pick_start(&tab).await.unwrap();
    ws.click(&tab, &inside).await.unwrap();
    let Event::Picked { r#ref, bounds, .. } = pick_result(&mut events, &tab.0).await else {
        panic!("the click did not pick");
    };
    assert_eq!(r#ref, inside);
    assert!(bounds.width > 0.0 && bounds.height > 0.0, "{bounds:?}");
    let text = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("nothing clicked"), "the page saw no click");
    ws.click(&tab, &r#ref).await.unwrap();
    let text = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("inside clicked"), "{text}");
}

/// Starting a pick on an unloaded tab loads it again and says so, as every
/// call that needs the page does.
#[tokio::test]
async fn a_pick_on_an_unloaded_tab_reports_the_reload() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--max-loaded-tabs", "1", "--unload-idle-after", "off"]);
    })
    .await;
    let mut ws = service.workspace().await;
    let a = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    ws.open_tab(None).await.unwrap(); // unloads `a`
    assert_eq!(ws.take_notice(), None);
    ws.pick_start(&a).await.unwrap();
    assert!(
        matches!(ws.take_notice(), Some(Notice::Reloaded { tab, .. }) if tab == a.0),
        "the reload was not reported"
    );
}

/// Pages the pick must hit as a click does: a button under a decoration
/// that lets pointer events through, and one in a modal dialog.
#[tokio::test]
async fn a_pick_names_what_a_click_hits_under_decoration_and_in_a_modal() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    for (page, name, clicked) in picker_cases::HIT_TARGETS {
        let tab = ws
            .open_tab(Some(&format!("{base}/{page}.html")))
            .await
            .unwrap();
        let snap = ws.snapshot(&tab).await.unwrap();
        let button = ref_of(&snap.content.text, name);
        ws.pick_start(&tab).await.unwrap();
        ws.click(&tab, &button).await.unwrap();
        let Event::Picked { r#ref, .. } = pick_result(&mut events, &tab.0).await else {
            panic!("{page}: the click did not pick");
        };
        assert_eq!(r#ref, button, "{page}");
        ws.click(&tab, &r#ref).await.unwrap();
        let text = ws.snapshot(&tab).await.unwrap().content.text;
        assert!(text.contains(clicked), "{page}: {text}");
    }
}

// #817

/// The pointer fixture's log, as the page shows it.
async fn pointer_log(ws: &mut Client, tab: &Tab) -> String {
    let snap = ws.snapshot(tab).await.unwrap().content.text;
    let line = snap
        .lines()
        .find(|l| l.trim_start().starts_with("- text "))
        .unwrap_or_else(|| panic!("no log in\n{snap}"));
    line.trim_start()
        .trim_start_matches("- text ")
        .trim_matches('"')
        .to_owned()
}

/// The numbers in a fixture log entry such as `rect 30,20,150,100 trusted`.
fn numbers(entry: &str) -> Vec<f64> {
    entry
        .split([' ', ','])
        .filter_map(|n| n.parse().ok())
        .collect()
}

async fn pointer_page(service: &Service, base: &str) -> (Client, Tab, String) {
    let mut ws = service.workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/pointer.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    (ws, tab, snap)
}

#[tokio::test]
async fn a_drag_at_content_box_fractions_draws_the_rectangle_it_names() {
    use clast_browser_sdk::{Gesture, InputPath, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let board = ref_of(&snap, r#"Canvas "Board""#);

    // The content box is 300x200 inside 5 px of border and 10 of padding.
    let drag = Gesture::Drag {
        path: vec![[0.1, 0.1], [0.3, 0.4], [0.5, 0.5]],
    };
    let input = ws
        .pointer(&tab, &board, drag, Origin::Content, Unit::Frac)
        .await
        .unwrap();
    assert_eq!(input, InputPath::Cdp);
    // The browser follows a press and release on one element with a click.
    let log = pointer_log(&mut ws, &tab).await;
    let rect = log.split(" | ").next().unwrap();
    assert!(
        rect.starts_with("rect ") && rect.ends_with(" trusted"),
        "{log}"
    );
    let got = numbers(rect);
    assert_eq!(got.len(), 4, "{log}");
    for (got, want) in got.iter().zip([30.0, 20.0, 150.0, 100.0]) {
        assert!((got - want).abs() <= 1.0, "{log}");
    }

    // Border-box pixels: 15 px of border and padding come off.
    let click = Gesture::Click { x: 40.0, y: 30.0 };
    ws.pointer(&tab, &board, click, Origin::Border, Unit::Px)
        .await
        .unwrap();
    let log = pointer_log(&mut ws, &tab).await;
    let click = log.rsplit(" | ").next().unwrap();
    let got = numbers(click);
    assert!(click.starts_with("click "), "{log}");
    // The press reported the left button down (`buttons & 1`).
    assert!(!log.contains("unpressed"), "{log}");
    assert!(
        (got[0] - 25.0).abs() <= 1.0 && (got[1] - 15.0).abs() <= 1.0,
        "{log}"
    );
    assert!(!click.ends_with(" shift"), "{log}");

    // A held modifier applies to the click; frac 1 is the far corner,
    // moved half a pixel inside so the board, not its neighbour, gets it.
    ws.key_down(&tab, "Shift").await.unwrap();
    let corner = Gesture::Click { x: 1.0, y: 1.0 };
    ws.pointer(&tab, &board, corner, Origin::Content, Unit::Frac)
        .await
        .unwrap();
    ws.key_up(&tab, "Shift").await.unwrap();
    let log = pointer_log(&mut ws, &tab).await;
    let click = log.rsplit(" | ").next().unwrap();
    let got = numbers(click);
    assert!(
        click.starts_with("click ") && click.ends_with(" shift"),
        "{log}"
    );
    assert!(
        (got[0] - 300.0).abs() <= 1.0 && (got[1] - 200.0).abs() <= 1.0,
        "{log}"
    );
}

#[tokio::test]
async fn hover_wheel_and_scroll_reach_the_element_under_the_point() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let board = ref_of(&snap, r#"Canvas "Board""#);
    let scroller = ref_of(&snap, r#"listbox "Scroller""#);
    let far = ref_of(&snap, r#"button "Far""#);

    let hover = Gesture::Hover { x: 0.5, y: 0.5 };
    ws.pointer(&tab, &board, hover, Origin::Content, Unit::Frac)
        .await
        .unwrap();
    // Entered, then moved to the centre of the 300x200 content box.
    let log = pointer_log(&mut ws, &tab).await;
    let hover = log.rsplit(" | ").next().unwrap();
    let got = numbers(hover);
    assert!(
        log.starts_with("entered") && hover.starts_with("hover "),
        "{log}"
    );
    assert!(
        (got[0] - 150.0).abs() <= 1.0 && (got[1] - 100.0).abs() <= 1.0,
        "{log}"
    );

    let wheel = Gesture::Wheel {
        x: 0.5,
        y: 0.5,
        delta_x: 0.0,
        delta_y: 120.0,
    };
    ws.pointer(&tab, &scroller, wheel, Origin::Content, Unit::Frac)
        .await
        .unwrap();
    assert!(pointer_log(&mut ws, &tab).await.ends_with("wheel 120"));

    // 1500 px below the fold: scroll_into_view scrolls the page down to it.
    // The fixture keeps the page's scroll offset in its title.
    let scrolled = |info: clast_browser_sdk::TabInfo| -> f64 {
        info.title
            .text
            .trim_start_matches("Pointer")
            .trim()
            .parse()
            .unwrap_or(0.0)
    };
    let before = scrolled(ws.tab_info(&tab).await.unwrap());
    ws.pointer(
        &tab,
        &far,
        Gesture::ScrollIntoView {},
        Origin::Border,
        Unit::Frac,
    )
    .await
    .unwrap();
    // Scroll events fire on the next frame.
    let mut after = before;
    for _ in 0..40 {
        after = scrolled(ws.tab_info(&tab).await.unwrap());
        if after > before + 1000.0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(after > before + 1000.0, "scrolled from {before} to {after}");
    let click = Gesture::Click { x: 0.5, y: 0.5 };
    ws.pointer(&tab, &far, click, Origin::Border, Unit::Frac)
        .await
        .unwrap();

    // A hover lift moves the button 6 px as the pointer arrives: the click
    // follows it instead of failing.
    let lift = ref_of(&snap, r#"button "Lift""#);
    let click = Gesture::Click { x: 0.5, y: 0.5 };
    ws.pointer(&tab, &lift, click, Origin::Border, Unit::Frac)
        .await
        .unwrap();
    let log = pointer_log(&mut ws, &tab).await;
    assert!(log.ends_with("lift clicked"), "{log}");
}

#[tokio::test]
async fn unreachable_points_are_refused_with_their_cause() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let board = ref_of(&snap, r#"Canvas "Board""#);
    let click = |x, y| Gesture::Click { x, y };

    let err = ws
        .pointer(
            &tab,
            &ref_of(&snap, r#"button "Hidden""#),
            click(0.5, 0.5),
            Origin::Content,
            Unit::Frac,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Covered), "{err}");
    assert!(
        err.to_string().contains("div#cover") && err.to_string().contains("input: cdp"),
        "{err}"
    );

    let err = ws
        .pointer(
            &tab,
            &ref_of(&snap, r#"button "Tilted""#),
            click(1.0, 1.0),
            Origin::Content,
            Unit::Px,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Transformed), "{err}");
    // A depth under perspective, a motion path, and a slot inside a scaled
    // shadow wrapper all change the frame.
    for name in ["Deep", "Path", "Slotted"] {
        let err = ws
            .pointer(
                &tab,
                &ref_of(&snap, &format!(r#"button "{name}""#)),
                click(1.0, 1.0),
                Origin::Content,
                Unit::Px,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::Transformed), "{name}: {err}");
    }

    for (point, unit) in [
        ((301.0, 10.0), Unit::Px),
        ((0.5, 1.5), Unit::Frac),
        ((-1.0, 0.0), Unit::Px),
    ] {
        let err = ws
            .pointer(&tab, &board, click(point.0, point.1), Origin::Content, unit)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::OutsideBox), "{point:?}: {err}");
    }

    // Every point of a drag is checked, not just where it starts.
    let drag = Gesture::Drag {
        path: vec![[0.1, 0.5], [0.95, 0.5]],
    };
    let err = ws
        .pointer(
            &tab,
            &ref_of(&snap, r#"button "Tail""#),
            drag,
            Origin::Content,
            Unit::Frac,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Covered), "{err}");
    assert!(err.to_string().contains("div#tail-cover"), "{err}");

    // The move there shows a cover: the press is refused, not misdelivered.
    // The move itself ran, so this is not a "nothing ran" refusal.
    let err = ws
        .pointer(
            &tab,
            &ref_of(&snap, r#"button "Popup""#),
            click(0.5, 0.5),
            Origin::Content,
            Unit::Frac,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::GeometryChanged), "{err}");
    let message = err.to_string();
    assert!(
        message.contains("div#popup-cover") && message.contains("only the move ran"),
        "{err}"
    );

    let err = ws
        .pointer(
            &tab,
            &board,
            Gesture::Drag {
                path: vec![[1.0, 1.0]],
            },
            Origin::Content,
            Unit::Px,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
    // Nothing reached the page.
    let snap = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(!snap.contains("- text "), "{snap}");
}

#[tokio::test]
async fn a_drag_whose_element_resizes_releases_and_fails() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let grow = ref_of(&snap, r#"button "Grow""#);
    let drag = Gesture::Drag {
        path: vec![[0.1, 0.5], [0.9, 0.5]],
    };
    let err = ws
        .pointer(&tab, &grow, drag, Origin::Content, Unit::Frac)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::GeometryChanged), "{err}");
    assert_eq!(pointer_log(&mut ws, &tab).await, "grow released");

    // The press turns the element 180° in place: its box is the same, its
    // frame is not. Released at once, before any move.
    let spin = ref_of(&snap, r#"button "Spin""#);
    let drag = Gesture::Drag {
        path: vec![[0.2, 0.2], [0.8, 0.8]],
    };
    let err = ws
        .pointer(&tab, &spin, drag, Origin::Content, Unit::Frac)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::GeometryChanged), "{err}");
    let log = pointer_log(&mut ws, &tab).await;
    assert!(
        log.ends_with("spin released") && !log.contains("spin moved"),
        "{log}"
    );
}

#[tokio::test]
async fn a_pixel_read_off_an_element_screenshot_is_where_its_point_lands() {
    use clast_browser_sdk::{Area, Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let board = ref_of(&snap, r#"Canvas "Board""#);

    // 300x200 content inside 10 px of padding and 5 of border, at CSS scale.
    let shot = ws
        .screenshot_of(&tab, Area::Element(board.clone()))
        .await
        .unwrap();
    let element = shot.element.clone().expect("Chromium measures the element");
    assert_eq!(element.scale, 1.0);
    let c = element.content;
    assert_eq!((c.x, c.y, c.width, c.height), (15.0, 15.0, 300.0, 200.0));
    let (width, height, pixels) = decode(&shot.png);
    assert_eq!((width, height), (330, 230));

    // The fixture's red mark, found in the image and sent back as a point.
    let red: Vec<(u32, u32)> = (0..width * height)
        .filter(|i| pixels[*i as usize] == [255, 0, 0])
        .map(|i| (i % width, i / width))
        .collect();
    assert_eq!(red.len(), 9, "the 3x3 mark");
    let (px, py) = red[4];
    let point = |p: u32, offset: f64| (f64::from(p) + 0.5 - offset) / element.scale;
    let click = Gesture::Click {
        x: point(px, c.x),
        y: point(py, c.y),
    };
    ws.pointer_observed(
        &tab,
        &board,
        click,
        Origin::Content,
        Unit::Px,
        Some(&element.observation),
    )
    .await
    .unwrap();
    let on_mark = |log: &str| {
        let click = log.rsplit(" | ").next().unwrap();
        let got = numbers(click);
        click.starts_with("click ")
            && (216.0..219.0).contains(&got[0])
            && (132.0..135.0).contains(&got[1])
    };
    let log = pointer_log(&mut ws, &tab).await;
    assert!(on_mark(&log), "{log}; the mark is at 216..219, 132..135");

    // Scrolling the page moves the element, not its frame: the
    // observation still holds.
    let far = ref_of(&snap, r#"button "Far""#);
    ws.pointer(
        &tab,
        &far,
        Gesture::ScrollIntoView {},
        Origin::Content,
        Unit::Px,
    )
    .await
    .unwrap();
    let border = Gesture::Click {
        x: point(px, 0.0),
        y: point(py, 0.0),
    };
    ws.pointer_observed(
        &tab,
        &board,
        border.clone(),
        Origin::Border,
        Unit::Px,
        Some(&element.observation),
    )
    .await
    .unwrap();
    let log = pointer_log(&mut ws, &tab).await;
    assert!(on_mark(&log), "{log}");

    // A rotated button's image is the box around it, not its frame.
    let tilted = ref_of(&snap, r#"button "Tilted""#);
    let shot = ws.screenshot_of(&tab, Area::Element(tilted)).await.unwrap();
    assert!(shot.element.is_none(), "{:?}", shot.element);

    // Another element's points are not this image's, and are refused as
    // that before they are found outside its 100x60 box.
    let grow = ref_of(&snap, r#"button "Grow""#);
    let err = ws
        .pointer_observed(
            &tab,
            &grow,
            Gesture::Click {
                x: point(px, c.x),
                y: point(py, c.y),
            },
            Origin::Content,
            Unit::Px,
            Some(&element.observation),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::GeometryChanged), "{err}");
    let err = ws
        .pointer_observed(&tab, &board, border, Origin::Border, Unit::Px, Some("e3"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::BadRequest), "{err}");
}

#[tokio::test]
async fn a_resized_element_refuses_points_read_before_the_resize() {
    use clast_browser_sdk::{Area, Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let grow = ref_of(&snap, r#"button "Grow""#);
    let before = ws
        .screenshot_of(&tab, Area::Element(grow.clone()))
        .await
        .unwrap()
        .element
        .unwrap();
    assert_eq!(before.content.width, 100.0);

    // A drag across it makes it 160 px wide.
    let drag = Gesture::Drag {
        path: vec![[0.1, 0.5], [0.9, 0.5]],
    };
    let _ = ws
        .pointer(&tab, &grow, drag, Origin::Content, Unit::Frac)
        .await;
    assert_eq!(pointer_log(&mut ws, &tab).await, "grow released");

    let click = Gesture::Click { x: 50.0, y: 30.0 };
    let err = ws
        .pointer_observed(
            &tab,
            &grow,
            click.clone(),
            Origin::Content,
            Unit::Px,
            Some(&before.observation),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::GeometryChanged), "{err}");
    assert!(err.to_string().contains("no event was sent"), "{err}");
    // A click that ran would have logged a second release.
    assert_eq!(pointer_log(&mut ws, &tab).await, "grow released");

    // A new look gives an observation that holds.
    let after = ws
        .screenshot_of(&tab, Area::Element(grow.clone()))
        .await
        .unwrap()
        .element
        .unwrap();
    assert_eq!(after.content.width, 160.0);
    assert_ne!(after.observation, before.observation);
    ws.pointer_observed(
        &tab,
        &grow,
        click,
        Origin::Content,
        Unit::Px,
        Some(&after.observation),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_element_that_resizes_under_the_pointer_refuses_an_observed_press() {
    use clast_browser_sdk::{Area, Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, tab, snap) = pointer_page(&service, &base).await;
    let swell = ref_of(&snap, r#"button "Swell""#);
    let seen = ws
        .screenshot_of(&tab, Area::Element(swell.clone()))
        .await
        .unwrap()
        .element
        .unwrap();
    // The move widens it from 80 to 120 px: the image no longer shows it.
    let err = ws
        .pointer_observed(
            &tab,
            &swell,
            Gesture::Click { x: 20.0, y: 20.0 },
            Origin::Content,
            Unit::Px,
            Some(&seen.observation),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::GeometryChanged), "{err}");
    assert!(err.to_string().contains("nothing was pressed"), "{err}");
    // Nothing logged: the page saw no press.
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(!page.contains("swell pressed"), "{page}");
}

#[tokio::test]
async fn a_workflow_drags_on_a_canvas_by_selector() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let tab = ws.open_tab(None).await.unwrap();
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "navigate", "url": format!("{base}/pointer.html") },
        { "step": "pointer", "selector": "#board", "unit": "frac",
          "gesture": { "kind": "drag", "path": [[0.0, 0.0], [0.5, 0.5]] } },
        { "step": "assert", "text": "rect 0,0,150,100 trusted" },
        { "step": "pointer", "selector": "#board", "origin": "border",
          "gesture": { "kind": "click", "x": 1000, "y": 0 } },
    ]))
    .unwrap();
    let report = ws.automation().workflow(&tab, steps).await.unwrap();
    assert_eq!(report.passed, 3, "{report:?}");
    let failed = report.failed.unwrap();
    assert_eq!(failed.error.code, ErrorCode::OutsideBox, "{failed:?}");
}

/// #817: the button goes down in one call, moves in another and goes up in a
/// third; the page sees one trusted press-move-release, and a person's
/// takeover releases a button left down before its lease starts.
#[tokio::test]
async fn a_button_held_across_calls_draws_like_a_drag_and_a_takeover_releases_it() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut person = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/pointer.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    let board = ref_of(&snap, r#"Canvas "Board""#);
    let at = async |agent: &mut Client, gesture: Gesture| {
        agent
            .pointer(&tab, &board, gesture, Origin::Content, Unit::Frac)
            .await
    };

    at(&mut agent, Gesture::Down { x: 0.1, y: 0.1 })
        .await
        .unwrap();
    at(&mut agent, Gesture::Move { x: 0.3, y: 0.4 })
        .await
        .unwrap();
    // The page sees the button held through the move.
    let log = pointer_log(&mut agent, &tab).await;
    assert!(log.contains("move"), "{log}");
    at(&mut agent, Gesture::Up { x: 0.5, y: 0.5 })
        .await
        .unwrap();
    let log = pointer_log(&mut agent, &tab).await;
    let rect = log.split(" | ").next().unwrap();
    assert!(
        rect.starts_with("rect ") && rect.ends_with(" trusted"),
        "{log}"
    );
    for (got, want) in numbers(rect).iter().zip([30.0, 20.0, 150.0, 100.0]) {
        assert!((got - want).abs() <= 1.0, "{log}");
    }

    // A button left down is released where the pointer is when a person
    // takes the tab: the page draws the rectangle from a trusted release.
    at(&mut agent, Gesture::Down { x: 0.2, y: 0.2 })
        .await
        .unwrap();
    at(&mut agent, Gesture::Move { x: 0.6, y: 0.6 })
        .await
        .unwrap();
    person.browser().take_over(&tab).await.unwrap();
    let log = pointer_log(&mut person, &tab).await;
    let rect = log.split(" | ").next().unwrap();
    assert!(
        rect.starts_with("rect ") && rect.ends_with(" trusted"),
        "{log}"
    );
    for (got, want) in numbers(rect).iter().zip([60.0, 40.0, 180.0, 120.0]) {
        assert!((got - want).abs() <= 1.0, "{log}");
    }
    let err = at(&mut agent, Gesture::Up { x: 0.6, y: 0.6 })
        .await
        .expect_err("the person has the tab");
    assert_eq!(err.code(), Some(ErrorCode::UnderHumanControl), "{err}");
}

/// A held move is a drag step: a handle that follows the pointer moves under
/// it by design and is not chased (which would drag it again and again).
#[tokio::test]
async fn a_held_move_does_not_chase_an_element_that_follows_the_pointer() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/pointer.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    let knob = ref_of(&snap, r#"button "Knob""#);
    for gesture in [
        Gesture::Down { x: 0.25, y: 0.5 },
        Gesture::Move { x: 0.75, y: 0.5 },
        // The pointer is at the handle's quarter point again.
        Gesture::Up { x: 0.25, y: 0.5 },
    ] {
        agent
            .pointer(&tab, &knob, gesture, Origin::Content, Unit::Frac)
            .await
            .unwrap();
    }
    let log = pointer_log(&mut agent, &tab).await;
    assert!(log.ends_with("knob dropped 40px,0px"), "{log}");
}

#[path = "../../../fixtures/picker_cases.rs"]
mod picker_cases;

/// #817: a person's takeover stops an agent's drag on a real canvas after
/// the event in flight. The page sees the button go up (the fixture draws
/// the rectangle on `pointerup`) and the drag answers `interrupted`.
#[tokio::test]
async fn a_takeover_mid_drag_releases_the_button_and_interrupts_the_drag() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut person = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/pointer.html#title-on-press")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    let board = ref_of(&snap, r#"Canvas "Board""#);

    // A zigzag long enough to run for seconds: 1024 moves, each checked.
    let path = (0..256)
        .map(|i| {
            [
                if i % 2 == 0 { 0.05 } else { 0.95 },
                0.1 + 0.003 * f64::from(i),
            ]
        })
        .collect();
    let (drag_tab, drag_board) = (tab.clone(), board.clone());
    let dragging = tokio::spawn(async move {
        let drag = Gesture::Drag { path };
        agent
            .pointer(&drag_tab, &drag_board, drag, Origin::Content, Unit::Frac)
            .await
    });
    // The takeover lands once the page has seen the pressed button move. A
    // fixed wait could end before the press under load, and the takeover
    // then stopped the drag at its first hover, with no rectangle (#137).
    // The fixture marks the press in its title: a snapshot would wait for
    // the drag to end, tab info does not.
    tokio::time::timeout(Duration::from_secs(30), async {
        while person.tab_info(&tab).await.unwrap().title.text != "Pointer pressed" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the drag pressed");
    person.browser().take_over(&tab).await.unwrap();

    let err = dragging
        .await
        .unwrap()
        .expect_err("the takeover stopped the drag");
    assert_eq!(err.code(), Some(ErrorCode::Interrupted), "{err}");
    // The release went out before the person's lease, but the page may still
    // have it queued behind the drag's last move, and a snapshot does not wait
    // for queued input (#267). The person's own move does: it comes after it.
    let hover = Gesture::Hover { x: 0.5, y: 0.9 };
    person
        .pointer(&tab, &board, hover, Origin::Content, Unit::Frac)
        .await
        .unwrap();
    // The page drew the rectangle the drag got to, from a trusted release.
    let log = pointer_log(&mut person, &tab).await;
    assert!(
        log.starts_with("rect ") && log.contains(" trusted"),
        "{log}"
    );
    // Short of the path's end (285,173): the takeover released it, not the
    // drag's own last step.
    assert!(numbers(&log)[3] < 170.0, "{log}");
}

/// #817: a page that navigates to another document during a drag stops it
/// after the event in flight, the button goes up in the new document, and
/// the drag answers `interrupted`, not `stale_ref` or `geometry_changed`.
#[tokio::test]
async fn a_navigation_mid_drag_releases_the_button_and_interrupts_the_drag() {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let (service, base) = (Service::start().await, fixtures().await);
    let grant = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/leave.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    let pad = ref_of(&snap, r#"button "Pad""#);

    // Long enough to outlast the navigation the third move starts.
    let path = (0..256)
        .map(|i| {
            [
                if i % 2 == 0 { 0.05 } else { 0.95 },
                0.1 + 0.003 * f64::from(i),
            ]
        })
        .collect();
    let err = agent
        .pointer(
            &tab,
            &pad,
            Gesture::Drag { path },
            Origin::Content,
            Unit::Frac,
        )
        .await
        .expect_err("the navigation stopped the drag");
    assert_eq!(err.code(), Some(ErrorCode::Interrupted), "{err}");
    assert!(err.to_string().contains("navigated"), "{err}");

    // The new document saw the button go up, from a trusted release.
    let mut log = String::new();
    for _ in 0..50 {
        log = pointer_log(&mut agent, &tab).await;
        if log != "waiting" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(log, "up trusted");
}

// Saved workflows (#13): a recorded run saved from the journal and replayed.

/// A service that journals full URLs, with an owner connection and a new
/// workspace: the owner, the agent, and the workspace's session id.
async fn journaling(service: &Service) -> (Client, Client, String) {
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    (owner, agent, grant.workspace)
}

async fn journaling_service() -> Service {
    Service::start_with(&[("CLAST_BROWSER_JOURNAL_FULL_URLS", "on")]).await
}

/// The ref of the snapshot line `role "name" [ref=`.
fn ref_named(snapshot: &str, role: &str, name: &str) -> String {
    ref_of(snapshot, &format!(r#"{role} "{name}" [ref="#))
}

/// What the page's `log` element says: its events, as the fixtures write
/// them: each clickable element logs its own id.
async fn page_log(agent: &mut Client, tab: &Tab) -> String {
    let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
        { "step": "extract", "selector": "#log" }
    ]))
    .unwrap();
    let report = agent.automation().workflow(tab, steps).await.unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    report.extracted[0].text.text.trim().to_owned()
}

/// Saves everything the session did so far as `name`.
async fn save_all(
    owner: &mut Client,
    session: &str,
    name: &str,
) -> clast_browser_sdk::SavedWorkflow {
    // A read waits up to 1 s for the journal's writer to save what is
    // queued, then shows what is saved. On a loaded runner that wait can
    // run out before the last action is written (#606), so read again
    // until every page came back sooner, after the writer caught up.
    let deadline = Instant::now() + Duration::from_secs(60);
    let ids = 'read: loop {
        assert!(
            Instant::now() < deadline,
            "the journal writer never caught up"
        );
        let mut ids: Vec<String> = Vec::new();
        let mut cursor = None;
        loop {
            let started = Instant::now();
            let (events, next) = owner
                .automation()
                .journal_show(session, cursor)
                .await
                .unwrap();
            if started.elapsed() >= Duration::from_secs(1) {
                eprintln!("journal read took {:?}; reading again", started.elapsed());
                continue 'read;
            }
            ids.extend(events.into_iter().map(|e| e.id));
            match next {
                Some(next) => cursor = Some(next),
                None => break 'read ids,
            }
        }
    };
    let (first, last) = (ids.first().unwrap(), ids.last().unwrap());
    owner
        .automation()
        .journal_save(session, first, last, name, false)
        .await
        .unwrap()
}

/// Records the flow `flow` on a new tab of `agent`, with `base` the fixture
/// server and `note` the text it types.
async fn record(flow: &str, agent: &mut Client, base: &str, note: &str) -> Tab {
    use clast_browser_sdk::{Gesture, Origin, Unit};
    let tab = agent.open_tab(None).await.unwrap();
    agent
        .navigate(&tab, &format!("{base}/replay-{flow}.html"))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    match flow {
        "form" => {
            agent
                .fill(&tab, &ref_named(&snap, "textbox", "Name"), note)
                .await
                .unwrap();
            agent
                .click(&tab, &ref_named(&snap, "button", "Save"))
                .await
                .unwrap();
        }
        "order" => {
            agent
                .select_option(&tab, &ref_of(&snap, r#"combobox "Size""#), note)
                .await
                .unwrap();
            agent
                .click(&tab, &ref_named(&snap, "button", "Order"))
                .await
                .unwrap();
        }
        "login" => {
            agent
                .fill(&tab, &ref_named(&snap, "textbox", "User"), note)
                .await
                .unwrap();
            let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
                { "step": "fill", "selector": "#pw", "secret": "pw" }
            ]))
            .unwrap();
            let secrets = [("pw".into(), SecretValue("recorded-password".into()))].into();
            let report = agent
                .automation()
                .workflow_with_secrets(&tab, steps, secrets)
                .await
                .unwrap();
            assert_eq!(report.failed, None, "{report:?}");
            agent
                .click(&tab, &ref_named(&snap, "button", "Sign in"))
                .await
                .unwrap();
            let steps: Vec<Step> = serde_json::from_value(serde_json::json!([
                { "step": "wait", "url": "replay-welcome", "timeout_ms": 5000 }
            ]))
            .unwrap();
            let report = agent.automation().workflow(&tab, steps).await.unwrap();
            assert_eq!(report.failed, None, "{report:?}");
        }
        "decoys" => {
            agent
                .fill(&tab, &ref_named(&snap, "textbox", "Note"), note)
                .await
                .unwrap();
            agent
                .click(&tab, &ref_named(&snap, "button", "Delete"))
                .await
                .unwrap();
        }
        "drift" => {
            agent
                .click(&tab, &ref_named(&snap, "button", "Go"))
                .await
                .unwrap();
        }
        "counter" => {
            let field = ref_named(&snap, "textbox", "Note");
            agent.fill(&tab, &field, note).await.unwrap();
            agent.press(&tab, Some(&field), "Enter").await.unwrap();
            let add = ref_named(&snap, "button", "Add");
            for _ in 0..2 {
                let click = Gesture::Click { x: 0.5, y: 0.5 };
                agent
                    .pointer(&tab, &add, click, Origin::Content, Unit::Frac)
                    .await
                    .unwrap();
            }
        }
        "wizard" => {
            let mut snap = snap;
            let deadline = Instant::now() + Duration::from_secs(10);
            for n in 1..=3 {
                while !snap.contains(&format!("Page {n}")) {
                    assert!(Instant::now() < deadline, "page {n} never showed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    snap = agent.snapshot(&tab).await.unwrap().content.text;
                }
                agent
                    .click(&tab, &ref_named(&snap, "button", "Next"))
                    .await
                    .unwrap();
            }
        }
        other => panic!("no flow {other}"),
    }
    tab
}

/// The flow's log after one replay with the value number `n`, and the
/// variables and secrets that replay passes.
fn replay_values(
    flow: &str,
    n: usize,
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, SecretValue>,
    String,
) {
    let mut vars = std::collections::BTreeMap::new();
    let mut secrets = std::collections::BTreeMap::new();
    let note = format!("note{n}");
    let expected = match flow {
        "form" => {
            vars.insert("value_1".into(), note.clone());
            format!("save:{note};")
        }
        "order" => {
            let size = ["Small", "Medium", "Large"][n % 3];
            vars.insert("value_1".into(), size.into());
            format!("order:{size};")
        }
        "login" => {
            let password = "p".repeat(n + 3);
            vars.insert("value_1".into(), note.clone());
            secrets.insert("secret_1".into(), SecretValue(password.clone()));
            format!("welcome:{note}:{};", password.len())
        }
        "decoys" => {
            vars.insert("value_1".into(), note.clone());
            format!("delete:{note};")
        }
        "counter" => {
            vars.insert("value_1".into(), note.clone());
            format!("note:{note};add;add;")
        }
        "drift" => "go;".into(),
        "wizard" => "next:1;next:2;next:3;".into(),
        other => panic!("no flow {other}"),
    };
    (vars, secrets, expected)
}

#[tokio::test]
async fn a_saved_run_replays_on_a_fixture_site_with_another_value() {
    let (service, base) = (journaling_service().await, fixtures().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let recorded = record("form", &mut agent, &base, "Ada").await;
    let saved = save_all(&mut owner, &session, "form").await;
    assert_eq!(page_log(&mut agent, &recorded).await, "save:Ada;");
    assert_eq!(saved.variables, ["value_1"]);
    assert_eq!(saved.steps, 3);
    let file = std::fs::read_to_string(&saved.path).unwrap();
    assert!(!file.contains("Ada"), "{file}");

    let tab = agent.open_tab(None).await.unwrap();
    let vars = [("value_1".to_owned(), "Grace".to_owned())].into();
    let report = owner
        .automation()
        .run_saved(&session, Some(&tab), "form", vars, Default::default())
        .await
        .unwrap();
    assert_eq!(report.failed, None, "{report:?}");
    assert_eq!(report.passed, 3);
    assert_eq!(page_log(&mut agent, &tab).await, "save:Grace;");

    // A variable the call leaves out stops the run at its step, before any
    // input; the navigation before it ran.
    let tab = agent.open_tab(None).await.unwrap();
    let report = owner
        .automation()
        .run_saved(
            &session,
            Some(&tab),
            "form",
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    let failed = report.failed.clone().unwrap();
    assert_eq!(failed.step, 2, "{report:?}");
    assert_eq!(failed.error.code, ErrorCode::BadRequest);
    assert!(failed.error.message.contains("value_1"), "{failed:?}");
    assert_eq!(page_log(&mut agent, &tab).await, "");
}

#[tokio::test]
async fn a_replay_stops_without_clicking_when_the_page_made_the_target_ambiguous() {
    let (service, base) = (journaling_service().await, fixtures().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    record("form", &mut agent, &base, "Ada").await;
    let saved = save_all(&mut owner, &session, "form").await;
    // Only its click, replayed on the page as it stands.
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&saved.path).unwrap()).unwrap();
    let click = file["steps"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(click["step"], "click", "saved steps: {}", file["steps"]);
    file["steps"] = serde_json::json!([click]);
    file["variables"] = serde_json::json!([]);
    std::fs::write(
        Path::new(&saved.path).with_file_name("click.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();

    let tab = agent
        .open_tab(Some(&format!("{base}/replay-form.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap().content.text;
    // The page changes: a second "Save" appears.
    agent
        .click(&tab, &ref_named(&snap, "button", "Add another Save"))
        .await
        .unwrap();
    let report = owner
        .automation()
        .run_saved(
            &session,
            Some(&tab),
            "click",
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    let failed = report.failed.clone().unwrap();
    assert_eq!(failed.step, 1, "{report:?}");
    assert_eq!(failed.error.code, ErrorCode::AmbiguousMatch);
    assert_eq!(page_log(&mut agent, &tab).await, "", "nothing was clicked");
}

#[tokio::test]
async fn candidates_that_name_different_elements_stop_the_step_without_clicking() {
    let (service, base) = (journaling_service().await, fixtures().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let file = serde_json::json!({
        "version": 1, "name": "split",
        "source": {"session": "w1", "from": "a", "to": "b"},
        "variables": [], "secrets": [],
        "steps": [{"step": "click", "candidates": [
            {"test_id": "save"}, {"role": "button", "name": "Save all"}
        ]}]
    });
    let dir = service.state.path().join("state/workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("split.json"), serde_json::to_vec(&file).unwrap()).unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/replay-form.html")))
        .await
        .unwrap();
    let report = owner
        .automation()
        .run_saved(
            &session,
            Some(&tab),
            "split",
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    let failed = report.failed.clone().unwrap();
    assert_eq!(failed.error.code, ErrorCode::AmbiguousMatch, "{report:?}");
    assert!(failed.error.message.contains("disagree"), "{failed:?}");
    assert_eq!(page_log(&mut agent, &tab).await, "", "nothing was clicked");
}

/// A wizard whose pages share a Next test id at one URL: each saved step
/// waits for the next page's Next, not the one it just clicked, so no page's
/// button is clicked twice (#38).
#[tokio::test]
async fn a_wizard_replays_without_clicking_a_page_twice() {
    let (service, base) = (journaling_service().await, fixtures().await);
    let (mut owner, mut agent, session) = journaling(&service).await;
    let recorded = record("wizard", &mut agent, &base, "").await;
    assert_eq!(
        page_log(&mut agent, &recorded).await,
        "next:1;next:2;next:3;"
    );
    let saved = save_all(&mut owner, &session, "wizard").await;
    let file = std::fs::read_to_string(&saved.path).unwrap();
    assert!(file.contains(r#""another""#), "{file}");
    let tab = agent.open_tab(None).await.unwrap();
    let report = owner
        .automation()
        .run_saved(
            &session,
            Some(&tab),
            "wizard",
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    assert!(report.failed.is_none(), "{report:?}");
    assert_eq!(page_log(&mut agent, &tab).await, "next:1;next:2;next:3;");
}

#[tokio::test]
async fn a_test_id_the_engine_normalized_never_picks_the_twin() {
    let (service, base) = (journaling_service().await, fixtures().await);
    // Collapsed spacing, then a trimmed space.
    for (page, name) in [("replay-twins", "twins"), ("replay-twins-trim", "trim")] {
        let (mut owner, mut agent, session) = journaling(&service).await;
        let tab = agent.open_tab(None).await.unwrap();
        agent
            .navigate(&tab, &format!("{base}/{page}.html"))
            .await
            .unwrap();
        let snap = agent.snapshot(&tab).await.unwrap().content.text;
        agent
            .click(&tab, &ref_named(&snap, "button", "Item"))
            .await
            .unwrap();
        assert_eq!(page_log(&mut agent, &tab).await, "item-first;");
        let saved = save_all(&mut owner, &session, name).await;
        // The first button's id, cut, is the second one's id, so only the
        // ambiguous role and name remain.
        let file = std::fs::read_to_string(&saved.path).unwrap();
        assert!(!file.contains("test_id"), "{page}: {file}");

        let tab = agent.open_tab(None).await.unwrap();
        let report = owner
            .automation()
            .run_saved(
                &session,
                Some(&tab),
                name,
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        let failed = report.failed.clone().expect("the replay must stop");
        assert_eq!(
            failed.error.code,
            ErrorCode::AmbiguousMatch,
            "{page}: {report:?}"
        );
        assert_eq!(
            page_log(&mut agent, &tab).await,
            "",
            "{page}: nothing was clicked"
        );
    }
}

/// The reliability gate of #13: six flows on the fixture sites, each
/// recorded once and replayed ten times with other values; `drift` replays
/// on a page whose test id for the target changed since the recording. Every
/// clickable element logs its own id, and a replay passes when its log is
/// the expected sequence. At least 90% of the replays must pass and no click
/// may land on another element than the flow's own. Run with
/// `cargo test --locked -p clast-browser-service --test acceptance
/// reliability_of_saved_workflows -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "runs 60 replays in Chromium; run on demand"]
async fn reliability_of_saved_workflows() {
    let (service, base) = (journaling_service().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut passed, mut wrong, mut total) = (0, 0, 0);
    for flow in [
        "form", "order", "login", "decoys", "counter", "drift", "wizard",
    ] {
        // Each flow is its own session, so its journal holds only it.
        let session = agent_session(&mut owner, &service).await;
        let (mut agent, session) = (session.0, session.1);
        let note = if flow == "order" { "Large" } else { "recorded" };
        let recorded = record(flow, &mut agent, &base, note).await;
        let saved = save_all(&mut owner, &session, flow).await;
        if flow == "drift" {
            let file = std::fs::read_to_string(&saved.path).unwrap();
            assert!(file.contains("go-v1"), "the stale locator is saved: {file}");
        }
        println!(
            "{flow} recorded: {:?}",
            page_log(&mut agent, &recorded).await
        );
        if flow == "drift" {
            // The page ships a new test id for the target.
            let page = agent.open_tab(None).await.unwrap();
            agent
                .navigate(&page, &format!("{base}/replay-drift.html"))
                .await
                .unwrap();
            let snap = agent.snapshot(&page).await.unwrap().content.text;
            agent
                .click(&page, &ref_named(&snap, "button", "Upgrade"))
                .await
                .unwrap();
            agent.close_tab(&page).await.unwrap();
        }
        let (mut flow_passed, mut flow_wrong) = (0, 0);
        for n in 0..10 {
            let (vars, secrets, expected) = replay_values(flow, n);
            let tab = agent.open_tab(None).await.unwrap();
            let report = owner
                .automation()
                .run_saved(&session, Some(&tab), flow, vars, secrets)
                .await
                .unwrap();
            let log = page_log(&mut agent, &tab).await;
            // A log that is not (a start of) the expected sequence has a
            // click the flow never made.
            if !expected.starts_with(&log) {
                flow_wrong += 1;
            }
            if report.failed.is_none() && log == expected {
                flow_passed += 1;
            } else {
                println!(
                    "{flow} replay {n}: log {log:?}, expected {expected:?}, {:?}",
                    report.failed
                );
            }
            agent.close_tab(&tab).await.unwrap();
        }
        println!("reliability {flow}: {flow_passed}/10 passed, {flow_wrong} wrong clicks");
        passed += flow_passed;
        wrong += flow_wrong;
        total += 10;
    }
    println!("reliability total: {passed}/{total} passed, {wrong} wrong clicks");
    assert!(passed * 10 >= total * 9, "{passed}/{total} passed");
    assert_eq!(wrong, 0, "a click landed on another element");
}

/// A new workspace of `service`: its agent connection and session id.
async fn agent_session(owner: &mut Client, service: &Service) -> (Client, String) {
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    (agent, grant.workspace)
}

// #9: the owner watches an agent's headless tab live.

/// The frame `watch` sends next, or `None` when none comes within `wait`.
async fn frame_within(watch: &mut clast_browser_sdk::Watch, wait: Duration) -> Option<Vec<u8>> {
    match tokio::time::timeout(wait, watch.next()).await {
        Ok(frame) => Some(frame.unwrap().expect("the watch is open").image),
        Err(_) => None,
    }
}

/// The next frame of `watch` whose tab is at `url`, skipping others.
async fn frame_at(
    watch: &mut clast_browser_sdk::Watch,
    url: &str,
) -> clast_browser_sdk::WatchFrame {
    let mut seen = None;
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = watch.next().await.unwrap().expect("the watch is open");
            if frame.url.as_deref() == Some(url) {
                return frame;
            }
            seen = frame.url;
        }
    });
    found
        .await
        .unwrap_or_else(|_| panic!("no frame at {url}; the last was at {seen:?}"))
}

/// #1059: a window starts to watch a new tab as it sends the tab somewhere.
#[tokio::test]
async fn a_watch_that_starts_while_its_tab_navigates_gets_a_frame() {
    let (service, base) = (Service::start().await, fixtures().await);
    let owner = async || {
        let token = service.owner_token();
        Client::connect(&service.socket, &token).await.unwrap()
    };
    let (mut agent, session) = agent_session(&mut owner().await, &service).await;
    let tab = agent.open_tab(None).await.unwrap();
    for round in 0..30 {
        let page = ["counter.html", "form.html"][round % 2];
        let page = format!("{base}/{page}");
        let watcher = owner().await;
        // The start of the watch meets another part of the load each time.
        let start = async {
            tokio::time::sleep(Duration::from_millis(round as u64)).await;
            Watch::open(watcher, &session, &tab).await
        };
        let (loaded, watch) = tokio::join!(agent.navigate(&tab, &page), start);
        loaded.unwrap();
        let mut watch = watch.unwrap_or_else(|error| panic!("round {round}: {error}"));
        frame_at(&mut watch, &page).await;
    }
}

#[tokio::test]
async fn a_watcher_gets_a_frame_when_the_page_changes_and_none_while_it_is_still() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let button = ref_of(
        &agent.snapshot(&tab).await.unwrap().content.text,
        r#"button "Add one""#,
    );

    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let first = frame_within(&mut watch, Duration::from_secs(15))
        .await
        .expect("the first frame arrived");
    assert!(first.starts_with(b"\x89PNG"), "a PNG");
    // Whatever the page still paints after loading, then quiet.
    tokio::time::timeout(Duration::from_secs(15), async {
        while frame_within(&mut watch, Duration::from_secs(1))
            .await
            .is_some()
        {}
    })
    .await
    .expect("the page did not settle");
    assert!(
        frame_within(&mut watch, Duration::from_secs(5))
            .await
            .is_none(),
        "a still page sends no frames"
    );

    // The same tab: the agent keeps working in it while it is watched.
    agent.click(&tab, &button).await.unwrap();
    let changed = frame_within(&mut watch, Duration::from_secs(15))
        .await
        .expect("a frame after the change");
    assert_ne!(changed, first);

    // #234: a new address comes with a frame, though the page looks the same.
    let moved = format!("{base}/counter.html#part");
    agent.navigate(&tab, &moved).await.unwrap();
    frame_at(&mut watch, &moved).await;

    agent.close_tab(&tab).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match watch.next().await {
                Ok(Some(_)) => continue,
                other => return other,
            }
        }
    })
    .await
    .expect("the watch ends with its tab");
    assert_eq!(ended.unwrap_err().code(), Some(ErrorCode::UnknownTab));
}

/// #529: the person watching sees their note markers, an agent's screenshot
/// of the same page does not, and hiding them there leaves the watch quiet.
#[tokio::test]
async fn a_watch_shows_the_note_markers_an_agents_screenshot_leaves_out() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let snap = agent.snapshot(&tab).await.unwrap();
    let button = ref_of(&snap.content.text, r#"button "Add one""#);
    let note = agent
        .notes()
        .create_note(&tab, &button, snap.revision, "Bigger", false)
        .await
        .unwrap()
        .note;
    let clean = decode(&agent.screenshot(&tab).await.unwrap().png);
    let watch = async || {
        let watcher = Client::connect(&service.socket, &service.owner_token())
            .await
            .unwrap();
        Watch::open(watcher, &session, &tab).await.unwrap()
    };
    let mut watching = watch().await;
    let marked = async |watch: &mut Watch| {
        tokio::time::timeout(Duration::from_secs(15), async {
            while decode(&watch.next().await.unwrap().unwrap().image) == clean {}
        })
        .await
        .expect("the watch shows the marker");
    };

    let placed = agent
        .notes()
        .set_note_markers(&tab, std::slice::from_ref(&note))
        .await
        .unwrap();
    assert_eq!(placed.drawn, [note]);
    marked(&mut watching).await;
    let mut late = watch().await;
    let first = late.next().await.unwrap().unwrap().image;
    assert!(
        decode(&first) != clean,
        "a new watch starts with the marker"
    );

    let shot = agent.screenshot(&tab).await.unwrap().png;
    assert!(
        decode(&shot) == clean,
        "an agent's screenshot has no marker"
    );
    // The hiding may paint. The frames that causes still end.
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(frame) = frame_within(&mut watching, Duration::from_secs(1)).await {
            assert!(decode(&frame) != clean, "a frame lost the marker");
        }
    })
    .await
    .expect("the watch settles after a screenshot");
}

#[tokio::test]
async fn only_the_owner_watches_and_hanging_up_lets_the_session_settle() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--session-settle-after", "500ms"]);
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let session = grant.workspace.clone();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();

    for token in [&grant.token, &grant.host_token] {
        let other = Client::connect(&service.socket, token).await.unwrap();
        let refused = Watch::open(other, &session, &tab).await.err().unwrap();
        assert_eq!(refused.code(), Some(ErrorCode::Forbidden));
    }
    let hosted = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Hosted))
        .await
        .unwrap();
    let caps = ["open", "screenshot"];
    let _app =
        clast_browser_sdk::host::Host::connect(&service.socket, &hosted.host_token, "app", &caps)
            .await
            .unwrap();
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let refused = Watch::open(watcher, &hosted.workspace, &tab)
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let refused = Watch::open(watcher, &session, &Tab("t999".into()))
        .await
        .err();
    assert_eq!(refused.unwrap().code(), Some(ErrorCode::UnknownTab));

    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let watch = Watch::open(watcher, &session, &tab).await.unwrap();
    drop(agent);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let state = session_state(&mut owner, &session).await;
    assert_eq!(state, SessionState::Active, "watched: held");

    drop(watch);
    let deadline = Instant::now() + Duration::from_secs(10);
    while session_state(&mut owner, &session).await != SessionState::Settled {
        assert!(
            Instant::now() < deadline,
            "the unwatched session never settled"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn session_state(owner: &mut Client, id: &str) -> SessionState {
    let all = owner.browser().list_sessions().await.unwrap();
    all.into_iter().find(|s| s.id == id).unwrap().state
}

// #10: the person drives a watched tab.

/// The next frame of `watch` in `format`, skipping others.
async fn frame_as(
    watch: &mut clast_browser_sdk::Watch,
    format: clast_browser_sdk::FrameFormat,
) -> clast_browser_sdk::WatchFrame {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = watch.next().await.unwrap().expect("the watch is open");
            if frame.format == format {
                return frame;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {format:?} frame in time"))
}

#[tokio::test]
async fn a_person_types_into_a_watched_tab_and_submits_its_form() {
    use clast_browser_sdk::{DriveInput, FrameFormat};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = format!("{base}/drive-form.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let still = frame_as(&mut watch, FrameFormat::Png).await;
    let [width, height] = still.css_size.expect("the viewport size");
    assert!(width > 200.0 && height > 200.0, "{width}x{height}");

    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    // The query field spans 20..220 x 40..70 CSS px.
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text {
            text: "hello worldd".into(),
        },
        DriveInput::Key {
            key: "Backspace".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let streamed = frame_as(&mut watch, FrameFormat::Jpeg).await;
    assert!(streamed.image.starts_with(b"\xff\xd8"), "a JPEG");
    assert_eq!(streamed.css_size, Some([width, height]));
    let refused = agent.navigate(&tab, &page).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));

    let enter = DriveInput::Key {
        key: "Enter".into(),
    };
    driver.browser().drive(&session, &tab, enter).await.unwrap();
    let submitted = format!("{page}?q=hello+world&pick=One&day=");
    let deadline = Instant::now() + Duration::from_secs(5);
    while agent.tab_info(&tab).await.unwrap().url != submitted {
        assert!(Instant::now() < deadline, "the form was not submitted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // #234: the person sees which page they are on while they drive.
    let streamed = frame_at(&mut watch, &submitted).await;
    assert_eq!(streamed.format, FrameFormat::Jpeg);

    driver.browser().drive_end(&session, &tab).await.unwrap();
    frame_as(&mut watch, FrameFormat::Png).await;
    agent.navigate(&tab, &page).await.unwrap();
}

/// The pixel size of a JPEG, read from its start-of-frame marker.
fn jpeg_size(jpeg: &[u8]) -> [f64; 2] {
    let mut at = 2;
    while at + 9 < jpeg.len() {
        let marker = jpeg[at + 1];
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            let word = |i: usize| f64::from(u16::from_be_bytes([jpeg[at + i], jpeg[at + i + 1]]));
            return [word(7), word(5)];
        }
        at += 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
    }
    panic!("no frame header in the JPEG");
}

/// A person's press at `from`, moves in steps, as a mouse reports them,
/// and release at `to`.
async fn drag(driver: &mut Client, session: &str, tab: &Tab, from: [f64; 2], to: [f64; 2]) {
    use clast_browser_sdk::DriveInput;
    let mut inputs = vec![DriveInput::Down {
        x: from[0],
        y: from[1],
        count: 1,
    }];
    for step in 1..=8 {
        let t = f64::from(step) / 8.0;
        inputs.push(DriveInput::Move {
            x: from[0] + (to[0] - from[0]) * t,
            y: from[1] + (to[1] - from[1]) * t,
            pressed: true,
        });
    }
    inputs.push(DriveInput::Up {
        x: to[0],
        y: to[1],
        count: 1,
    });
    for input in inputs {
        driver.browser().drive(session, tab, input).await.unwrap();
    }
}

// #15: a person drags in a watched tab: an HTML5 draggable is dropped on its
// zone and a pointer-captured knob follows the pointer, each as one press,
// moves and a release; a hover reports the cursor; the frames are at 2x.
#[tokio::test]
async fn a_person_drags_in_a_watched_tab_and_the_frames_are_sharp() {
    use clast_browser_sdk::{DriveInput, FrameFormat};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/drive-pointer.html")))
        .await
        .unwrap();
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let still = tokio::time::timeout(Duration::from_secs(15), watch.next())
        .await
        .expect("no initial frame")
        .unwrap()
        .expect("the watch is open");
    assert_eq!(still.format, FrameFormat::Png);
    let css = still.css_size.expect("the viewport size");

    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    // The card spans 20..100 x 20..60, its zone 200..320 x 20..100; the
    // knob 20..60 x 120..160 moves by (+60, +10).
    drag(&mut driver, &session, &tab, [60.0, 40.0], [260.0, 60.0]).await;
    // The display's density follows the first gesture, as the shell sends
    // it, so that gesture lands on the layout it was aimed at.
    let retina = DriveInput::Scale { scale: 2.0 };
    driver
        .browser()
        .drive(&session, &tab, retina)
        .await
        .unwrap();
    drag(&mut driver, &session, &tab, [40.0, 140.0], [100.0, 150.0]).await;
    let log = pointer_log(&mut agent, &tab).await;
    assert_eq!(log, "dragstart | dropped card | knob 80px,130px");

    // Streamed frames come at 2x pixels once the button is up, and the
    // viewport's CSS size is what it was.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let streamed = watch.next().await.unwrap().expect("the watch is open");
            if streamed.format == FrameFormat::Jpeg {
                assert_eq!(streamed.css_size, Some(css));
                if jpeg_size(&streamed.image) == [css[0] * 2.0, css[1] * 2.0] {
                    break;
                }
            }
        }
    })
    .await
    .expect("no JPEG frame at 2x");

    // The cursor over a link, a field, a plain box and the page's own.
    let mut cursors = Vec::new();
    for at in [
        [30.0, 212.0],
        [100.0, 252.0],
        [100.0, 292.0],
        [100.0, 332.0],
    ] {
        cursors.push(
            driver
                .browser()
                .drive_hover(&session, &tab, at)
                .await
                .unwrap(),
        );
    }
    assert_eq!(cursors, ["pointer", "text", "default", "crosshair"]);
    driver.browser().drive_end(&session, &tab).await.unwrap();
}

/// The popup fixture's event log, without its `log:` prefix.
async fn popup_log(agent: &mut Client, tab: &Tab) -> String {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let line = text.lines().find(|l| l.contains("\"log:")).unwrap();
    let log = line.split_once("log:").unwrap().1;
    log.trim_end_matches('"').trim().to_owned()
}

/// #15: a `<select>`, a date input and a color input in a driven tab can
/// be changed. Chromium draws their popups in no frame: the select's press
/// answers its menu and the person's choice is set through the page, the
/// date field takes typed digits, and the color input's click answers its
/// picker.
#[tokio::test]
async fn a_person_changes_a_select_a_date_and_a_color_in_a_watched_tab() {
    use clast_browser_sdk::{DriveInput, Popup};
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/drive-popups.html")))
        .await
        .unwrap();
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    frame_as(&mut watch, clast_browser_sdk::FrameFormat::Png).await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let press = |x, y| DriveInput::Down { x, y, count: 1 };
    let release = |x, y| DriveInput::Up { x, y, count: 1 };

    // The select: its menu, then the person's pick.
    let menu = driver
        .browser()
        .drive_popups(&session, &tab, press(100.0, 35.0))
        .await;
    let Some(Popup::Select {
        id,
        options,
        selected,
        ..
    }) = menu.unwrap()
    else {
        panic!("a press on the select answers its menu");
    };
    // Its hidden options are left out.
    assert_eq!((options.len(), selected), (5, Some(2)));
    assert_eq!((options[2].index, options[2].label.as_str()), (3, "Lemon"));
    let up = driver
        .browser()
        .drive_popups(&session, &tab, release(100.0, 35.0))
        .await;
    assert_eq!(up.unwrap(), None);
    let pick = DriveInput::Choose {
        popup: id,
        index: 3,
    };
    driver.browser().drive(&session, &tab, pick).await.unwrap();
    let log = popup_log(&mut agent, &tab).await;
    assert!(log.ends_with("s:input=lemon s:change=lemon"), "{log}");

    // The date: its first part, then typed digits (day and month are 01).
    for input in [press(550.0, 35.0), release(550.0, 35.0)] {
        let answered = driver.browser().drive_popups(&session, &tab, input).await;
        assert_eq!(answered.unwrap(), None);
    }
    for digit in "01012026".chars() {
        let text = DriveInput::Text {
            text: digit.to_string(),
        };
        driver
            .browser()
            .drive_popups(&session, &tab, text)
            .await
            .unwrap();
    }
    let log = popup_log(&mut agent, &tab).await;
    assert!(
        log.ends_with("d:input=2026-01-01 d:change=2026-01-01"),
        "{log}"
    );

    // The color: the click answers the picker, a color sets the input.
    driver
        .browser()
        .drive_popups(&session, &tab, press(50.0, 315.0))
        .await
        .unwrap();
    let picker = driver
        .browser()
        .drive_popups(&session, &tab, release(50.0, 315.0))
        .await;
    let Some(Popup::Color { id, value, .. }) = picker.unwrap() else {
        panic!("a click on the color input answers its picker");
    };
    assert_eq!(value, "#000000");
    let color = DriveInput::Color {
        popup: id,
        value: "#336699".into(),
    };
    driver.browser().drive(&session, &tab, color).await.unwrap();
    let log = popup_log(&mut agent, &tab).await;
    assert!(log.ends_with("c:input=#336699 c:change=#336699"), "{log}");
    driver.browser().drive_end(&session, &tab).await.unwrap();
}

/// Waits until `tab` shows `url`, the form's submission.
async fn until_url(agent: &mut Client, tab: &Tab, url: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = agent.tab_info(tab).await.unwrap().url;
        if now == url {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the form was not submitted: {now}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// #14: the shell's input path sends what macOS's input method reports for a
// German layout: ü and ß as keys of their own, the dead ^ as a composition
// that the next key commits.
#[tokio::test]
async fn german_typing_with_a_dead_key_gives_the_exact_text_and_submits() {
    use clast_browser_sdk::DriveInput;
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = format!("{base}/drive-form.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let text = |t: &str| DriveInput::Text { text: t.into() };
    let mut inputs = vec![DriveInput::Click {
        x: 120.0,
        y: 55.0,
        count: 1,
        extend: false,
    }];
    inputs.extend(["G", "r", "ü", "ß", "e", " "].map(text));
    inputs.push(DriveInput::Compose {
        text: "^".into(),
        selection: None,
    });
    for input in inputs {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    // The composition shows in the field before anything commits it.
    let shown = snapshot_with(&mut agent, &tab, r#"textbox "Query""#).await;
    assert!(
        shown.contains(r#"textbox "Query" [ref=e1]: "Grüße ^""#),
        "the dead key's accent did not show as a composition:\n{shown}"
    );
    for input in [
        text("^ä"),
        DriveInput::Key {
            key: "Enter".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let submitted = format!("{page}?q=Gr%C3%BC%C3%9Fe+%5E%C3%A4&pick=One&day=");
    until_url(&mut agent, &tab, &submitted).await;
}

#[tokio::test]
async fn select_all_copy_cut_and_paste_in_a_driven_field() {
    use clast_browser_sdk::DriveInput;
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = format!("{base}/drive-form.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text {
            text: "copy me".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let copied = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(copied, "", "nothing is selected yet");
    let select_all = DriveInput::Key {
        key: "Mod+A".into(),
    };
    driver
        .browser()
        .drive(&session, &tab, select_all)
        .await
        .unwrap();
    let copied = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(copied, "copy me");
    let cut = driver
        .browser()
        .drive_copy(&session, &tab, true)
        .await
        .unwrap();
    assert_eq!(cut, "copy me");
    let paste = DriveInput::Paste {
        text: "pasted text".into(),
    };
    driver.browser().drive(&session, &tab, paste).await.unwrap();
    let enter = DriveInput::Key {
        key: "Enter".into(),
    };
    driver.browser().drive(&session, &tab, enter).await.unwrap();
    // The cut emptied the field: only the pasted text is submitted.
    let submitted = format!("{page}?q=pasted+text&pick=One&day=");
    until_url(&mut agent, &tab, &submitted).await;
}

#[tokio::test]
async fn copy_and_cut_read_the_field_focused_inside_a_frame() {
    use clast_browser_sdk::DriveInput;
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = format!("{base}/drive-frame.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    // The frame's document loads after the parent's.
    snapshot_with(&mut agent, &tab, "Query").await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    // The frame sits at the page's corner: its query field spans
    // 20..220 x 40..70 CSS px of the page too.
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text {
            text: "framed".into(),
        },
        DriveInput::Key {
            key: "Mod+A".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let copied = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(copied, "framed");
    let cut = driver
        .browser()
        .drive_copy(&session, &tab, true)
        .await
        .unwrap();
    assert_eq!(cut, "framed");
    let after = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(after, "", "the cut emptied the framed field");

    // The second frame's field (300 px lower) handles the paste event
    // itself: it gets the event, cancels it and pastes upper case.
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 355.0,
            count: 1,
            extend: false,
        },
        DriveInput::Paste {
            text: "shout".into(),
        },
        DriveInput::Key {
            key: "Mod+A".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let pasted = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(pasted, "SHOUT", "the framed field's paste handler ran");
}

/// Hand back after a paste cancels any composition still open, and the
/// cancel leaves committed, selected text alone when none is.
#[tokio::test]
async fn hand_back_after_a_paste_keeps_the_committed_text() {
    use clast_browser_sdk::DriveInput;
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = format!("{base}/drive-form.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text { text: "ab".into() },
        DriveInput::Compose {
            text: "^".into(),
            selection: None,
        },
        DriveInput::Paste { text: "x".into() },
        DriveInput::Key {
            key: "Mod+A".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    driver.browser().drive_end(&session, &tab).await.unwrap();
    let shown = snapshot_with(&mut agent, &tab, r#"textbox "Query""#).await;
    assert!(
        shown.contains(r#"textbox "Query" [ref=e1]: "abx""#),
        "the hand back's cancel changed committed text:\n{shown}"
    );

    // A composition still open at Hand back is cancelled: the agent gets
    // only the committed text.
    let fresh = agent.open_tab(Some(&page)).await.unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text { text: "ok".into() },
        DriveInput::Compose {
            text: "^".into(),
            selection: None,
        },
    ] {
        driver
            .browser()
            .drive(&session, &fresh, input)
            .await
            .unwrap();
    }
    driver.browser().drive_end(&session, &fresh).await.unwrap();
    let shown = snapshot_with(&mut agent, &fresh, r#"textbox "Query""#).await;
    assert!(
        shown.contains(r#"textbox "Query" [ref=e1]: "ok""#),
        "the open composition outlived the hand back:\n{shown}"
    );
}

/// A composition open when the page shows a dialog is still cancelled at
/// Hand back, once the dialog is answered.
#[tokio::test]
async fn a_dialog_defers_the_hand_back_cancel_without_dropping_it() {
    use clast_browser_sdk::DriveInput;
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = "data:text/html,<body style='margin:0'><input aria-label=Field \
                style='position:absolute;left:20px;top:40px;width:200px;height:30px' \
                onmousemove=\"if(this.value.endsWith('^'))alert('hold')\">";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text { text: "ok".into() },
        DriveInput::Compose {
            text: "^".into(),
            selection: None,
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    // A later pointer move opens the alert while the composition shows, so
    // it never opens during the composing call (#266); Hand back meanwhile.
    let hover = DriveInput::Move {
        x: 130.0,
        y: 55.0,
        pressed: false,
    };
    let opened = driver
        .browser()
        .drive(&session, &tab, hover)
        .await
        .unwrap_err();
    assert_eq!(opened.code(), Some(ErrorCode::DialogOpen), "{opened:?}");
    driver.browser().drive_end(&session, &tab).await.unwrap();
    // Answering proves the dialog was open through the hand back.
    agent.answer_dialog(&tab, true, None).await.unwrap();
    let shown = snapshot_with(&mut agent, &tab, r#"textbox "Field" [ref=e1]: "ok""#).await;
    assert!(
        shown.contains(r#"textbox "Field" [ref=e1]: "ok""#),
        "the composition outlived the dialog and the hand back:\n{shown}"
    );
}

#[tokio::test]
async fn watched_dialogs_redact_typed_secrets_for_the_window_owner() {
    let service = Service::start().await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut driver, &service).await;
    let tab = agent
        .open_tab(Some(
            "data:text/html,<input oninput=\"prompt('Echo: '+this.value, this.value)\">",
        ))
        .await
        .unwrap();
    let report = agent
        .automation()
        .workflow_with_secrets(
            &tab,
            [Step::Fill {
                target: Target::Selector("input".into()),
                text: Text::Secret("value".into()),
            }],
            [(
                "value".into(),
                SecretValue("fictional-private-value".into()),
            )]
            .into(),
        )
        .await
        .unwrap();
    assert_eq!(report.failed.unwrap().error.code, ErrorCode::DialogOpen);
    let watched = driver
        .browser()
        .watched_dialog(&session, &tab)
        .await
        .unwrap();
    let dialog = watched.dialog.unwrap().dialog;
    assert_eq!(dialog.message.text, "Echo: [secret]");
    assert_eq!(dialog.default_prompt.unwrap().text, "[secret]");
}

#[tokio::test]
async fn answering_a_watched_dialog_does_not_wait_for_busy_page_input() {
    use clast_browser_sdk::DriveInput;

    let service = Service::start().await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut driver, &service).await;
    let tab = agent
        .open_tab(Some(
            "data:text/html,<body style='margin:0'>\
             <button style='width:120px;height:40px' onmousedown=\"alert('held');\
             const until=performance.now()+4000;while(performance.now()<until){}\">Hold</button>\
             <p id='log'></p><script>document.onmouseup=()=>log.append('released; ')</script>",
        ))
        .await
        .unwrap();
    agent.snapshot(&tab).await.unwrap();
    let pressed = driver
        .browser()
        .drive(
            &session,
            &tab,
            DriveInput::Down {
                x: 60.0,
                y: 20.0,
                count: 1,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(pressed.code(), Some(ErrorCode::DialogOpen));
    let open = driver
        .browser()
        .watched_dialog(&session, &tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    let answer = tokio::time::timeout(
        Duration::from_secs(3),
        driver
            .browser()
            .answer_watched_dialog(&session, &tab, open.id, true, None),
    )
    .await
    .expect("answer waited for busy page input")
    .unwrap();
    assert!(answer.driving && answer.dialog.is_none());
    // Poll again while cleanup owns the release, then hand the tab back.
    let polled = tokio::time::timeout(
        Duration::from_secs(2),
        driver.browser().watched_dialog(&session, &tab),
    )
    .await
    .expect("poll waited for busy page input")
    .unwrap();
    assert!(polled.driving);
    driver.browser().drive_end(&session, &tab).await.unwrap();
    let page = snapshot_with(&mut agent, &tab, "released;").await;
    assert_eq!(page.matches("released;").count(), 1, "{page}");
}

#[tokio::test]
async fn a_right_click_reaches_the_watched_page_and_releases_after_a_dialog() {
    use clast_browser_sdk::DriveInput;

    let service = Service::start().await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut driver, &service).await;
    let tab = agent
        .open_tab(Some(
            "data:text/html,<body style='margin:0'>\
             <div style='display:flex'>\
             <button id='plain' style='width:120px;height:40px'>Plain</button>\
             <button id='dialog' style='width:120px;height:40px'>Dialog</button>\
             </div><input aria-label='Message'><p id='log'></p><script>\
             document.addEventListener('compositionend', e => log.append('committed-'+e.data+' '));\
             for (const type of ['mousedown', 'mouseup', 'contextmenu', 'click']) {\
               document.addEventListener(type, e => {\
                 log.append(e.target.id+'-'+type+'-'+e.button+'-'+e.buttons+' ');\
                 if (type === 'contextmenu' && e.target.id === 'dialog') {\
                   e.preventDefault(); alert('From right click');\
                 }\
               });\
             }\
             </script>",
        ))
        .await
        .unwrap();
    agent.snapshot(&tab).await.unwrap();
    assert!(
        driver
            .browser()
            .watched_dialog(&session, &tab)
            .await
            .unwrap()
            .right_click
    );
    let right = |x| DriveInput::RightClick { x, y: 20.0 };
    let left = |y| DriveInput::Click {
        x: 60.0,
        y,
        count: 1,
        extend: false,
    };
    driver
        .browser()
        .drive(&session, &tab, left(50.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(
            &session,
            &tab,
            DriveInput::Compose {
                text: "é".into(),
                selection: None,
            },
        )
        .await
        .unwrap();
    driver
        .browser()
        .drive(&session, &tab, right(60.0))
        .await
        .unwrap();
    let page = snapshot_with(&mut agent, &tab, "committed-é").await;
    assert!(page.contains(r#"textbox "Message""#), "{page}");
    // The Plain button has no custom menu. The following left click
    // reaches it even though the listener did not cancel contextmenu.
    driver
        .browser()
        .drive(&session, &tab, left(20.0))
        .await
        .unwrap();
    snapshot_with(&mut agent, &tab, "plain-click-0-0").await;

    let opened = driver
        .browser()
        .drive(&session, &tab, right(180.0))
        .await
        .unwrap_err();
    assert_eq!(opened.code(), Some(ErrorCode::DialogOpen));
    let open = driver
        .browser()
        .watched_dialog(&session, &tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    assert_eq!(open.dialog.message.text, "From right click");
    let refused = driver
        .browser()
        .drive(&session, &tab, right(60.0))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen));
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, open.id, true, None)
        .await
        .unwrap();
    driver
        .browser()
        .drive(&session, &tab, left(20.0))
        .await
        .unwrap();
    driver.browser().drive_end(&session, &tab).await.unwrap();
    let page = snapshot_with(&mut agent, &tab, "dialog-mouseup-2-0").await;
    assert_eq!(page.matches("plain-click-0-0").count(), 2, "{page}");
    for target in ["plain", "dialog"] {
        let down = format!("{target}-mousedown-2-2");
        let up = format!("{target}-mouseup-2-0");
        let menu = format!("{target}-contextmenu-2-");
        assert_eq!(page.matches(&down).count(), 1, "{page}");
        assert_eq!(page.matches(&up).count(), 1, "{page}");
        assert_eq!(page.matches(&menu).count(), 1, "{page}");
        assert!(!page.contains(&format!("{target}-click-2-")), "{page}");
        assert!(page.find(&down) < page.find(&up), "{page}");
        if cfg!(target_os = "linux") {
            let menu = format!("{menu}2");
            let menu = page.find(&menu).unwrap_or_else(|| panic!("{page}"));
            assert!(
                page.find(&down).unwrap() < menu && menu < page.find(&up).unwrap(),
                "{page}"
            );
        }
    }
    agent.press(&tab, None, "Tab").await.unwrap();
}

#[tokio::test]
async fn a_watched_dialog_does_not_duplicate_a_pointer_release() {
    use clast_browser_sdk::DriveInput;

    let service = Service::start().await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut driver, &service).await;
    let tab = agent
        .open_tab(Some(
            "data:text/html,<body style='margin:0;width:100vw;height:100vh'>\
             <button style='width:120px;height:40px' onclick=\"alert('on click')\">Click</button>\
             <button style='width:120px;height:40px' onmousedown=\"alert('on down')\">Down</button>\
             <p id='log'></p><script>\
             document.onmouseup=e=>log.append('up at '+e.clientX+'; ');\
             document.onmousemove=e=>{if(e.clientX===-1)log.append('move away; ')};\
             </script>",
        ))
        .await
        .unwrap();
    agent.snapshot(&tab).await.unwrap();

    let down = |x| DriveInput::Down {
        x,
        y: 20.0,
        count: 1,
    };
    let up = |x| DriveInput::Up {
        x,
        y: 20.0,
        count: 1,
    };
    driver
        .browser()
        .drive(&session, &tab, down(60.0))
        .await
        .unwrap();
    let opened = driver
        .browser()
        .drive(&session, &tab, up(60.0))
        .await
        .unwrap_err();
    assert_eq!(opened.code(), Some(ErrorCode::DialogOpen));
    let open = driver
        .browser()
        .watched_dialog(&session, &tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    assert_eq!(open.dialog.message.text, "on click");
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, open.id, true, None)
        .await
        .unwrap();
    let page = snapshot_with(&mut agent, &tab, "up at 60").await;
    assert_eq!(page.matches("up at ").count(), 1, "{page}");
    assert!(!page.contains("move away"), "{page}");
    agent.screenshot(&tab).await.expect("no button stays held");

    let opened = driver
        .browser()
        .drive(&session, &tab, down(180.0))
        .await
        .unwrap_err();
    assert_eq!(opened.code(), Some(ErrorCode::DialogOpen));
    // The release is requested while Chromium is blocked by the dialog.
    driver
        .browser()
        .drive(&session, &tab, up(180.0))
        .await
        .unwrap();
    let open = driver
        .browser()
        .watched_dialog(&session, &tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    assert_eq!(open.dialog.message.text, "on down");
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, open.id, true, None)
        .await
        .unwrap();
    let page = snapshot_with(&mut agent, &tab, "up at 180").await;
    assert!(page.contains("up at 180"), "{page}");
    assert_eq!(page.matches("up at ").count(), 2, "{page}");
    assert!(!page.contains("move away"), "{page}");

    let opened = driver
        .browser()
        .drive(&session, &tab, down(180.0))
        .await
        .unwrap_err();
    assert_eq!(opened.code(), Some(ErrorCode::DialogOpen));
    let open = driver
        .browser()
        .watched_dialog(&session, &tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    // This time the poll already took responsibility for the release.
    driver
        .browser()
        .drive(&session, &tab, up(180.0))
        .await
        .unwrap();
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, open.id, true, None)
        .await
        .unwrap();
    let page = snapshot_with(&mut agent, &tab, "up at -1").await;
    assert!(page.contains("up at -1"), "{page}");
    assert_eq!(page.matches("up at ").count(), 3, "{page}");

    // A late drag segment must not press again what the cleanup released.
    let held = DriveInput::Move {
        x: 200.0,
        y: 20.0,
        pressed: true,
    };
    driver.browser().drive(&session, &tab, held).await.unwrap();
    driver
        .browser()
        .drive(&session, &tab, up(200.0))
        .await
        .unwrap();
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    assert_eq!(page.matches("up at ").count(), 3, "{page}");
}

#[tokio::test]
async fn watched_dialogs_follow_chromium_and_release_interrupted_input() {
    use clast_browser_sdk::{DriveInput, WatchedDialog};

    async fn wait_for_dialog(driver: &mut Client, session: &str, tab: &Tab) -> WatchedDialog {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(dialog) = driver
                    .browser()
                    .watched_dialog(session, tab)
                    .await
                    .unwrap()
                    .dialog
                {
                    return dialog;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the page opened a dialog")
    }

    let service = Service::start().await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut driver, &service).await;
    let tab = agent.open_tab(Some(
        "data:text/html;charset=utf-8,<body style='margin:0'>\
         <button onclick=\"setTimeout(()=>result.textContent=prompt('Type a name', 'Grüße'), 100)\">Timer</button>\
         <button style='position:absolute;left:40px;top:80px;width:120px;height:40px' \
          onmousedown=\"pointer.textContent='Mouse held';confirm('Same question');confirm('Same question');result.textContent='Both answered'\">Drag</button>\
         <button style='position:absolute;left:40px;top:160px;width:120px;height:40px' \
          onmousedown=\"pointer.textContent='Mouse held';alert('Hand back');result.textContent='Agent answered'\">Hand back</button>\
         <input aria-label='Field'><p id='result'></p><p id='pointer'></p>\
         <script>document.onmouseup=()=>pointer.textContent='Mouse released'</script>",
    )).await.unwrap();
    let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
    agent
        .click(&tab, &ref_of(&snapshot, "button \"Timer\""))
        .await
        .unwrap();
    let prompt = wait_for_dialog(&mut driver, &session, &tab).await;
    assert_eq!(prompt.dialog.kind, DialogKind::Prompt);
    assert_eq!(prompt.dialog.default_prompt.unwrap().text, "Grüße");
    driver
        .browser()
        .drive(
            &session,
            &tab,
            DriveInput::Compose {
                text: String::new(),
                selection: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        agent
            .answer_dialog(&tab, false, None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::UnderHumanControl)
    );
    assert_eq!(
        driver
            .browser()
            .drive(
                &session,
                &tab,
                DriveInput::Key {
                    key: "Enter".into()
                }
            )
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::DialogOpen)
    );
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, prompt.id, true, Some("Äpfel".into()))
        .await
        .unwrap();
    assert!(
        snapshot_with(&mut agent, &tab, "Äpfel")
            .await
            .contains("Äpfel")
    );

    let down = DriveInput::Down {
        x: 100.0,
        y: 100.0,
        count: 1,
    };
    assert_eq!(
        driver
            .browser()
            .drive(&session, &tab, down)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::DialogOpen)
    );
    let first = wait_for_dialog(&mut driver, &session, &tab).await;
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, first.id, false, None)
        .await
        .unwrap();
    let second = wait_for_dialog(&mut driver, &session, &tab).await;
    assert_ne!(first.id, second.id);
    assert_eq!(
        driver
            .browser()
            .answer_watched_dialog(&session, &tab, first.id, true, None)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::NoDialog)
    );
    driver
        .browser()
        .answer_watched_dialog(&session, &tab, second.id, true, None)
        .await
        .unwrap();
    assert!(
        snapshot_with(&mut agent, &tab, "Both answered")
            .await
            .contains("Both answered")
    );
    let down = DriveInput::Down {
        x: 100.0,
        y: 180.0,
        count: 1,
    };
    assert_eq!(
        driver
            .browser()
            .drive(&session, &tab, down)
            .await
            .unwrap_err()
            .code(),
        Some(ErrorCode::DialogOpen)
    );
    assert_eq!(
        wait_for_dialog(&mut driver, &session, &tab)
            .await
            .dialog
            .kind,
        DialogKind::Alert
    );
    driver.browser().drive_end(&session, &tab).await.unwrap();
    agent.answer_dialog(&tab, true, None).await.unwrap();
    assert!(
        driver
            .browser()
            .watched_dialog(&session, &tab)
            .await
            .unwrap()
            .dialog
            .is_none()
    );
    let snapshot = snapshot_with(&mut agent, &tab, "Mouse released").await;
    assert!(snapshot.contains("Mouse released"), "{snapshot}");
    assert!(snapshot.contains("Agent answered"), "{snapshot}");
    let field = ref_of(&snapshot, "textbox \"Field\"");
    agent
        .fill(&tab, &field, "back with the agent")
        .await
        .unwrap();
    let restored = snapshot_with(&mut agent, &tab, "back with the agent").await;
    assert!(restored.contains("back with the agent"), "{restored}");
}

/// A dialog the first composition step opens does not lose the
/// composition: it was applied, so Hand back still cancels it once the
/// dialog is answered (#84).
#[tokio::test]
async fn a_composition_whose_first_step_opens_a_dialog_is_cancelled_at_hand_back() {
    use clast_browser_sdk::DriveInput;
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = "data:text/html,<body style='margin:0'><input aria-label=Field \
                style='position:absolute;left:20px;top:40px;width:200px;height:30px' \
                oninput=\"if(this.value.endsWith('^'))alert('hold')\">";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text { text: "ok".into() },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let compose = DriveInput::Compose {
        text: "^".into(),
        selection: None,
    };
    let opened = driver
        .browser()
        .drive(&session, &tab, compose)
        .await
        .unwrap_err();
    assert_eq!(opened.code(), Some(ErrorCode::DialogOpen), "{opened:?}");
    driver.browser().drive_end(&session, &tab).await.unwrap();
    agent.answer_dialog(&tab, true, None).await.unwrap();
    let shown = snapshot_with(&mut agent, &tab, r#"textbox "Field" [ref=e1]: "ok""#).await;
    assert!(
        shown.contains(r#"textbox "Field" [ref=e1]: "ok""#),
        "the agent inherited the composition:\n{shown}"
    );
}

/// An input method's selected segment shows as the field's selection
/// within the composition (#84).
#[tokio::test]
async fn a_composition_shows_the_input_method_selected_segment() {
    use clast_browser_sdk::DriveInput;
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = "data:text/html,<body style='margin:0'><input aria-label=Field \
                style='position:absolute;left:20px;top:40px;width:200px;height:30px'>\
                <p id=o style='margin-top:100px'></p><script>setInterval(()=>{\
                const f=document.querySelector('input');\
                o.textContent='selected '+f.selectionStart+' to '+f.selectionEnd},20)</script>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text { text: "ok".into() },
        DriveInput::Compose {
            text: "日本語".into(),
            selection: Some([1, 3]),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let shown = snapshot_with(&mut agent, &tab, "selected 3 to 5").await;
    assert!(
        shown.contains("selected 3 to 5") && shown.contains("ok日本語"),
        "the segment after the first character is not selected:\n{shown}"
    );
    // Without a selection the caret is at the composition's end.
    let compose = DriveInput::Compose {
        text: "日本語".into(),
        selection: None,
    };
    driver
        .browser()
        .drive(&session, &tab, compose)
        .await
        .unwrap();
    let shown = snapshot_with(&mut agent, &tab, "selected 5 to 5").await;
    assert!(shown.contains("selected 5 to 5"), "{shown}");
}

/// An editor that keeps its own selection answers the copy and cut events
/// itself: its `text/plain` is what reaches the clipboard, and a cut it
/// handled deletes nothing (#84).
#[tokio::test]
async fn copy_and_cut_take_what_the_page_handler_set() {
    use clast_browser_sdk::DriveInput;
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = "data:text/html,<body style='margin:0'><div tabindex=0 role=textbox \
                contenteditable aria-label=Editor \
                style='position:absolute;left:20px;top:40px;width:200px;height:30px' \
                oncopy=\"event.preventDefault();event.clipboardData.setData('text/plain','from the editor')\" \
                oncut=\"event.preventDefault();event.clipboardData.setData('text/plain','cut by the editor')\"\
                >kept</div>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Key {
            key: "Mod+A".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let copied = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(copied, "from the editor");
    let cut = driver
        .browser()
        .drive_copy(&session, &tab, true)
        .await
        .unwrap();
    assert_eq!(cut, "cut by the editor");
    let shown = snapshot_with(&mut agent, &tab, "kept").await;
    assert!(
        shown.contains("kept"),
        "the handled cut deleted text:\n{shown}"
    );
}

/// An email field has no selection API, and a cut whose deletion opens a
/// dialog still answers with what it cut.
#[tokio::test]
async fn copy_and_cut_in_an_email_field_whose_emptying_opens_a_dialog() {
    use clast_browser_sdk::DriveInput;
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = "data:text/html,<body style='margin:0'><input type=email aria-label=Mail \
                style='position:absolute;left:20px;top:40px;width:200px;height:30px' \
                oninput=\"if(!this.value)alert('emptied')\">";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Text {
            text: "a@b.example".into(),
        },
        DriveInput::Key {
            key: "Mod+A".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    let copied = driver
        .browser()
        .drive_copy(&session, &tab, false)
        .await
        .unwrap();
    assert_eq!(copied, "a@b.example");
    let cut = driver
        .browser()
        .drive_copy(&session, &tab, true)
        .await
        .unwrap();
    assert_eq!(cut, "a@b.example", "the cut's text survives its dialog");
}

/// A paste into a cross-origin frame never shows the person's clipboard
/// text to the parent document, which is another origin.
#[tokio::test]
async fn a_paste_into_a_cross_origin_frame_does_not_reach_the_parent() {
    use clast_browser_sdk::DriveInput;
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let page = format!("{base}/drive-cross.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    // The frame's document loads after the parent's.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    for input in [
        DriveInput::Click {
            x: 120.0,
            y: 55.0,
            count: 1,
            extend: false,
        },
        DriveInput::Paste {
            text: "secret".into(),
        },
    ] {
        driver.browser().drive(&session, &tab, input).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let title = agent.tab_info(&tab).await.unwrap().title.text;
    assert_eq!(title, "Drive cross", "the parent saw the paste");
}

#[tokio::test]
async fn a_driven_tab_is_never_unloaded_under_its_frame_stream() {
    use clast_browser_sdk::{DriveInput, FrameFormat};
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--max-loaded-tabs", "1", "--unload-idle-after", "off"]);
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/drive-form.html")))
        .await
        .unwrap();
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let click = DriveInput::Click {
        x: 400.0,
        y: 400.0,
        count: 1,
        extend: false,
    };
    driver
        .browser()
        .drive(&session, &tab, click.clone())
        .await
        .unwrap();
    frame_as(&mut watch, FrameFormat::Jpeg).await;
    // The one loaded tab streams: a second tab finds no tab to unload.
    let refused = agent.open_tab(None).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::OverBudget), "{refused}");
    driver.browser().drive(&session, &tab, click).await.unwrap();
    agent.snapshot(&tab).await.unwrap();
    assert_eq!(agent.take_notice(), None, "the tab stayed loaded");

    // Handed back and unwatched, it is the one to unload.
    driver.browser().drive_end(&session, &tab).await.unwrap();
    drop(watch);
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(e) = agent.open_tab(None).await {
        assert_eq!(e.code(), Some(ErrorCode::OverBudget), "{e}");
        assert!(Instant::now() < deadline, "the stream never ended");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    agent.snapshot(&tab).await.unwrap();
    assert!(
        matches!(agent.take_notice(), Some(Notice::Reloaded { .. })),
        "unloaded once handed back and unwatched"
    );
}

/// Probe for #15: whether a `<select>` popup and a date picker show in the
/// frame stream. Saves the frames to `CLAST_PROBE_DIR` to look at. Run with
/// `--ignored`.
#[tokio::test]
#[ignore]
async fn probe_popups_in_the_frame_stream() {
    use clast_browser_sdk::{DriveInput, FrameFormat};
    let dir = PathBuf::from(std::env::var("CLAST_PROBE_DIR").expect("CLAST_PROBE_DIR"));
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/drive-form.html")))
        .await
        .unwrap();
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let mut driver = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    // The select's middle, and the date field's picker button.
    for (name, x, y) in [("select", 120.0, 115.0), ("date", 213.0, 176.0)] {
        let click = DriveInput::Click {
            x,
            y,
            count: 1,
            extend: false,
        };
        driver.browser().drive(&session, &tab, click).await.unwrap();
        // The newest frame: the last before the stream goes quiet.
        let mut frame = frame_as(&mut watch, FrameFormat::Jpeg).await;
        while let Ok(next) = tokio::time::timeout(Duration::from_millis(800), watch.next()).await {
            frame = next.unwrap().expect("the watch is open");
        }
        std::fs::write(dir.join(format!("{name}.jpg")), &frame.image).unwrap();
        let shot = agent.screenshot(&tab).await.unwrap();
        std::fs::write(dir.join(format!("{name}-screenshot.png")), &shot.png).unwrap();
        let snapshot = agent.snapshot(&tab).await.unwrap().content.text;
        std::fs::write(dir.join(format!("{name}-snapshot.txt")), snapshot).unwrap();
        let escape = DriveInput::Key { key: "Tab".into() };
        driver
            .browser()
            .drive(&session, &tab, escape)
            .await
            .unwrap();
    }
}

/// CPU time the browser's whole process tree used, in clock ticks.
#[cfg(target_os = "linux")]
fn browser_ticks(service: &Service) -> u64 {
    service
        .browser_tree()
        .iter()
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok())
        .filter_map(|stat| {
            // After the parenthesised command: fields 14 and 15 are utime, stime.
            let rest = &stat[stat.rfind(')')? + 2..];
            let fields: Vec<_> = rest.split_whitespace().collect();
            Some(fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?)
        })
        .sum()
}

/// The browser's CPU use while watching an animating 1280×800 page, over
/// its unwatched baseline. A measurement for the PR, not a CI gate: shared
/// runners vary too much. Run with `--ignored --nocapture`.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore]
async fn watching_an_animating_page_costs_little_cpu() {
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        cmd.args(["--window-size", "1280x800"]);
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let (mut agent, session) = agent_session(&mut owner, &service).await;
    let tab = agent
        .open_tab(Some(&format!("{base}/animating.html")))
        .await
        .unwrap();
    let ticks = || async {
        let start = browser_ticks(&service);
        tokio::time::sleep(Duration::from_secs(10)).await;
        browser_ticks(&service) - start
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let baseline = ticks().await;
    let watcher = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let mut watch = Watch::open(watcher, &session, &tab).await.unwrap();
    let frames = tokio::spawn(async move {
        let mut n = 0;
        while let Ok(Some(_)) = watch.next().await {
            n += 1;
        }
        n
    });
    let watched = ticks().await;
    frames.abort();
    // `sysconf(_SC_CLK_TCK)` is 100 on Linux: ticks over 10 s are % of a core / 10.
    let core = |t: u64| t as f64 / 10.0;
    println!(
        "browser CPU over 10 s: unwatched {:.1}% of a core, watched {:.1}%, +{:.1}%",
        core(baseline),
        core(watched),
        core(watched) - core(baseline)
    );
    assert!(core(watched) - core(baseline) < 15.0);
}

// #97, #140: the history keeps real Chromium's commits, each as its caller's.

#[tokio::test]
async fn chromium_visits_are_recorded_as_the_agents_or_the_persons() {
    // A call claims its tab's commits for a second after its reply, so the
    // next one waits it out and each visit is its own caller's.
    const SETTLE: Duration = Duration::from_millis(1500);
    let base = fixtures().await;
    let service = Service::launch(|cmd| {
        let state = cmd
            .get_args()
            .skip_while(|arg| *arg != "--state-dir")
            .nth(1)
            .map(PathBuf::from)
            .unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("settings.toml"),
            "[history]\nrecord_agents = \"on\"\n",
        )
        .unwrap();
    })
    .await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let (counter, form, editing) = (
        format!("{base}/counter.html"),
        format!("{base}/form.html"),
        format!("{base}/editing.html"),
    );
    let tab = agent.open_tab(Some(&counter)).await.unwrap();
    agent.navigate(&tab, &form).await.unwrap();
    tokio::time::sleep(SETTLE).await;
    // The person's app navigates the agent's tab: the person's visit.
    let mut app = Client::connect(&service.socket, &grant.host_token)
        .await
        .unwrap();
    app.navigate(&tab, &editing).await.unwrap();

    // A visit is recorded at its commit and titled later, so wait for the
    // whole history, not just the last URL.
    let ws = Some(grant.workspace.clone());
    let expected = [
        (editing.clone(), "Editing".to_owned(), None),
        (form.clone(), "Form".to_owned(), ws.clone()),
        (counter.clone(), "Counter".to_owned(), ws),
    ];
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let visits: Vec<_> = owner
            .browser()
            .history(None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.url, e.title, e.agent))
            .collect();
        if visits == expected || Instant::now() >= deadline {
            assert_eq!(visits, expected, "history by url, title and owner");
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// #534: a `target="_blank"` link a click follows opens a listed tab that
/// names its opener, with `noopener` too.
#[tokio::test]
async fn a_blank_link_opens_a_listed_tab_that_names_its_opener() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let opener = ws
        .open_tab(Some(&format!("{base}/popup-link.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&opener).await.unwrap();
    for (link, url, count) in [
        ("Open in a new tab", "popup-target.html", 2),
        ("Open without opener", "popup-target.html?noopener", 3),
    ] {
        ws.click(&opener, &ref_of(&page.content.text, link))
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let tabs = loop {
            let tabs = ws.list_tabs().await.unwrap();
            if tabs.iter().any(|t| t.url.ends_with(url)) || Instant::now() >= deadline {
                break tabs;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(tabs.len(), count, "{link}: {tabs:?}");
        let popup = tabs.iter().find(|t| t.url.ends_with(url)).unwrap();
        assert_eq!(popup.opener.as_ref(), Some(&opener), "{link}: {popup:?}");
        assert_eq!(tabs[0].opener, None, "{tabs:?}");
        let snapshot = ws.snapshot(&popup.tab).await.unwrap();
        assert!(
            snapshot.content.text.contains("Inside popup"),
            "{snapshot:?}"
        );
    }
}

/// #534: a page opens no tab without a click, and one click opens one.
/// Each refused attempt is reported on the tab that made it.
#[tokio::test]
async fn a_page_opens_one_tab_per_click_and_none_on_load() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    // Two tabs, so a late refusal of one cannot stand in for the other's.
    let load = ws
        .open_tab(Some(&format!("{base}/popup-on-load.html")))
        .await
        .unwrap();
    let refused = |tab: &Tab, e: &Event| matches!(e, Event::PopupRefused { tab: t } if *t == tab.0);
    let mut seen = events_until(&mut events, |e| refused(&load, e)).await;
    let click = ws
        .open_tab(Some(&format!("{base}/popup-click.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&click).await.unwrap();
    ws.click(&click, &ref_of(&page.content.text, "Open two"))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ws
        .list_tabs()
        .await
        .unwrap()
        .iter()
        .any(|t| t.url.ends_with("?one"))
    {
        assert!(Instant::now() < deadline, "the click's tab opens");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let opened =
        |e: &Event| matches!(e, Event::TabOpened { tab, .. } if *tab != load.0 && *tab != click.0);
    // The click's tab and its refusal come in either order.
    let either = |e: &Event| opened(e) || refused(&click, e);
    let next = events_until(&mut events, either).await;
    let tab_came = next.iter().any(opened);
    seen.extend(next);
    let other = |e: &Event| {
        if tab_came {
            refused(&click, e)
        } else {
            opened(e)
        }
    };
    seen.extend(events_until(&mut events, other).await);
    settle(&mut events, &mut seen).await;
    let count = |f: &dyn Fn(&Event) -> bool| seen.iter().filter(|e| f(e)).count();
    assert_eq!(count(&|e| refused(&load, e)), 1, "{seen:#?}");
    assert_eq!(count(&|e| refused(&click, e)), 1, "{seen:#?}");
    assert_eq!(count(&opened), 1, "{seen:#?}");
    let urls: Vec<_> = ws
        .list_tabs()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.url.rsplit('/').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        urls,
        [
            "popup-on-load.html",
            "popup-click.html",
            "popup-target.html?one"
        ]
    );
}

/// #546: a tab a click opened whose page alerts at once is listed, its
/// events come in order from the opening, and its dialog can be answered.
#[tokio::test]
async fn a_tab_whose_page_alerts_on_load_is_listed_and_its_dialog_answered() {
    let (service, base) = (Service::start().await, fixtures().await);
    let (mut ws, mut events) = service.subscribed().await;
    let opener = ws
        .open_tab(Some(&format!("{base}/popup-dialog.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&opener).await.unwrap();
    ws.click(&opener, &ref_of(&page.content.text, "Open alerting popup"))
        .await
        .unwrap();
    let alerted = |e: &Event| {
        matches!(e, Event::DialogOpened { tab, dialog }
            if *tab != opener.0 && dialog.message.text == "popup says hi")
    };
    let seen = events_until(&mut events, alerted).await;
    let Some(Event::DialogOpened { tab: popup, .. }) = seen.last() else {
        unreachable!()
    };
    let mine = |e: &Event| match e {
        Event::TabOpened { tab, .. }
        | Event::NavigationStarted { tab, .. }
        | Event::NavigationCommitted { tab, .. } => tab == popup,
        _ => false,
    };
    let mut popup_events = seen.iter().filter(|e| mine(e));
    assert!(
        matches!(popup_events.next(), Some(Event::TabOpened { .. })),
        "tab_opened comes first: {seen:#?}"
    );
    let target = |e: &Event| matches!(e, Event::NavigationCommitted { url, .. } if url.ends_with("/popup-dialog-target.html"));
    assert!(
        popup_events.any(target),
        "its first page commits after: {seen:#?}"
    );

    let tabs = ws.list_tabs().await.unwrap();
    let listed = tabs.iter().find(|t| t.tab.0 == *popup).unwrap();
    assert_eq!(listed.opener.as_ref(), Some(&opener), "{tabs:?}");
    ws.answer_dialog(&listed.tab, true, None).await.unwrap();
    let after = ws.snapshot(&listed.tab).await.unwrap().content.text;
    assert!(after.contains("Popup loaded"), "{after}");
}

/// #534: a page that opens a tab and closes itself in one click leaves
/// that tab listed, naming the closed page as its opener.
#[tokio::test]
async fn a_tab_whose_opener_closed_is_listed() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.workspace().await;
    let launcher = ws
        .open_tab(Some(&format!("{base}/popup-launcher.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&launcher).await.unwrap();
    ws.click(&launcher, &ref_of(&page.content.text, "Open report"))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let tabs = loop {
        let tabs = ws.list_tabs().await.unwrap();
        let settled = tabs.iter().all(|t| t.tab != launcher)
            && tabs.iter().any(|t| t.url.ends_with("?report"));
        if settled || Instant::now() >= deadline {
            break tabs;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert!(tabs[0].url.ends_with("?report"), "{tabs:?}");
    assert_eq!(tabs[0].opener.as_ref(), Some(&launcher), "{tabs:?}");
}
