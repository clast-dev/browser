//! Firefox workspaces: the public SDK against a running `clast-browserd`
//! that starts the pinned Firefox itself (downloaded on first run), with the
//! pages in `fixtures/` served from the test. Linux only.
//!
//! Firefox startup can saturate the host on its own, so it has a separate
//! test pool from Chromium.
#![cfg(target_os = "linux")]

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_sdk::{
    AnchorLookup, BrowserMode, Client, CloseReason, Compared, DriveInput, Error, ErrorCode, Event,
    Gesture, Origin, Press, SNAPSHOT_START, SnapshotScope, Target, Unit, Watch, WholeReason,
    WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, Semaphore, SemaphorePermit, watch};

#[path = "firefox/files.rs"]
mod files;
mod viewport;

#[tokio::test]
async fn firefox_sets_and_resets_only_the_requested_tabs_viewport() {
    let service = Service::start().await;
    let token = service.firefox_token().await;
    let mut client = Client::connect_negotiated(&service.socket, &token)
        .await
        .unwrap();
    assert!(client.multiplex().is_some());
    viewport::exercise(&mut client).await;
}

/// How many tests run at once. Ten Firefox starts together on a loaded
/// machine took up to 79 s each, longer than the service waits for one.
static SLOTS: Semaphore = Semaphore::const_new(2);

/// A running service in its own temporary state directory.
struct Service {
    child: Child,
    socket: PathBuf,
    state: tempfile::TempDir,
    _slot: SemaphorePermit<'static>,
}

impl Service {
    async fn start() -> Self {
        Self::with(&[]).await
    }

    async fn with(args: &[&str]) -> Self {
        Self::in_temp(&std::env::temp_dir(), args).await
    }

    /// A service whose temporary folder is `temp`.
    async fn in_temp(temp: &Path, args: &[&str]) -> Self {
        let slot = SLOTS.acquire().await.unwrap();
        let state = tempfile::tempdir().unwrap();
        let socket = state.path().join("browser.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_clast-browserd"))
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(state.path().join("state"))
            .args(args)
            .env("TMPDIR", temp)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut service = Self {
            child,
            socket,
            state,
            _slot: slot,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while clast_browser_os::local::Stream::connect(&service.socket)
            .await
            .is_err()
        {
            if let Some(status) = service.child.try_wait().unwrap() {
                panic!("clast-browserd exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "clast-browserd did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        service
    }

    fn owner_token(&self) -> String {
        std::fs::read_to_string(self.state.path().join("state/owner-token")).unwrap()
    }

    /// A new Firefox workspace's agent connection. The first one downloads
    /// the pinned Firefox, which the service waits for.
    async fn firefox_workspace(&self) -> Client {
        let token = self.firefox_token().await;
        Client::connect(&self.socket, &token).await.unwrap()
    }

    /// A new Firefox workspace's agent token.
    async fn firefox_token(&self) -> String {
        let grant = Client::connect(&self.socket, &self.owner_token())
            .await
            .unwrap()
            .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
            .await
            .unwrap();
        assert_eq!(grant.host_token, "", "no client hosts this workspace");
        grant.token
    }

    /// The host processes the service started.
    fn hosts(&self) -> Vec<u32> {
        processes()
            .into_iter()
            .filter(|p| p.ppid == self.child.id() && p.comm.contains("clast-browserd"))
            .map(|p| p.pid)
            .collect()
    }
}

impl Drop for Service {
    /// SIGTERM so the service stops its hosts; SIGKILL only if it does not
    /// exit in time.
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Process {
    pid: u32,
    ppid: u32,
    comm: String,
}

fn processes() -> Vec<Process> {
    let ps = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,comm="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some(Process {
                pid: f.next()?.parse().ok()?,
                ppid: f.next()?.parse().ok()?,
                comm: f.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// `root` and every process below it.
fn tree(root: u32) -> Vec<u32> {
    let all = processes();
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let parent = tree[i];
        tree.extend(all.iter().filter(|p| p.ppid == parent).map(|p| p.pid));
        i += 1;
    }
    tree
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Waits until none of `pids` runs.
async fn gone(pids: &[u32], what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while pids.iter().any(|p| alive(*p)) {
        assert!(Instant::now() < deadline, "{what} still runs: {pids:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn kill(signal: &str, pid: u32) {
    let _ = Command::new("kill")
        .args([signal, &pid.to_string()])
        .status();
}

fn fixture_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures"))
}

/// Serves `fixtures/` on 127.0.0.1; returns the base URL.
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
                    _ if name == "note-rounds.html" => (
                        "200 OK",
                        r#"<button style="background:teal" onclick="this.style.background='purple'">Add one</button>"#.to_owned(),
                    ),
                    _ if name == "stuck-frame.html" => {
                        ("200 OK", include_str!("stuck-frame.html").to_owned())
                    }
                    _ if name == "busy-press.html" => {
                        ("200 OK", include_str!("busy-press.html").to_owned())
                    }
                    _ if name == "hold.html" => ("200 OK", include_str!("hold.html").to_owned()),
                    Some(body) => ("200 OK", body),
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

#[tokio::test]
async fn an_agent_drives_a_page_in_firefox() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;

    let counter = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let identity = ws.last_identity().expect("a reply identity").clone();
    assert_eq!(identity.engine.as_deref(), Some("firefox"));
    assert_eq!(identity.mode, BrowserMode::Headless);
    let page = ws.snapshot(&counter).await.unwrap();
    assert!(page.content.text.contains("Count: 0"), "{page:?}");
    ws.click(&counter, &ref_of(&page.content.text, "Add one"))
        .await
        .unwrap();
    let page = ws.snapshot(&counter).await.unwrap();
    assert!(page.content.text.contains("Count: 1"), "{page:?}");

    let form = ws
        .open_tab(Some(&format!("{base}/form.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&form).await.unwrap();
    let value = ws
        .fill(&form, &ref_of(&page.content.text, "Name"), "Ada")
        .await
        .unwrap();
    assert_eq!(value.text, "Ada");
    let page = ws.snapshot(&form).await.unwrap();
    assert!(page.content.text.contains("Hello Ada"), "{page:?}");

    // The page's own navigations reach the service's tab list.
    let tabs = ws.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 2, "{tabs:?}");
    ws.close_tab(&counter).await.unwrap();
    assert_eq!(ws.list_tabs().await.unwrap().len(), 1);
}

/// Only a snapshot of an element gets around Firefox's own limit.
#[tokio::test]
async fn a_page_too_large_for_firefox_says_that_the_engine_cut_it() {
    let service = Service::start().await;
    let mut ws = service.firefox_workspace().await;
    let rows = "<p>A row of this page</p>".repeat(3000);
    let page = format!("data:text/html,<button>Go</button>{rows}");
    let tab = ws.open_tab(Some(&page)).await.unwrap();
    let scope = |max_items, interactive, root| SnapshotScope {
        root,
        interactive,
        max_items,
        since: Some(SNAPSHOT_START.into()),
        ..SnapshotScope::default()
    };
    for (max, interactive) in [(None, false), (None, true), (Some(2), false)] {
        let cut = scope(max, interactive, None);
        let cut = ws.snapshot_scoped(&tab, cut).await.unwrap();
        assert!(cut.engine_cut && cut.baseline.is_none(), "{cut:?}");
        let reason = WholeReason::Truncated;
        assert_eq!(cut.compared, Some(Compared::Whole { reason }));
    }
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    let button = Target::Ref(ref_of(&page, "Go"));
    let part = scope(None, false, Some(button));
    let part = ws.snapshot_scoped(&tab, part).await.unwrap();
    assert!(!part.engine_cut && part.baseline.is_some(), "{part:?}");
}

#[tokio::test]
async fn firefox_notes_keep_the_original_element_image_after_an_answer() {
    use clast_browser_sdk::{NoteImage, NoteStatus};

    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/note-rounds.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&page.content.text, "Add one");
    let note = ws
        .notes()
        .create_note(&tab, &button, page.revision, "Check the button", true)
        .await
        .unwrap();
    assert_eq!(note.status, NoteStatus::Draft);
    let original = ws
        .notes()
        .note_image(&note.note, NoteImage::Pinned)
        .await
        .unwrap()
        .png;
    assert!(original.starts_with(b"\x89PNG\r\n\x1a\n"));
    let sent = ws.notes().send_tab_notes(&tab).await.unwrap()[0]
        .request_revision
        .unwrap();
    ws.notes()
        .edit_note(&note.note, sent, "Check the revised button")
        .await
        .unwrap();
    let stale = ws
        .notes()
        .acknowledge_note_at(&note.note, sent)
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::NoteState));
    let latest = ws.notes().list_notes(false).await.unwrap().remove(0);
    assert_eq!(latest.text, "Check the revised button");
    let current = latest.request_revision.unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, current)
        .await
        .unwrap();
    let answered = ws
        .notes()
        .answer_note_at(&note.note, current, "Checked")
        .await
        .unwrap();
    assert_eq!(answered.status, NoteStatus::Answered);
    assert!(!answered.answer.unwrap().element_missing);
    let returned = ws
        .notes()
        .note_image(&note.note, NoteImage::Answer)
        .await
        .unwrap();
    assert!(returned.png.starts_with(b"\x89PNG\r\n\x1a\n"));
    // A reply can carry a new picture, of a known ref: the click turns the
    // button purple.
    let page = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&page.content.text, "Add one");
    ws.click(&tab, &button).await.unwrap();
    let picked = ws
        .notes()
        .pick_for_note(&note.note, &tab, &button, page.revision)
        .await
        .unwrap();
    let reply = ws
        .notes()
        .reply_note_on(&note.note, current, "Check once more", Some(picked.pick))
        .await
        .unwrap();
    assert_eq!(reply.status, NoteStatus::Open);
    assert_eq!(reply.pick.as_ref(), Some(&picked));
    let fresh = ws
        .notes()
        .note_pick_image(&note.note, picked.pick)
        .await
        .unwrap();
    assert!(fresh.png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_ne!(fresh.png, original);
    let next = ws.notes().list_notes(false).await.unwrap().remove(0);
    assert_eq!(next, reply);
    assert_eq!(next.history[0].text, "Check the revised button");
    assert_eq!(
        ws.notes()
            .note_round_image(&note.note, 1)
            .await
            .unwrap()
            .png,
        returned.png
    );
    let revision = next.request_revision.unwrap();
    ws.notes()
        .acknowledge_note_at(&note.note, revision)
        .await
        .unwrap();
    let page = ws.snapshot(&tab).await.unwrap();
    ws.click(&tab, &ref_of(&page.content.text, "Add one"))
        .await
        .unwrap();
    ws.notes()
        .answer_note_at(&note.note, revision, "Checked again")
        .await
        .unwrap();
    let second = ws
        .notes()
        .note_image(&note.note, NoteImage::Answer)
        .await
        .unwrap();
    assert_ne!(returned.png, second.png);
    let reopened = ws.notes().reopen_note(&note.note).await.unwrap();
    assert_eq!(reopened.round, Some(3));
    assert_eq!(
        reopened.history[1].answer.as_ref().unwrap().text,
        "Checked again"
    );
    assert_eq!(
        ws.notes()
            .note_round_image(&note.note, 2)
            .await
            .unwrap()
            .png,
        second.png
    );
    assert_eq!(
        ws.notes()
            .note_round_image(&note.note, 1)
            .await
            .unwrap()
            .png,
        returned.png
    );
    assert_eq!(
        ws.notes()
            .note_image(&note.note, NoteImage::Pinned)
            .await
            .unwrap()
            .png,
        original
    );
    assert_eq!(
        ws.notes().resolve_note(&note.note).await.unwrap().status,
        NoteStatus::Resolved
    );
}

/// #358: a group on explicit refs is answered in parts, each member with its
/// own picture.
#[tokio::test]
async fn a_group_of_firefox_notes_is_answered_in_parts() {
    use clast_browser_sdk::{NoteImage, NoteStatus};

    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let url = format!("{base}/note-group.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let page = ws.snapshot(&tab).await.unwrap();
    let at = |name: &str| ref_of(&page.content.text, &format!("button \"{name}\""));
    let (revision, words) = (page.revision, "Same height");
    let first = ws
        .notes()
        .create_note(&tab, &at("Save"), revision, words, true)
        .await
        .unwrap()
        .note;
    for name in ["Archive", "Delete"] {
        ws.notes()
            .create_grouped_note(&first, &tab, &at(name), revision, words, true)
            .await
            .unwrap();
    }
    let sent = ws.notes().send_tab_notes(&tab).await.unwrap();
    assert!(sent.iter().all(|n| n.group.as_ref() == Some(&first)));
    let mut asked: Vec<_> = (sent.into_iter())
        .map(|n| (n.note, n.request_revision.unwrap()))
        .collect();
    ws.notes()
        .edit_note(&asked[1].0, asked[1].1, "Same height, and grey")
        .await
        .unwrap();
    for (n, member) in asked.iter().enumerate() {
        let taken = ws.notes().acknowledge_note_at(&member.0, member.1).await;
        assert_eq!(taken.is_ok(), n != 1, "{taken:?}");
    }
    let mut before = Vec::new();
    for (note, revision) in &asked {
        let answer = ws.notes().answer_note_once(note, *revision, "Done").await;
        before.push(answer);
    }
    assert!(before[0].is_ok() && before[1].is_err() && before[2].is_ok());

    asked[1].1 += 1;
    ws.notes()
        .acknowledge_note_at(&asked[1].0, asked[1].1)
        .await
        .unwrap();
    ws.navigate(&tab, &url).await.unwrap();
    for ((note, revision), before) in asked.iter().zip(before) {
        let answer = ws.notes().answer_note_once(note, *revision, "Done").await;
        let answer = answer.unwrap();
        assert_eq!(answer.status, NoteStatus::Answered);
        assert!(!answer.answer.as_ref().unwrap().element_missing);
        assert!(before.is_err() || before.unwrap() == answer);
        let shot = ws.notes().note_image(note, NoteImage::Answer).await;
        assert!(shot.unwrap().png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}

#[tokio::test]
async fn linked_firefox_notes_on_explicit_refs_keep_separate_captures() {
    use clast_browser_sdk::{NoteImage, NoteStatus};

    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let url = format!("{base}/note-group.html");
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let page = agent.snapshot(&tab).await.unwrap();
    for (name, words) in [
        ("Save", "Make Save taller"),
        ("Archive", "Make Archive wider"),
    ] {
        let r = ref_of(&page.content.text, &format!("button \"{name}\""));
        agent
            .notes()
            .create_note(&tab, &r, page.revision, words, true)
            .await
            .unwrap();
    }
    let sent = agent.notes().send_tab_notes(&tab).await.unwrap();
    let ids = sent
        .iter()
        .map(|note| note.note.clone())
        .collect::<Vec<_>>();
    let linked = owner
        .notes()
        .link_notes_in(&grant.workspace, &ids)
        .await
        .unwrap();
    assert!(
        linked
            .iter()
            .all(|note| note.group.as_ref() == Some(&ids[0]))
    );
    agent.navigate(&tab, &url).await.unwrap();

    let mut shots = Vec::new();
    for note in linked {
        let request = note.request_revision.unwrap();
        agent
            .notes()
            .acknowledge_note_at(&note.note, request)
            .await
            .unwrap();
        let answer = agent
            .notes()
            .answer_note_once(&note.note, request, "Changed both")
            .await
            .unwrap();
        assert_eq!(answer.group.as_ref(), Some(&ids[0]));
        assert_eq!(answer.status, NoteStatus::Answered);
        assert!(!answer.answer.unwrap().element_missing);
        let shot = agent
            .notes()
            .note_image(&note.note, NoteImage::Answer)
            .await
            .unwrap();
        assert!(shot.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        shots.push(shot.png);
    }
    assert_ne!(shots[0], shots[1]);
}

/// The owner at the tab picks what no snapshot numbers, for a note on it. A
/// client that leaves ends its pick.
#[tokio::test]
async fn a_person_picks_an_element_in_firefox_for_a_note() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let client = || Client::connect(&service.socket, &grant.token);
    let mut events = client().await.unwrap().subscribe().await.unwrap();
    let mut ws = client().await.unwrap();
    let tab = ws
        .open_tab(Some(&format!("{base}/picked-heading.html")))
        .await
        .unwrap();
    let snap = ws.snapshot(&tab).await.unwrap();
    let remove = ref_of(&snap.content.text, "Remove heading");

    ws.pick_start(&tab).await.unwrap();
    let again = ws.pick_start(&tab).await.unwrap_err();
    assert_eq!(again.code(), Some(ErrorCode::Busy), "{again}");
    let mut person = owner().await.unwrap();
    let click = |x, y| DriveInput::Click {
        x,
        y,
        count: 1,
        extend: false,
    };
    person
        .browser()
        .drive(&grant.workspace, &tab, click(40.0, 25.0))
        .await
        .unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events).await
    else {
        panic!("the click did not pick");
    };
    assert_ne!(r#ref, remove);
    let note = ws
        .notes()
        .create_note(&tab, &r#ref, revision, "Check the heading", true)
        .await
        .unwrap();
    assert_eq!(note.r#ref, r#ref);
    assert_eq!(
        note.element.text,
        r#"heading "Count: 0" under a "Pick target""#
    );
    assert!(note.screenshot);
    person
        .browser()
        .drive_end(&grant.workspace, &tab)
        .await
        .unwrap();

    ws.pick_start(&tab).await.unwrap();
    ws.pick_cancel(&tab).await.unwrap();
    let ended = pick_result(&mut events).await;
    assert!(matches!(ended, Event::PickCancelled { .. }), "{ended:?}");

    // Hears nothing of the picks before.
    let mut events = client().await.unwrap().subscribe().await.unwrap();
    ws.pick_start(&tab).await.unwrap();
    drop(ws);
    let ended = pick_result(&mut events).await;
    assert!(matches!(ended, Event::PickCancelled { .. }), "{ended:?}");
    // A person's click reaches the page again, and ends no pick.
    person
        .browser()
        .drive(&grant.workspace, &tab, click(40.0, 58.0))
        .await
        .unwrap();
    let mut ws = client().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = ws.snapshot(&tab).await.unwrap().content.text;
        if !page.contains("Count: 0") {
            break;
        }
        assert!(Instant::now() < deadline, "{page}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let more = tokio::time::timeout(Duration::from_millis(300), pick_result(&mut events));
    assert!(more.await.is_err(), "one result for a pick");
}

/// A heading has no ref in a snapshot, so only its anchor names it in the
/// document a load brings.
#[tokio::test]
async fn a_note_and_an_anchor_find_a_picked_element_after_a_load_in_firefox() {
    use clast_browser_sdk::NoteImage;
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let client = || Client::connect(&service.socket, &grant.token);
    let mut events = client().await.unwrap().subscribe().await.unwrap();
    let mut ws = client().await.unwrap();
    let url = format!("{base}/picked-heading.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    ws.pick_start(&tab).await.unwrap();
    let mut person = owner().await.unwrap();
    let click = DriveInput::Click {
        x: 40.0,
        y: 25.0,
        count: 1,
        extend: false,
    };
    let picking = person.browser().drive(&grant.workspace, &tab, click).await;
    picking.unwrap();
    let Event::Picked {
        r#ref, revision, ..
    } = pick_result(&mut events).await
    else {
        panic!("the click did not pick");
    };
    let anchor = ws.anchors().picked(&tab, &r#ref).await.unwrap();
    let note = ws
        .notes()
        .create_note(&tab, &r#ref, revision, "Check the heading", true)
        .await
        .unwrap();
    let request = ws.notes().send_notes().await.unwrap()[0].request_revision;
    let request = request.unwrap();
    let taken = ws.notes().acknowledge_note_at(&note.note, request).await;
    taken.unwrap();
    let driven = person.browser().drive_end(&grant.workspace, &tab).await;
    driven.unwrap();

    ws.navigate(&tab, &url).await.unwrap();
    let AnchorLookup::Found {
        r#ref: found,
        revision: now,
    } = ws.anchors().lookup(&tab, &anchor).await.unwrap()
    else {
        panic!("the anchor did not find the heading");
    };
    assert_ne!(now, revision);
    let scope = SnapshotScope {
        root: Some(Target::Ref(found)),
        ..SnapshotScope::default()
    };
    let shown = ws.snapshot_scoped(&tab, scope).await.unwrap().content.text;
    assert!(shown.contains("Count: 0"), "{shown}");
    let answered = ws.notes().answer_note_at(&note.note, request, "Here").await;
    let answer = answered.unwrap().answer.unwrap();
    assert!(!answer.element_missing, "{answer:?}");
    let pinned = ws.notes().note_image(&note.note, NoteImage::Pinned).await;
    let returned = ws.notes().note_image(&note.note, NoteImage::Answer).await;
    assert_eq!(returned.unwrap().png, pinned.unwrap().png);

    let page = ws.snapshot(&tab).await.unwrap().content.text;
    let remove = ref_of(&page, "Remove heading");
    ws.click(&tab, &remove).await.unwrap();
    let gone = ws.anchors().lookup(&tab, &anchor).await.unwrap();
    assert_eq!(gone, AnchorLookup::Missing);
    let answered = ws.notes().answer_note_at(&note.note, request, "Gone").await;
    let answer = answered.unwrap().answer.unwrap();
    assert!(answer.element_missing, "{answer:?}");
}

/// A page that works until the test lets it hang.
struct HangsWhenTold {
    url: String,
    told: watch::Sender<bool>,
    hangs: Arc<Notify>,
}

impl HangsWhenTold {
    async fn serve() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let page = Self {
            url: format!("http://{}/", listener.local_addr().unwrap()),
            told: watch::Sender::new(false),
            hangs: Arc::default(),
        };
        let (told, hangs) = (page.told.subscribe(), page.hangs.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (mut told, hangs) = (told.clone(), hangs.clone());
                tokio::spawn(async move {
                    let mut lines = BufReader::new(&mut stream).lines();
                    let request = lines.next_line().await.ok().flatten().unwrap_or_default();
                    // Closing with headers unread would reset the connection.
                    while let Ok(Some(line)) = lines.next_line().await
                        && !line.is_empty()
                    {}
                    let mut body = "";
                    match request.split_whitespace().nth(1) {
                        Some("/") => body = include_str!("hang-when-told.html"),
                        Some("/told") => drop(told.wait_for(|told| *told).await),
                        Some("/hangs") => hangs.notify_one(),
                        _ => {}
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        page
    }

    /// Returns once the page hangs, however slow the machine is.
    async fn hang(&self) {
        self.told.send_replace(true);
        tokio::time::timeout(Duration::from_secs(30), self.hangs.notified())
            .await
            .expect("the page says that it hangs");
    }
}

/// A page that never answers again holds up neither the cancel of its pick
/// nor a pick in a tab of another site.
#[tokio::test]
async fn a_hung_page_holds_up_no_pick_in_firefox() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let client = || Client::connect(&service.socket, &token);
    let mut events = client().await.unwrap().subscribe().await.unwrap();
    let mut ws = client().await.unwrap();
    // Another site has a process of its own.
    let other = base.replace("127.0.0.1", "localhost");
    let fine = ws
        .open_tab(Some(&format!("{other}/counter.html")))
        .await
        .unwrap();
    let page = HangsWhenTold::serve().await;
    let hung = ws.open_tab(Some(&page.url)).await.unwrap();
    ws.pick_start(&hung).await.unwrap();
    page.hang().await;

    let asked = Instant::now();
    ws.pick_cancel(&hung).await.unwrap();
    let ended = pick_result(&mut events).await;
    assert_eq!(
        ended,
        Event::PickCancelled {
            tab: hung.0.clone()
        }
    );
    ws.pick_start(&fine).await.unwrap();
    ws.pick_cancel(&fine).await.unwrap();
    let ended = pick_result(&mut events).await;
    assert_eq!(
        ended,
        Event::PickCancelled {
            tab: fine.0.clone()
        }
    );
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "the hung page held them up: {:?}",
        asked.elapsed()
    );
}

/// #804: a call that waits for a page that never answers holds up no other tab.
#[tokio::test]
async fn a_hung_tab_holds_up_no_other_tab_in_firefox() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let client = || Client::connect(&service.socket, &token);
    let mut ws = client().await.unwrap();
    // Another site has a process of its own.
    let other = base.replace("127.0.0.1", "localhost");
    let fine = ws
        .open_tab(Some(&format!("{other}/counter.html")))
        .await
        .unwrap();
    let page = HangsWhenTold::serve().await;
    let hung = ws.open_tab(Some(&page.url)).await.unwrap();
    page.hang().await;

    let mut waiting = client().await.unwrap();
    let stuck = tokio::spawn(async move { waiting.snapshot(&hung).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asked = Instant::now();
    let page = ws.snapshot(&fine).await.unwrap().content.text;
    ws.click(&fine, &ref_of(&page, "button")).await.unwrap();
    let page = ws.snapshot(&fine).await.unwrap().content.text;
    // The hung page is in front, and never says that it no longer is.
    let third = ws
        .open_tab(Some(&format!("{other}/counter.html")))
        .await
        .unwrap();
    ws.close_tab(&third).await.unwrap();
    let took = asked.elapsed();
    assert!(page.contains("Count: 1"), "{page}");
    // A call that waits for the hung page waits until its 30 seconds are up.
    // On a busy machine the five calls need up to 6 of their own.
    assert!(
        took < Duration::from_secs(20),
        "the hung tab held them up: {took:?}"
    );
    assert!(!stuck.is_finished(), "the hung page answered");
    // The service learns a tab's page from the host's events only, so they
    // came before the reply.
    for (name, title) in [("hang.html", "Hang"), ("counter.html", "Counter")].repeat(5) {
        ws.navigate(&fine, &format!("{other}/{name}"))
            .await
            .unwrap();
        let tabs = ws.list_tabs().await.unwrap();
        let tab = tabs.iter().find(|t| t.tab == fine).unwrap();
        assert_eq!((&*tab.title.text, tab.url.ends_with(name)), (title, true));
    }
    assert!(!stuck.is_finished(), "the hung page answered");

    let error = stuck.await.unwrap().unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Timeout), "{error:?}");
    ws.snapshot(&fine).await.unwrap();
    assert_eq!(service.hosts().len(), 1, "the host is still attached");
}

/// Calls on two tabs can run at once, and each tab gets its own keys.
#[tokio::test]
async fn two_firefox_tabs_take_keys_at_once() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let typed = async |keys: [&str; 2]| {
        let mut ws = Client::connect(&service.socket, &token).await.unwrap();
        let tab = ws
            .open_tab(Some(&format!("{base}/drive-form.html")))
            .await
            .unwrap();
        let page = ws.snapshot(&tab).await.unwrap().content.text;
        let field = ref_of(&page, "Query");
        ws.fill(&tab, &field, "").await.unwrap();
        for key in keys.repeat(15) {
            ws.press(&tab, Some(&field), key).await.unwrap();
        }
        ws.snapshot(&tab).await.unwrap().content.text
    };
    let (left, right) = tokio::join!(typed(["a", "b"]), typed(["x", "y"]));
    assert!(left.contains(&"ab".repeat(15)), "{left}");
    assert!(right.contains(&"xy".repeat(15)), "{right}");
}

/// #878: a tab no call uses goes to rest after `--freeze-after`, and its next
/// call wakes it. One whose agent waits for a person stays awake, and with
/// `off` every tab does.
#[tokio::test]
async fn an_idle_firefox_tab_rests_unless_its_session_is_held() {
    let page = "data:text/html,<p id=p>never hidden</p><script>\
        document.addEventListener('visibilitychange', () => p.textContent += ` ${document.visibilityState}`)\
        </script>";
    let shown = async |ws: &mut Client, tab: &clast_browser_sdk::Tab| {
        ws.snapshot(tab).await.unwrap().content.text
    };
    let idle = Duration::from_secs(6);
    let rests = async {
        let service = Service::with(&["--freeze-after", "2s"]).await;
        let mut ws = service.firefox_workspace().await;
        let mut held = service.firefox_workspace().await;
        let tab = ws.open_tab(Some(page)).await.unwrap();
        let asking = held.open_tab(Some(page)).await.unwrap();
        let reason = clast_browser_sdk::HumanReason::Login;
        held.request_human(&asking, reason, None).await.unwrap();
        tokio::time::sleep(idle).await;
        let text = shown(&mut ws, &tab).await;
        assert!(text.contains("never hidden hidden"), "{text}");
        assert_eq!(ws.take_notice(), None, "woken, not reloaded");
        let text = shown(&mut ws, &tab).await;
        assert!(text.contains("hidden visible"), "{text}");
        let text = shown(&mut held, &asking).await;
        assert!(!text.contains("hidden hidden"), "{text}");
        held.resolve_human(&asking).await.unwrap();
        tokio::time::sleep(idle).await;
        let text = shown(&mut held, &asking).await;
        assert!(text.contains("never hidden hidden"), "{text}");
    };
    let never = async {
        let service = Service::with(&["--freeze-after", "off"]).await;
        let mut ws = service.firefox_workspace().await;
        let tab = ws.open_tab(Some(page)).await.unwrap();
        tokio::time::sleep(idle).await;
        let text = shown(&mut ws, &tab).await;
        assert!(!text.contains("hidden hidden"), "{text}");
    };
    tokio::join!(rests, never);
}

/// #789: a load that waits for the tab's turn in Firefox does not run once a
/// person took the tab, also when they gave it back before the turn came.
#[tokio::test]
async fn a_waiting_load_in_firefox_stops_at_a_takeover() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let (session, client) = (&grant.workspace, || {
        Client::connect(&service.socket, &grant.token)
    });
    let page = "data:text/html,<title>Slow</title><button onclick='setTimeout(() => {\
        const end = Date.now() + 6000; while (Date.now() < end); }, 200)'>Hang</button>";
    let counter = format!("{base}/counter.html");
    // How the person's window takes control.
    let take = || DriveInput::Compose {
        text: String::new(),
        selection: None,
    };
    let mut ws = client().await.unwrap();
    let tab = ws.open_tab(Some(page)).await.unwrap();

    for gives_back in [false, true] {
        let shown = ws.snapshot(&tab).await.unwrap().content.text;
        ws.click(&tab, &ref_of(&shown, "Hang")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Runs until the page is done, after 6 seconds. The load is next.
        let (mut reader, read) = (client().await.unwrap(), tab.clone());
        let ahead = tokio::spawn(async move { reader.snapshot(&read).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (mut loader, load, url) = (client().await.unwrap(), tab.clone(), counter.clone());
        let waiting = tokio::spawn(async move { loader.navigate(&load, &url).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!waiting.is_finished() && !ahead.is_finished());

        let mut person = owner().await.unwrap();
        // Their own input waits for the page too, and then runs.
        let mut input = Box::pin(person.browser().drive(session, &tab, take()));
        let refused = tokio::select! {
            refused = waiting => refused.unwrap().unwrap_err(),
            taken = &mut input => panic!("the page was free: {taken:?}"),
        };
        assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));
        assert!(!ahead.is_finished(), "refused only at its turn");
        if !gives_back {
            input.await.unwrap();
            person.browser().drive_end(session, &tab).await.unwrap();
        } else {
            drop(input);
            drop(person);
        }
        ahead.await.unwrap().unwrap();
        // Time for a load that is on its way.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let title = ws.list_tabs().await.unwrap()[0].title.text.clone();
        assert_eq!(title, "Slow", "the load ran");
    }
    // One sent after the hand-back runs.
    ws.navigate(&tab, &counter).await.unwrap();
    let title = ws.list_tabs().await.unwrap()[0].title.text.clone();
    assert_eq!(title, "Counter");
}

/// Ends the processes of the web pages `service` shows, as a crash does.
fn crash_pages(service: &Service) {
    let below = tree(service.child.id());
    let pages: Vec<u32> = processes()
        .into_iter()
        .filter(|p| below.contains(&p.pid) && p.comm.starts_with("Isolated Web"))
        .map(|p| p.pid)
        .collect();
    assert!(!pages.is_empty(), "no page has a process of its own");
    for pid in pages {
        // Firefox's script engine takes a first SIGSEGV from outside for its own.
        kill("-KILL", pid);
    }
}

/// #877: a call on a page that crashed fails at once, and the tab says so until
/// it loads a page.
#[tokio::test]
async fn a_crashed_firefox_tab_says_so_until_it_loads_a_page() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let mut ws = Client::connect(&service.socket, &token).await.unwrap();
    let url = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    // Behind the other, and in another process.
    let other = ws
        .open_tab(Some("data:text/html,<title>Other</title>Still here"))
        .await
        .unwrap();
    let button = ref_of(&ws.snapshot(&tab).await.unwrap().content.text, "button");
    assert!(!ws.tab_info(&tab).await.unwrap().crashed);

    crash_pages(&service);
    let code = Some(ErrorCode::PageCrashed);
    tokio::time::timeout(Duration::from_secs(1), async {
        let snapshot = ws.snapshot(&tab).await.unwrap_err();
        assert_eq!(snapshot.code(), code, "{snapshot}");
        let screenshot = ws.screenshot(&tab).await.unwrap_err();
        assert_eq!(screenshot.code(), code, "{screenshot}");
        let click = ws.click(&tab, &button).await.unwrap_err();
        assert_eq!(click.code(), code, "{click}");
        let info = ws.tab_info(&tab).await.unwrap();
        assert!(info.crashed && info.url == url, "{info:?}");
        let crashed: Vec<_> = ws.list_tabs().await.unwrap();
        let crashed: Vec<_> = crashed.iter().map(|t| (&t.tab, t.crashed)).collect();
        assert_eq!(crashed, [(&tab, true), (&other, false)]);
    })
    .await
    .expect("a call on a crashed tab waits");
    let page = ws.snapshot(&other).await.unwrap().content.text;
    assert!(page.contains("Still here"), "{page}");

    ws.navigate(&tab, &url).await.unwrap();
    assert!(!ws.tab_info(&tab).await.unwrap().crashed);
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    ws.click(&tab, &ref_of(&page, "button")).await.unwrap();
    // Crashed again, with no call between.
    crash_pages(&service);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ws.tab_info(&tab).await.unwrap().crashed {
        assert!(Instant::now() < deadline, "the crash is not told");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// #890: Firefox loads some addresses in no tab. A crashed one names that reason
/// too, and stays as it is.
#[tokio::test]
async fn a_crashed_firefox_tab_says_why_an_address_was_refused() {
    let service = Service::start().await;
    let (mut ws, base) = (service.firefox_workspace().await, fixtures().await);
    let url = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    // Firefox's reason holds the address, and a crash is known by this word.
    let address = "about:config?tabcrashed";
    let healthy = ws.navigate(&tab, address).await.unwrap_err();

    crash_pages(&service);
    let crashed = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!(crashed.code(), Some(ErrorCode::PageCrashed), "{crashed}");
    let refused = ws.navigate(&tab, address).await.unwrap_err();
    let code = Some(ErrorCode::NavigationFailed);
    assert_eq!(refused.code(), code, "{refused}");
    assert_eq!(refused.to_string(), healthy.to_string());
    assert!(refused.to_string().contains("not allowed"), "{refused}");
    assert!(ws.tab_info(&tab).await.unwrap().crashed);

    // Firefox refuses this one only as the page crashed.
    let script = ws.navigate(&tab, "javascript:1").await.unwrap_err();
    assert_eq!(script.code(), Some(ErrorCode::PageCrashed), "{script}");
    ws.navigate(&tab, &url).await.unwrap();
    assert!(!ws.tab_info(&tab).await.unwrap().crashed);
}

/// #878: a page that crashes at rest says so to its next call, and the page the
/// tab loads then runs.
#[tokio::test]
async fn a_page_that_crashed_at_rest_says_so_and_the_next_one_runs() {
    let service = Service::with(&["--freeze-after", "1s"]).await;
    let (mut ws, base) = (service.firefox_workspace().await, fixtures().await);
    let url = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    crash_pages(&service);
    let failed = tokio::time::timeout(Duration::from_secs(5), ws.snapshot(&tab));
    let failed = failed.await.expect("it waits").unwrap_err();
    assert_eq!(failed.code(), Some(ErrorCode::PageCrashed), "{failed}");
    assert!(ws.tab_info(&tab).await.unwrap().crashed);

    // Left alone again, now as a crashed page.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let page =
        "data:text/html,<p id=p></p><script>p.textContent = document.visibilityState</script>";
    // Firefox loads no `data:` page in place of a crashed one.
    ws.navigate(&tab, &url).await.unwrap();
    ws.navigate(&tab, page).await.unwrap();
    let shown = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(shown.contains("visible"), "{shown}");
}

/// #877: Firefox answers in many ways in the moment before it tells of a crash.
/// A call then names the crash, and one that loads a page loads it.
#[tokio::test]
async fn a_call_in_the_moment_of_a_firefox_crash_names_it() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let mut ws = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let mut person = owner().await.unwrap();
    let url = format!("{base}/drive-form.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    for after in [0, 5, 10, 20, 40].map(Duration::from_millis) {
        for call in ["snapshot", "screenshot", "fill", "press", "click"] {
            let page = ws.snapshot(&tab).await.unwrap().content.text;
            let field = ref_of(&page, "Query");
            crash_pages(&service);
            tokio::time::sleep(after).await;
            let failed = match call {
                "snapshot" => ws.snapshot(&tab).await.map(drop),
                "screenshot" => ws.screenshot(&tab).await.map(drop),
                "fill" => ws.fill(&tab, &field, "a").await.map(drop),
                "press" => ws.press(&tab, Some(&field), "a").await,
                _ => ws.click(&tab, &field).await,
            };
            match failed {
                // It can show the blank page Firefox has there at first.
                Ok(()) => assert_eq!(call, "screenshot", "after {after:?}"),
                Err(e) => {
                    let code = Some(ErrorCode::PageCrashed);
                    assert_eq!(e.code(), code, "{call} after {after:?}: {e}");
                }
            }
            ws.navigate(&tab, &url).await.unwrap();
        }
        crash_pages(&service);
        tokio::time::sleep(after).await;
        ws.navigate(&tab, &url).await.unwrap();
        ws.snapshot(&tab).await.unwrap();
        assert!(!ws.tab_info(&tab).await.unwrap().crashed, "{after:?}");

        let (x, y) = (400.0, 300.0);
        let down = DriveInput::Down { x, y, count: 1 };
        let up = DriveInput::Up { x, y, count: 1 };
        let sent = person.browser().drive(&grant.workspace, &tab, down);
        sent.await.unwrap();
        crash_pages(&service);
        tokio::time::sleep(after).await;
        let released = person.browser().drive(&grant.workspace, &tab, up);
        let released = released.await.unwrap_err();
        let code = Some(ErrorCode::PageCrashed);
        assert_eq!(released.code(), code, "release after {after:?}: {released}");
        for input in [
            DriveInput::Copy { cut: false },
            DriveInput::Navigate { url: url.clone() },
        ] {
            let ended = person.browser().drive_end(&grant.workspace, &tab);
            ended.await.unwrap();
            ws.navigate(&tab, &url).await.unwrap();
            let copies = matches!(input, DriveInput::Copy { .. });
            crash_pages(&service);
            tokio::time::sleep(after).await;
            let sent = person.browser().drive(&grant.workspace, &tab, input);
            match sent.await {
                Err(e) if copies => assert_eq!(e.code(), code, "copy after {after:?}: {e}"),
                sent => assert!(sent.is_ok() && !copies, "after {after:?}: {sent:?}"),
            }
        }
        let ended = person.browser().drive_end(&grant.workspace, &tab);
        ended.await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !matches!(ws.snapshot(&tab).await, Ok(page) if page.content.text.contains("Query")) {
            assert!(Instant::now() < deadline, "the page did not come back");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// #877: a press the page crashed in hands the tab back at once, and leaves no
/// button held in the next page.
#[tokio::test]
async fn a_press_that_crashes_a_firefox_page_ends_at_once() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let url = format!("{base}/hold.html");
    let tab = agent.open_tab(Some(&url)).await.unwrap();
    let mut person = owner().await.unwrap();
    let down = |y| DriveInput::Down {
        x: 20.0,
        y,
        count: 1,
    };
    let press = person.browser().drive(&grant.workspace, &tab, down(100.0));
    let crash = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        crash_pages(&service);
        Instant::now()
    };
    let (pressed, crashed) = tokio::join!(press, crash);
    let pressed = pressed.unwrap_err();
    assert_eq!(pressed.code(), Some(ErrorCode::PageCrashed), "{pressed}");
    // The person lets go, and loads the page again in the same drive.
    let up = |y| DriveInput::Up {
        x: 20.0,
        y,
        count: 1,
    };
    let released = person.browser().drive(&grant.workspace, &tab, up(100.0));
    let released = released.await.unwrap_err();
    assert_eq!(released.code(), Some(ErrorCode::PageCrashed), "{released}");
    assert!(crashed.elapsed() < Duration::from_secs(1), "{crashed:?}");
    let listed = person.browser().session_tabs(&grant.workspace);
    assert!(listed.await.unwrap()[0].crashed);
    // The press had reached the page, whose new address stays.
    let info = agent.tab_info(&tab).await.unwrap();
    assert!(
        info.crashed && info.url == format!("{url}#held"),
        "{info:?}"
    );
    let reload = DriveInput::Reload;
    let sent = person.browser().drive(&grant.workspace, &tab, reload);
    sent.await.unwrap();
    // #1162: input to a page that is still being replaced is dropped.
    let started = Instant::now();
    loop {
        let shown = person.browser().watched_dialog(&grant.workspace, &tab);
        let state = shown.await.unwrap();
        if !state.opening && !state.loading {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{state:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let right = DriveInput::RightClick { x: 20.0, y: 20.0 };
    let sent = person.browser().drive(&grant.workspace, &tab, right);
    sent.await.unwrap();
    person
        .browser()
        .drive_end(&grant.workspace, &tab)
        .await
        .unwrap();
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("contextmenu"), "{page}");
    let info = agent.tab_info(&tab).await.unwrap();
    assert!(
        !info.crashed && info.url == format!("{url}#held"),
        "{info:?}"
    );

    agent.navigate(&tab, &url).await.unwrap();
    for input in [down(20.0), up(20.0)] {
        let sent = person.browser().drive(&grant.workspace, &tab, input);
        sent.await.unwrap();
    }
    person
        .browser()
        .drive_end(&grant.workspace, &tab)
        .await
        .unwrap();
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("down up click"), "{page}");
}

/// #843: a person goes on to another tab while the page they composed in hangs.
/// The late hand back of that page takes the focus from no tab.
#[tokio::test]
async fn a_late_hand_back_in_firefox_leaves_the_focus_in_the_next_tab() {
    let service = Service::start().await;
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = "data:text/html,<body style='margin:0'><input style='height:40px'>\
        <button style='position:absolute;left:0;top:100px;height:40px'>Hang</button><script>\
        setInterval(() => document.title = document.hasFocus());\
        document.querySelector('button').onmousedown = () => {\
            const end = Date.now() + 2000; while (Date.now() < end);\
        }</script>";
    let left = agent.open_tab(Some(page)).await.unwrap();
    let next = agent.open_tab(Some(page)).await.unwrap();
    let click = |y| DriveInput::Click {
        x: 20.0,
        y,
        count: 1,
        extend: false,
    };
    let mut person = owner().await.unwrap();
    let compose = DriveInput::Compose {
        text: "kana".into(),
        selection: None,
    };
    for input in [click(20.0), compose] {
        let sent = person.browser().drive(&grant.workspace, &left, input);
        sent.await.unwrap();
    }
    // The hand back waits for this one.
    let hangs = async {
        let sent = person
            .browser()
            .drive(&grant.workspace, &left, click(120.0));
        sent.await.unwrap();
    };
    let goes_on = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut other = owner().await.unwrap();
        let sent = other.browser().drive(&grant.workspace, &next, click(20.0));
        sent.await.unwrap();
        other
    };
    let ((), mut other) = tokio::join!(hangs, goes_on);
    // Time for the hand back.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let ended = other.browser().drive_end(&grant.workspace, &next);
    ended.await.unwrap();
    for (tab, focus) in [(&left, "false"), (&next, "true")] {
        // The service hears of a title the page sets with the tab's next call.
        agent.snapshot(tab).await.unwrap();
        let tabs = agent.list_tabs().await.unwrap();
        let shown = tabs.iter().find(|t| t.tab == *tab).unwrap();
        assert_eq!(shown.title.text, focus, "{tab:?}");
    }
}

/// #800: a picture of a watched tab waits for a frame of another site that is
/// busy. A person's input to the page around it does not wait for the picture.
#[tokio::test]
async fn a_stuck_frame_holds_up_no_input_to_a_watched_firefox_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let session = &grant.workspace;
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/stuck-frame.html")))
        .await
        .unwrap();
    let mut watch = Watch::open(owner().await.unwrap(), session, &tab)
        .await
        .unwrap();
    frame(&mut watch, |_| true).await;
    let (shown, mut last_frame) = tokio::sync::watch::channel(Instant::now());
    tokio::spawn(async move {
        while let Ok(Some(_)) = watch.next().await {
            shown.send_replace(Instant::now());
        }
    });
    let mut person = owner().await.unwrap();
    let click = DriveInput::Click {
        x: 100.0,
        y: 35.0,
        count: 1,
        extend: false,
    };
    let text = |text: &str| DriveInput::Text { text: text.into() };
    person.browser().drive(session, &tab, click).await.unwrap();
    // The frame is busy for 10 seconds from here.
    let stuck = Instant::now();
    person
        .browser()
        .drive(session, &tab, text("ab!"))
        .await
        .unwrap();

    let mut took = Vec::new();
    for round in 0..3u32 {
        // Long enough for the next picture to be under way.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let select = DriveInput::Key {
            key: "Mod+A".into(),
        };
        let paste = DriveInput::Paste {
            text: format!("round {round}"),
        };
        let asked = Instant::now();
        person.browser().drive(session, &tab, select).await.unwrap();
        took.push(asked.elapsed());
        let asked = Instant::now();
        let copied = person.browser().drive_copy(session, &tab, false).await;
        took.push(asked.elapsed());
        let before = round.checked_sub(1).map(|r| format!("round {r}"));
        assert_eq!(copied.unwrap(), before.unwrap_or("ab!".into()));
        let asked = Instant::now();
        person.browser().drive(session, &tab, paste).await.unwrap();
        took.push(asked.elapsed());
        // As the frame said before it was stuck. It says "Back" after.
        let title = agent.list_tabs().await.unwrap()[0].title.text.clone();
        assert_eq!(title, "Busy", "the frame was not stuck: {took:?}");
    }
    // The input takes milliseconds. A loaded machine gets 3 seconds, a third
    // of what the first one waited while a picture held it up.
    let slowest = *took.iter().max().unwrap();
    assert!(
        slowest < Duration::from_secs(3),
        "the stuck frame held them up: {took:?}"
    );

    // The live view goes on once the frame answers.
    tokio::time::sleep(Duration::from_secs(11).saturating_sub(stuck.elapsed())).await;
    let typed = Instant::now();
    person
        .browser()
        .drive(session, &tab, text(" and on"))
        .await
        .unwrap();
    let shows = last_frame.wait_for(|at| *at > typed);
    tokio::time::timeout(Duration::from_secs(20), shows)
        .await
        .expect("a frame in time")
        .unwrap();
    person.browser().drive_end(session, &tab).await.unwrap();
    let page = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("round 2 and on"), "{page}");
    println!("input beside the stuck frame: {took:?}");
}

/// #1100: a person's middle click and one with Ctrl each open a tab of the
/// session. A hosted tab whose host cannot take them says so.
#[tokio::test]
async fn a_person_opens_links_of_a_firefox_tab_in_tabs_of_its_session() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let session = &grant.workspace;
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = format!(
        "data:text/html,<body style='margin:0'>\
         <a style='display:block;height:40px' href='{base}/editing.html'>link</a>"
    );
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let state = owner.browser().watched_dialog(session, &tab).await.unwrap();
    assert!(state.middle_click);
    let middle = Press {
        middle: true,
        ..Press::default()
    };
    let held = Press {
        platform: true,
        ..Press::default()
    };
    for (count, press) in [(2, middle), (3, held)] {
        let click = DriveInput::Click {
            x: 20.0,
            y: 20.0,
            count: 1,
            extend: false,
        };
        let sent = owner.browser().drive_press(session, &tab, click, press);
        sent.await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let tabs = agent.list_tabs().await.unwrap();
            let opened = tabs.iter().filter(|t| t.title.text == "Editing").count();
            if tabs.len() == count && opened == count - 1 {
                break;
            }
            assert!(Instant::now() < deadline, "{tabs:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    owner.browser().drive_end(session, &tab).await.unwrap();
}

/// Waits until the tab's page has the title `wanted`.
async fn until_title(agent: &mut Client, tab: &clast_browser_sdk::Tab, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let tabs = agent.list_tabs().await.unwrap();
        let shown = tabs.iter().find(|t| t.tab == *tab).unwrap();
        if shown.title.text == wanted {
            return;
        }
        assert!(Instant::now() < deadline, "{:?}, not {wanted}", shown.title);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// #825: while a person's press hangs its page, they press in another tab of the
/// same workspace. The release the first page still needs lands in that page,
/// and the button stays down in the other.
#[tokio::test]
async fn a_hung_firefox_tab_keeps_no_other_tab_and_gets_its_release() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = async || Client::connect(&service.socket, &token).await.unwrap();
    let options = WorkspaceOptions::new(WorkspaceEngine::Firefox);
    let grant = owner().await.create_workspace_on(options).await.unwrap();
    let session = grant.workspace;
    let agent = async || {
        Client::connect(&service.socket, &grant.token)
            .await
            .unwrap()
    };
    let mut opener = agent().await;
    let page = format!("{base}/busy-press.html");
    let hung = opener.open_tab(Some(&format!("{page}?busy"))).await;
    // Another site has a process of its own.
    let other = page.replace("127.0.0.1", "localhost");
    let (hung, beside) = (hung.unwrap(), opener.open_tab(Some(&other)).await.unwrap());
    let down = DriveInput::Down {
        x: 50.0,
        y: 50.0,
        count: 1,
    };
    let up = DriveInput::Up {
        x: 60.0,
        y: 60.0,
        count: 1,
    };
    // Each window has its own connection, open before the page hangs.
    let (mut first, mut second) = tokio::join!(owner(), owner());
    let (mut events, mut agent) = (opener.subscribe().await.unwrap(), agent().await);
    let mut lease = async || loop {
        let event = events.next().await.unwrap().unwrap();
        if matches!(event, Event::TakenOver { .. } | Event::HandedBack { .. }) {
            return event;
        }
    };
    let taken = |tab: &clast_browser_sdk::Tab| Event::TakenOver { tab: tab.0.clone() };

    let mut hanging = std::pin::pin!(first.browser().drive(&session, &hung, down.clone()));
    let event = tokio::select! {
        done = &mut hanging => panic!("the press hangs its page: {done:?}"),
        event = lease() => event,
    };
    assert_eq!(event, taken(&hung));
    let mut pressing = Box::pin(second.browser().drive(&session, &beside, down));
    let event = tokio::select! {
        done = &mut pressing => panic!("pressed before it took the tab: {done:?}"),
        // Within a second, and more on a busy machine: the page hangs for 4.
        event = tokio::time::timeout(Duration::from_secs(3), lease()) => event,
    };
    assert_eq!(
        event.expect("taken while the first page hangs"),
        taken(&beside)
    );
    tokio::select! {
        done = &mut hanging => panic!("the first press was over: {done:?}"),
        pressed = &mut pressing => pressed.unwrap(),
    }
    drop(pressing);
    until_title(&mut agent, &beside, "mousedown").await;

    hanging.await.unwrap();
    let back = Event::HandedBack {
        tab: hung.0.clone(),
        disconnected: false,
    };
    assert_eq!(lease().await, back);
    until_title(&mut agent, &hung, "mousedown mouseup").await;
    until_title(&mut agent, &beside, "mousedown").await;
    second.browser().drive(&session, &beside, up).await.unwrap();
    until_title(&mut agent, &beside, "mousedown mouseup click").await;
    until_title(&mut agent, &hung, "mousedown mouseup").await;
}

/// The same for a tab of another workspace, which has a Firefox of its own.
#[tokio::test]
async fn a_hung_firefox_tab_keeps_no_tab_of_another_workspace() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = async || Client::connect(&service.socket, &token).await.unwrap();
    let page = format!("{base}/busy-press.html");
    let open = async |url: String| {
        let options = WorkspaceOptions::new(WorkspaceEngine::Firefox);
        let grant = owner().await.create_workspace_on(options).await.unwrap();
        let agent = Client::connect(&service.socket, &grant.token).await;
        let mut agent = agent.unwrap();
        let tab = agent.open_tab(Some(&url)).await.unwrap();
        (grant.workspace, agent, tab)
    };
    let ((session, mut agent, hung), (elsewhere, mut other_agent, other)) =
        tokio::join!(open(format!("{page}?busy")), open(page.clone()));
    let click = DriveInput::Click {
        x: 50.0,
        y: 50.0,
        count: 1,
        extend: false,
    };
    let (mut first, mut second) = tokio::join!(owner(), owner());
    let mut hanging = std::pin::pin!(first.browser().drive(&session, &hung, click.clone()));
    let started = tokio::time::timeout(Duration::from_secs(1), &mut hanging).await;
    assert!(started.is_err(), "the press hangs its page: {started:?}");
    let person = second.browser();
    tokio::select! {
        done = &mut hanging => panic!("the click was over first: {done:?}"),
        done = person.drive(&elsewhere, &other, click) => done.unwrap(),
    }
    hanging.await.unwrap();
    until_title(&mut other_agent, &other, "mousedown mouseup click").await;
    until_title(&mut agent, &hung, "mousedown mouseup click").await;
}

/// A close of the tab waits for no picture of it, and the picture that fails
/// does not say why the tab closed.
#[tokio::test]
async fn a_firefox_tab_closed_during_a_screenshot_was_closed_by_the_client() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let client = || Client::connect(&service.socket, &token);
    let mut ws = client().await.unwrap();
    let tab = ws
        .open_tab(Some(&format!("{base}/stuck-frame.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    ws.fill(&tab, &ref_of(&page, "Note"), "!").await.unwrap();
    // The frame is busy for 10 seconds, and the picture waits for it.
    let (mut viewer, shown) = (client().await.unwrap(), tab.clone());
    let picture = tokio::spawn(async move {
        let error = viewer.screenshot(&shown).await.unwrap_err();
        (error.code(), viewer.last_close_reason())
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!picture.is_finished(), "the frame was not stuck");

    let asked = Instant::now();
    ws.close_tab(&tab).await.unwrap();
    assert!(asked.elapsed() < Duration::from_secs(5), "it waited");
    let closed = (Some(ErrorCode::TabClosed), Some(CloseReason::Client));
    assert_eq!(picture.await.unwrap(), closed);
    let gone = ws.snapshot(&tab).await.unwrap_err();
    assert_eq!((gone.code(), ws.last_close_reason()), closed);
}

/// The next result of a pick.
async fn pick_result(events: &mut clast_browser_sdk::Subscription) -> Event {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.next().await.unwrap().expect("the events go on");
            if matches!(event, Event::Picked { .. } | Event::PickCancelled { .. }) {
                return event;
            }
        }
    })
    .await
    .expect("a pick result in time")
}

/// Two harness processes with one session key, started together, both get
/// a Firefox that is up: the second does not outrun the first's startup.
#[tokio::test]
async fn concurrent_keyed_creates_share_one_started_firefox() {
    let (service, base) = (Service::start().await, fixtures().await);
    let url = format!("{base}/counter.html");
    // Each process opens its first tab as soon as it has its token.
    let (service, url) = (&service, &url);
    let session = |delay: u64| async move {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        let mut owner = Client::connect(&service.socket, &service.owner_token())
            .await
            .unwrap();
        let grant = owner
            .create_keyed_workspace("one-key", WorkspaceOptions::new(WorkspaceEngine::Firefox))
            .await
            .unwrap();
        let mut agent = Client::connect(&service.socket, &grant.token)
            .await
            .unwrap();
        agent.open_tab(Some(url)).await.unwrap();
        agent
    };
    // The second arrives while the first's Firefox is still starting.
    let (_a, mut b) = tokio::join!(session(0), session(30));
    assert_eq!(b.list_tabs().await.unwrap().len(), 2, "one workspace");
}

#[tokio::test]
async fn stats_measure_the_owned_firefox_process_tree_once() {
    let service = Service::start().await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    assert!(
        owner
            .browser()
            .stats()
            .await
            .unwrap()
            .firefox_processes
            .is_empty()
    );
    let mut workspace = service.firefox_workspace().await;
    let base = fixtures().await;
    workspace
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let host = service.hosts()[0];
    let parent = processes()
        .into_iter()
        .find(|p| p.ppid == host && p.comm.contains("firefox"))
        .unwrap();
    let mut owned = tree(parent.pid);
    let stats = owner.browser().stats().await.unwrap();
    owned.extend(tree(parent.pid));
    let mut seen = std::collections::HashSet::new();
    for row in &stats.firefox_processes {
        assert!(stats.sessions[0].process_ids.contains(&row.pid));
        assert!(seen.insert(row.pid), "duplicate PID: {row:?}");
        assert!(
            row.pid == host || owned.contains(&row.pid) || !alive(row.pid),
            "PID outside the Firefox tree: {row:?}"
        );
    }
    for (pid, kind) in [(host, "host"), (parent.pid, "browser")] {
        let row = stats
            .firefox_processes
            .iter()
            .find(|p| p.pid == pid)
            .unwrap();
        assert_eq!(row.kind, kind);
        assert!(
            row.cpu_percent.is_some() && row.memory_bytes.is_some(),
            "{row:?}"
        );
    }
    assert!(
        stats
            .firefox_processes
            .iter()
            .any(|p| { p.kind == "descendant" && p.cpu_percent.is_some() })
    );
}

/// A Firefox the service started is no visible shell: a default MCP server
/// must still fall back to its own workspace while one runs.
#[tokio::test]
async fn a_firefox_workspace_is_not_a_connected_shell() {
    let service = Service::start().await;
    let _firefox = service.firefox_workspace().await;
    let mut pairing = Client::pair(&service.socket).await.unwrap();
    let list = pairing.list_joinable().await.unwrap();
    assert!(!list.host_connected, "{list:?}");
    assert!(list.workspaces.is_empty(), "{list:?}");
}

#[tokio::test]
async fn firefox_workspace_reports_its_declared_capabilities() {
    use clast_browser_sdk::Capability;

    let service = Service::start().await;
    let mut client = service.firefox_workspace().await;
    let reply = client.workspace_capabilities().await.unwrap();
    let mut expected = clast_browser_engine_firefox::CAPABILITIES.to_vec();
    // The hosted context also owns these capabilities.
    expected.extend([Capability::Events, Capability::Budget, Capability::Takeover]);
    assert_eq!(reply.capabilities, expected);
}

#[tokio::test]
async fn an_operation_firefox_lacks_answers_unsupported() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&tab).await.unwrap();
    let button = ref_of(&page.content.text, "Add one");

    let pointer = ws
        .pointer(
            &tab,
            &button,
            Gesture::Click { x: 1.0, y: 1.0 },
            Origin::Content,
            Unit::Px,
        )
        .await
        .unwrap_err();
    assert_eq!(pointer.code(), Some(ErrorCode::Unsupported), "{pointer}");
    let trace = ws.recording().chromium_trace_start(&tab).await.unwrap_err();
    assert_eq!(trace.code(), Some(ErrorCode::Unsupported), "{trace}");
}

/// Calls until one answers `host_unavailable`; each answer must come fast.
async fn until_host_lost(ws: &mut Client, tab: &clast_browser_sdk::Tab) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let call = tokio::time::timeout(Duration::from_secs(5), ws.snapshot(tab))
            .await
            .expect("a call to a lost host answers instead of hanging");
        match call {
            Err(e) if e.code() == Some(ErrorCode::HostUnavailable) => return,
            other => assert!(
                Instant::now() < deadline,
                "no host_unavailable in time, last: {other:?}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn killing_firefox_ends_the_workspace_and_leaves_no_process() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let hosts = service.hosts();
    assert_eq!(hosts.len(), 1, "one host process: {hosts:?}");
    let everything = tree(hosts[0]);
    let firefox = processes()
        .into_iter()
        .find(|p| p.ppid == hosts[0] && p.comm.contains("firefox"))
        .expect("the host's Firefox");
    assert!(everything.len() > 1);

    kill("-KILL", firefox.pid);

    until_host_lost(&mut ws, &tab).await;
    gone(&everything, "the workspace's processes").await;
    assert!(service.hosts().is_empty());
}

#[tokio::test]
async fn a_watch_ends_with_its_firefox_and_not_with_the_session() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let url = format!("{base}/counter.html");
    let tab = ws.open_tab(Some(&url)).await.unwrap();
    let owner = async || Client::connect(&service.socket, &service.owner_token()).await;
    let mut person = owner().await.unwrap();
    let session = person.browser().list_sessions().await.unwrap()[0]
        .id
        .clone();
    let mut watch = Watch::open(owner().await.unwrap(), &session, &tab)
        .await
        .unwrap();
    watch.next().await.unwrap().expect("a first picture");

    kill("-KILL", firefox_of(service.hosts()[0]));

    let ended = async {
        loop {
            match watch.next().await {
                Ok(Some(_)) => {}
                end => return end,
            }
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(8), ended).await;
    let ended = ended.expect("the watch ends before the session does");
    assert_eq!(ended.unwrap_err().code(), Some(ErrorCode::HostGone));
    let kept = person.browser().list_sessions().await.unwrap();
    assert_eq!(kept[0].id, session, "the session still ends");
    let dialog = person.browser().watched_dialog(&session, &tab).await;
    let code = dialog.unwrap_err().code();
    assert_eq!(code, Some(ErrorCode::HostGone));
    let again = Watch::open(owner().await.unwrap(), &session, &tab).await;
    let code = again.err().expect("nothing left to watch").code();
    assert_eq!(code, Some(ErrorCode::HostGone));
}

#[tokio::test]
async fn killing_the_host_takes_firefox_with_it() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let hosts = service.hosts();
    assert_eq!(hosts.len(), 1, "one host process: {hosts:?}");
    let below: Vec<u32> = tree(hosts[0]).into_iter().skip(1).collect();
    assert!(!below.is_empty(), "Firefox runs below the host");

    kill("-KILL", hosts[0]);

    until_host_lost(&mut ws, &tab).await;
    gone(&below, "Firefox").await;
    // Nothing is left to serve it: the owner cannot keep it from ending.
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let session = owner.browser().list_sessions().await.unwrap()[0].id.clone();
    let kept = owner.browser().cancel_end(&session).await.unwrap_err();
    assert_eq!(kept.code(), Some(clast_browser_sdk::ErrorCode::BadRequest));
}

/// The Firefox below `host`.
fn firefox_of(host: u32) -> u32 {
    let firefox = processes()
        .into_iter()
        .find(|p| p.ppid == host && p.comm.contains("firefox"));
    firefox.expect("the host's Firefox").pid
}

/// The `--profile` directory the Firefox below `host` runs with.
fn profile_of(host: u32) -> PathBuf {
    let cmdline = std::fs::read(format!("/proc/{}/cmdline", firefox_of(host))).unwrap();
    let mut args = cmdline.split(|b| *b == 0);
    args.find(|a| *a == b"--profile").expect("a --profile flag");
    PathBuf::from(String::from_utf8(args.next().unwrap().to_vec()).unwrap())
}

#[tokio::test]
async fn a_killed_host_leaves_no_profile() {
    // Its own folder: no other test's Firefox removes the profile.
    let temp = tempfile::tempdir().unwrap();
    let service = Service::in_temp(temp.path(), &[]).await;
    let base = fixtures().await;
    let mut ws = service.firefox_workspace().await;
    let tab = ws
        .open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let host = service.hosts()[0];
    let profile = profile_of(host);
    assert!(
        profile.join("user.js").exists(),
        "{profile:?} is the profile"
    );
    let everything = tree(host);

    kill("-KILL", host);
    until_host_lost(&mut ws, &tab).await;
    gone(&everything, "the host and its Firefox").await;

    let deadline = Instant::now() + Duration::from_secs(5);
    while profile.exists() {
        assert!(Instant::now() < deadline, "{profile:?} outlived its host");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What `dir` holds.
fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// Waits until `service` exited after `signal`.
async fn exits_after(service: &mut Service, signal: &str) {
    kill(signal, service.child.id());
    let deadline = Instant::now() + Duration::from_secs(20);
    while service.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the service did not exit");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_stopped_service_leaves_nothing_of_firefox_in_the_temporary_folder() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = Service::in_temp(temp.path(), &[]).await;
    let base = fixtures().await;
    let mut ws = service.firefox_workspace().await;
    ws.open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let host = service.hosts()[0];
    let profile = profile_of(host);
    assert_eq!(
        names_in(temp.path()),
        [profile.file_name().unwrap().to_str().unwrap()],
        "Firefox writes only to its profile"
    );
    // Firefox's own temporary files, such as an add-on it downloads, which it
    // may leave when it ends.
    let environ = std::fs::read(format!("/proc/{}/environ", firefox_of(host))).unwrap();
    let own = environ
        .split(|b| *b == 0)
        .find_map(|var| var.strip_prefix(b"TMPDIR="))
        .expect("Firefox has a TMPDIR");
    let own = Path::new(std::str::from_utf8(own).unwrap());
    assert!(own.starts_with(&profile) && own.is_dir(), "{own:?}");

    exits_after(&mut service, "-TERM").await;
    assert_eq!(names_in(temp.path()), [""; 0]);
}

/// Neither the service nor the host of a workspace that is still starting
/// skips the cleanup.
#[tokio::test]
async fn a_service_stopped_while_firefox_starts_leaves_no_profile() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = Service::in_temp(temp.path(), &[]).await;
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let starting = tokio::spawn(async move {
        let options = WorkspaceOptions::new(WorkspaceEngine::Firefox);
        owner.create_workspace_on(options).await.map(|_| ())
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    while names_in(temp.path()).is_empty() {
        assert!(Instant::now() < deadline, "Firefox did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    exits_after(&mut service, "-TERM").await;
    assert_eq!(names_in(temp.path()), [""; 0]);
    // It may have started just before the signal.
    let _ = starting.await.unwrap();
}

#[tokio::test]
async fn a_killed_service_leaves_no_profile_after_the_next_start() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = Service::in_temp(temp.path(), &[]).await;
    service.firefox_workspace().await;
    let host = service.hosts()[0];
    let profile = profile_of(host);
    let everything = tree(host);
    // Neither gets to clean up after the other.
    kill("-STOP", service.child.id());
    kill("-KILL", host);
    exits_after(&mut service, "-KILL").await;
    gone(&everything, "the host and its Firefox").await;
    assert!(profile.exists(), "nobody was left to remove {profile:?}");
    drop(service);

    let service = Service::in_temp(temp.path(), &[]).await;
    service.firefox_workspace().await;
    assert!(!profile.exists(), "{profile:?} outlived its service");
}

/// The lock on a profile tells that it is in use, also to a process that does
/// not see the owner, as in another PID namespace.
#[tokio::test]
async fn a_starting_firefox_leaves_a_profile_that_is_in_use() {
    let temp = tempfile::tempdir().unwrap();
    let service = Service::in_temp(temp.path(), &[]).await;
    let _first = service.firefox_workspace().await;
    let running = profile_of(service.hosts()[0]);
    // No system gives a process so large a number.
    let unseen = format!("clast-firefox-{}-abc", i32::MAX);
    let unseen = temp.path().join(unseen);
    let left = temp.path().join("clast-firefox-profile-abc");
    for profile in [&unseen, &left] {
        std::fs::create_dir(profile).unwrap();
    }
    let lock = File::open(&unseen).unwrap();
    lock.try_lock().unwrap();

    let _second = service.firefox_workspace().await;

    assert!(!left.exists(), "nobody uses {left:?}");
    assert!(unseen.exists(), "{unseen:?} is in use");
    let held = File::open(&running).unwrap().try_lock();
    assert!(matches!(held, Err(TryLockError::WouldBlock)), "{held:?}");
}

#[tokio::test]
async fn ending_the_service_stops_the_host_and_firefox() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    ws.open_tab(Some(&format!("{base}/counter.html")))
        .await
        .unwrap();
    let hosts = service.hosts();
    let everything = tree(hosts[0]);
    drop(service);
    gone(&everything, "the host and its Firefox").await;
}

/// A URL whose server accepts the connection and never answers.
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

/// A page that never loads answers `timeout` within the call's deadline,
/// and the host stays: the workspace keeps working.
#[tokio::test]
async fn a_page_that_never_loads_times_out_and_the_workspace_stays() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let tab = ws.open_tab(None).await.unwrap();

    let started = Instant::now();
    let slow = ws.navigate(&tab, &never_answers().await).await.unwrap_err();
    assert_eq!(slow.code(), Some(ErrorCode::Timeout), "{slow:?}");
    assert!(
        started.elapsed() < Duration::from_secs(40),
        "{:?}",
        started.elapsed()
    );

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(service.hosts().len(), 1, "the host is still attached");
    ws.navigate(&tab, &format!("{base}/counter.html"))
        .await
        .unwrap();
    let page = ws.snapshot(&tab).await.unwrap().content.text;
    assert!(page.contains("Count: 0"), "{page}");

    // An open that never loads leaves no tab behind, and the host stays.
    let slow = ws.open_tab(Some(&never_answers().await)).await.unwrap_err();
    assert_eq!(slow.code(), Some(ErrorCode::Timeout), "{slow:?}");
    let tabs = ws.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    ws.snapshot(&tab).await.unwrap();
}

/// An open cut off while its page loads leaves no tab: nobody got its id.
/// The page's own connection ends too, so Firefox closed the tab.
#[tokio::test]
async fn an_open_cut_off_by_its_client_leaves_no_firefox_tab() {
    let service = Service::start().await;
    let token = service.firefox_token().await;
    let mut watcher = Client::connect(&service.socket, &token).await.unwrap();
    let kept = watcher.open_tab(None).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    // Says that it hangs, and does before it has loaded.
    let hangs = "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\n\r\n\
                 <script>navigator.sendBeacon('hangs'); for (;;);</script>";

    for (cancels, answer) in [(true, ""), (false, ""), (true, hangs)] {
        // Only protocol 4 can cancel a call. Protocol 3 hangs up.
        let agent = match cancels {
            true => Client::connect_negotiated(&service.socket, &token).await,
            false => Client::connect(&service.socket, &token).await,
        };
        let mut agent = agent.unwrap();
        let loads = async {
            let mut page = listener.accept().await.unwrap().0;
            page.write_all(answer.as_bytes()).await.unwrap();
            if !answer.is_empty() {
                listener.accept().await.unwrap();
            }
            page
        };
        let mut page = tokio::select! {
            page = loads => page,
            opened = agent.open_tab(Some(&url)) => panic!("loaded: {opened:?}"),
        };
        let _agent = cancels.then_some(agent);

        let case = format!("cancels: {cancels}, answer: {answer:?}");
        let closed = tokio::time::timeout(Duration::from_secs(10), async {
            let _ = page.read_to_end(&mut Vec::new()).await;
        });
        assert!(closed.await.is_ok(), "still loads ({case})");
        let tabs = watcher.list_tabs().await.unwrap();
        let tabs: Vec<_> = tabs.into_iter().map(|t| t.tab).collect();
        assert_eq!(tabs, std::slice::from_ref(&kept), "{case}");
    }
    watcher.snapshot(&kept).await.unwrap();
}

/// A page's `window.open` makes a tab: the service lists it, announces it
/// to subscribers, serves it like any tab and frees it when it closes.
#[tokio::test]
async fn a_popup_a_page_opens_is_a_tab_the_agent_can_use() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let mut ws = Client::connect(&service.socket, &token).await.unwrap();
    let mut events = Client::connect(&service.socket, &token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();

    let opener = ws
        .open_tab(Some(&format!("{base}/popup-opener.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&opener).await.unwrap();
    ws.click(&opener, &ref_of(&page.content.text, "Open popup"))
        .await
        .unwrap();

    let popup = loop {
        let event = tokio::time::timeout(Duration::from_secs(15), events.next())
            .await
            .expect("a TabOpened for the popup")
            .unwrap()
            .unwrap();
        if let Event::TabOpened { tab, .. } = event
            && tab != opener.0
        {
            break clast_browser_sdk::Tab(tab);
        }
    };
    let tabs = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let tabs = ws.list_tabs().await.unwrap();
            if tabs
                .iter()
                .any(|t| t.tab == popup && t.url.ends_with("popup-target.html"))
            {
                break tabs;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the popup is listed with its URL");
    assert_eq!(tabs.len(), 2, "{tabs:?}");
    for tab in &tabs {
        let expected = (tab.tab == popup).then_some(&opener);
        assert_eq!(tab.opener.as_ref(), expected, "{tabs:?}");
    }
    let page = ws.snapshot(&popup).await.unwrap();
    assert!(page.content.text.contains("Inside popup"), "{page:?}");

    ws.close_tab(&popup).await.unwrap();
    let tabs = ws.list_tabs().await.unwrap();
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert_eq!(tabs[0].tab, opener);
}

/// #534: a `target="_blank"` link opens a listed tab that names its opener,
/// with `noopener` too, as in Chromium and WebKit.
#[tokio::test]
async fn a_blank_link_opens_a_listed_tab_that_names_its_opener() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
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
        let deadline = Instant::now() + Duration::from_secs(15);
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
    }
}

/// #534: a page opens no tab without a click or key press, and one per
/// input. Each tab opens behind its opener, a sized popup too, so the next
/// key press still reaches the opener.
#[tokio::test]
async fn a_page_opens_one_tab_per_input_and_none_on_load() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let opener = ws
        .open_tab(Some(&format!("{base}/popup-refusals.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&opener).await.unwrap();
    assert!(page.content.text.contains("load: refused."), "{page:?}");
    let two = ref_of(&page.content.text, "Open two");
    let sized = ref_of(&page.content.text, "Open sized");
    let on_focus = ref_of(&page.content.text, "Open on focus");
    let one_round = "one: opened. two: refused. ";
    let sized_round = "sized: opened. ";

    ws.click(&opener, &two).await.unwrap();
    wait_for_log(&mut ws, &opener, &format!("refused. {one_round}")).await;
    ws.press(&opener, Some(&two), "Enter").await.unwrap();
    wait_for_log(&mut ws, &opener, &format!("{one_round}{one_round}")).await;
    ws.click(&opener, &sized).await.unwrap();
    wait_for_log(&mut ws, &opener, &format!("{one_round}{sized_round}")).await;
    // No ref: the key goes to what has the focus, still the button.
    ws.press(&opener, None, "Enter").await.unwrap();
    wait_for_log(&mut ws, &opener, &format!("{sized_round}{sized_round}")).await;
    // A person's click focuses the button with the activation, so its focus
    // handler may open a tab.
    ws.click(&opener, &on_focus).await.unwrap();
    wait_for_log(&mut ws, &opener, &format!("{sized_round}focus: opened. ")).await;

    let expected = ["?one", "?one", "?sized", "?sized", "?focus"];
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let tabs = ws.list_tabs().await.unwrap();
        let popups: Vec<_> = tabs.iter().filter(|t| t.tab != opener).collect();
        let queries: Vec<_> = popups
            .iter()
            .map(|t| t.url.rsplit('/').next().unwrap())
            .collect();
        let done = queries.iter().zip(expected).all(|(q, e)| q.ends_with(e));
        if (popups.len() == expected.len() && done) || Instant::now() >= deadline {
            assert_eq!(tabs.len(), 6, "{tabs:?}");
            assert!(done, "{tabs:?}");
            for popup in popups {
                assert_eq!(popup.opener.as_ref(), Some(&opener), "{popup:?}");
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// #534: a click the element refuses, gone or disabled since the snapshot,
/// gives the page no user activation, so the page cannot open a tab on its
/// strength.
#[tokio::test]
async fn a_refused_click_lets_the_page_open_no_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    for (mode, code) in [
        ("poll", ErrorCode::StaleRef),
        ("poll-disable", ErrorCode::NotInteractable),
    ] {
        let url = format!("{base}/popup-refusals.html?{mode}");
        let tab = ws.open_tab(Some(&url)).await.unwrap();
        let page = ws.snapshot(&tab).await.unwrap();
        let button = ref_of(&page.content.text, "Open two");
        // A resize changes the buttons. A new snapshot would refuse the old
        // ref before the engine sees it, so the click is the next call.
        let viewport = clast_browser_sdk::Viewport::new(640, 480, 1.0);
        ws.set_viewport(&tab, Some(viewport)).await.unwrap();
        let refused = ws.click(&tab, &button).await.unwrap_err();
        assert_eq!(refused.code(), Some(code), "{mode}: {refused:?}");
        // The page tries to open a tab every 100 ms.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let tabs = ws.list_tabs().await.unwrap();
        let listed: Vec<_> = tabs.iter().map(|t| &t.tab).collect();
        assert_eq!(listed, [&tab], "{mode}: {tabs:?}");
        ws.close_tab(&tab).await.unwrap();
    }
}

/// Waits up to 15 s until the text the page logs contains `wanted`.
async fn wait_for_log(ws: &mut Client, tab: &clast_browser_sdk::Tab, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let text = ws.snapshot(tab).await.unwrap().content.text;
        // A snapshot trims the text's trailing space.
        if text.contains(wanted.trim_end()) {
            return;
        }
        assert!(Instant::now() < deadline, "{wanted:?} in {text}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// #534: a popup that opens a tab and closes itself in the same click is
/// still named as that tab's opener.
#[tokio::test]
async fn a_popup_that_hands_off_and_closes_is_still_the_opener() {
    let (service, base) = (Service::start().await, fixtures().await);
    let mut ws = service.firefox_workspace().await;
    let first = ws
        .open_tab(Some(&format!("{base}/popup-relay.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&first).await.unwrap();
    ws.click(&first, &ref_of(&page.content.text, "Open relay"))
        .await
        .unwrap();
    let relay = wait_for_tab(&mut ws, "popup-relay.html?relay").await;
    assert_eq!(relay.opener.as_ref(), Some(&first), "{relay:?}");
    let page = ws.snapshot(&relay.tab).await.unwrap();
    // The relay closes itself as it opens the next tab, so the click's own
    // reply may report the tab gone.
    let _ = ws
        .click(&relay.tab, &ref_of(&page.content.text, "Hand off"))
        .await;
    let relayed = wait_for_tab(&mut ws, "popup-target.html?relayed").await;
    assert_eq!(relayed.opener.as_ref(), Some(&relay.tab), "{relayed:?}");
    // The relay did close: the opener named is a tab that is gone.
    let deadline = Instant::now() + Duration::from_secs(15);
    while ws
        .list_tabs()
        .await
        .unwrap()
        .iter()
        .any(|t| t.tab == relay.tab)
    {
        assert!(Instant::now() < deadline, "the relay closes");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let tabs = ws.list_tabs().await.unwrap();
    let relayed = tabs.iter().find(|t| t.tab == relayed.tab).unwrap();
    assert_eq!(relayed.opener.as_ref(), Some(&relay.tab), "{tabs:?}");
}

/// The listed tab whose URL ends with `url`, within 15 s.
async fn wait_for_tab(ws: &mut Client, url: &str) -> clast_browser_sdk::TabSummary {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let tabs = ws.list_tabs().await.unwrap();
        if let Some(tab) = tabs.into_iter().find(|t| t.url.ends_with(url)) {
            return tab;
        }
        assert!(Instant::now() < deadline, "{url} is listed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A page that hangs its own thread cannot hide a popup it opened: the host
/// lists tabs without running page script, so the announcement still comes.
#[tokio::test]
async fn a_popup_is_announced_while_its_opener_is_hung() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.firefox_token().await;
    let mut ws = Client::connect(&service.socket, &token).await.unwrap();
    let mut events = Client::connect(&service.socket, &token)
        .await
        .unwrap()
        .subscribe()
        .await
        .unwrap();
    let opener = ws
        .open_tab(Some(&format!("{base}/popup-then-hang.html")))
        .await
        .unwrap();
    let page = ws.snapshot(&opener).await.unwrap();
    // The page spins right after opening the popup; the click may time out.
    let button = ref_of(&page.content.text, "Open popup and hang");
    let click = ws.click(&opener, &button);
    let _ = tokio::time::timeout(Duration::from_secs(1), click).await;
    let popup = loop {
        let event = tokio::time::timeout(Duration::from_secs(15), events.next())
            .await
            .expect("a TabOpened for the popup")
            .unwrap()
            .unwrap();
        if let Event::TabOpened { tab, .. } = event
            && tab != opener.0
        {
            break tab;
        }
    };
    // The timed-out click ended its connection's use; list on a new one.
    let mut ws = Client::connect(&service.socket, &token).await.unwrap();
    let tabs = ws.list_tabs().await.unwrap();
    assert!(tabs.iter().any(|t| t.tab.0 == popup), "{tabs:?}");
}

/// The next frame `wanted` accepts.
async fn frame(
    watch: &mut clast_browser_sdk::Watch,
    wanted: impl Fn(&clast_browser_sdk::WatchFrame) -> bool,
) -> clast_browser_sdk::WatchFrame {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let frame = watch.next().await.unwrap().expect("the watch goes on");
            if wanted(&frame) {
                return frame;
            }
        }
    })
    .await
    .expect("a frame in time")
}

/// The desktop window's contract for a tab, on Firefox: a person watches it,
/// takes it over, the agent waits, and the same tab goes back.
#[tokio::test]
async fn a_person_watches_takes_over_and_hands_back_the_same_tab() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let owner = || Client::connect(&service.socket, &token);
    let grant = owner()
        .await
        .unwrap()
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let session = &grant.workspace;
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let tab = agent
        .open_tab(Some(&format!("{base}/drive-form.html")))
        .await
        .unwrap();
    let before = agent.snapshot(&tab).await.unwrap().content.text;
    let field = ref_of(&before, "Query");
    agent.fill(&tab, &field, "agent").await.unwrap();

    let mut watch = Watch::open(owner().await.unwrap(), session, &tab)
        .await
        .unwrap();
    let first = frame(&mut watch, |_| true).await;
    let css = first.css_size.expect("the viewport's size");
    assert!(css[0] > 100.0 && css[1] > 100.0, "{css:?}");

    let mut person = owner().await.unwrap();
    let state = person
        .browser()
        .watched_dialog(session, &tab)
        .await
        .unwrap();
    assert!(state.dialog.is_none() && !state.driving, "{state:?}");
    let click = |x, y| DriveInput::Click {
        x,
        y,
        count: 1,
        extend: false,
    };
    person
        .browser()
        .drive(session, &tab, click(200.0, 50.0))
        .await
        .unwrap();
    let typed = DriveInput::Text {
        text: " person".into(),
    };
    person.browser().drive(session, &tab, typed).await.unwrap();
    frame(&mut watch, |f| f.image != first.image).await;
    assert!(
        person
            .browser()
            .watched_dialog(session, &tab)
            .await
            .unwrap()
            .driving
    );
    let refused = agent.fill(&tab, &field, "late").await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));

    // Handed back with the button down.
    let down = DriveInput::Down {
        x: 400.0,
        y: 300.0,
        count: 1,
    };
    person.browser().drive(session, &tab, down).await.unwrap();
    person.browser().drive_end(session, &tab).await.unwrap();
    let stale = agent.fill(&tab, &field, "stale").await.unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::StaleRef));
    let after = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(after.contains("agent person"), "{after}");
    let field = ref_of(&after, "Query");
    let value = agent.fill(&tab, &field, "again").await.unwrap();
    assert_eq!(value.text, "again");

    // A window that goes away gives the tab back too.
    person
        .browser()
        .drive(session, &tab, click(40.0, 50.0))
        .await
        .unwrap();
    drop(person);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = agent.snapshot(&tab).await.unwrap().content.text;
        match agent.fill(&tab, &ref_of(&page, "Query"), "free").await {
            Ok(_) => break,
            Err(e) if e.code() == Some(ErrorCode::UnderHumanControl) => {}
            Err(e) if e.code() == Some(ErrorCode::StaleRef) => {}
            Err(e) => panic!("{e}"),
        }
        assert!(Instant::now() < deadline, "the tab stayed taken");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    agent.close_tab(&tab).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match watch.next().await {
                Ok(Some(_)) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("the watch ends with its tab");
    let ended = ended.unwrap_err().code();
    assert!(
        matches!(ended, Some(ErrorCode::UnknownTab | ErrorCode::TabClosed)),
        "{ended:?}"
    );
}

/// The dialog a watched tab has open now, waiting for one the page opens.
async fn dialog_in(
    person: &mut Client,
    session: &str,
    tab: &clast_browser_sdk::Tab,
) -> (u64, String) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = person.browser().watched_dialog(session, tab).await.unwrap();
        if let Some(open) = state.dialog {
            return (open.id, open.dialog.message.text);
        }
        assert!(Instant::now() < deadline, "no dialog");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A page's dialog stops its agent's call and nobody else, and whoever has
/// the tab answers it: the agent, or the person who took the tab over.
#[tokio::test]
async fn the_agent_and_the_person_answer_a_pages_dialogs() {
    let service = Service::start().await;
    let token = service.owner_token();
    let mut person = Client::connect(&service.socket, &token).await.unwrap();
    let grant = person
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let session = &grant.workspace;
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = "data:text/html,<body style='margin:0'>\
                <button style='width:200px;height:60px' \
                onclick=\"this.textContent = prompt('Name?', 'anon')\">Ask</button>\
                <button onclick=\"setTimeout(() => {this.textContent = confirm('Later?')}, 300)\">\
                Wait</button>";
    let tab = agent.open_tab(Some(page)).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;

    let asked = agent.click(&tab, &ref_of(&text, "Ask")).await.unwrap_err();
    let Error::DialogOpened(dialog) = asked else {
        panic!("no dialog: {asked}");
    };
    assert_eq!(dialog.message.text, "Name?");
    assert_eq!(dialog.default_prompt.unwrap().text, "anon");
    let refused = agent.click(&tab, &ref_of(&text, "Wait")).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen));
    agent.answer_dialog(&tab, true, Some("Ada")).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    let ada = ref_of(&text, "Ada");
    let none = agent.answer_dialog(&tab, true, None).await.unwrap_err();
    assert_eq!(none.code(), Some(ErrorCode::NoDialog));

    // One the page opens on its own reaches the person who watches, and
    // stays for the agent when the person hands the tab back.
    agent.click(&tab, &ref_of(&text, "Wait")).await.unwrap();
    let (_, message) = dialog_in(&mut person, session, &tab).await;
    assert_eq!(message, "Later?");
    let refused = agent.click(&tab, &ada).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::DialogOpen));
    agent.answer_dialog(&tab, false, None).await.unwrap();

    let click = DriveInput::Click {
        x: 20.0,
        y: 20.0,
        count: 1,
        extend: false,
    };
    let asked = person
        .browser()
        .drive(session, &tab, click)
        .await
        .unwrap_err();
    assert!(matches!(asked, Error::DialogOpened(_)), "{asked}");
    let (id, _) = dialog_in(&mut person, session, &tab).await;
    let late = person
        .browser()
        .answer_watched_dialog(session, &tab, id + 1, true, None);
    assert_eq!(late.await.unwrap_err().code(), Some(ErrorCode::NoDialog));
    let answered = person
        .browser()
        .answer_watched_dialog(session, &tab, id, true, Some("Grace".into()))
        .await
        .unwrap();
    assert!(
        answered.dialog.is_none() && answered.driving,
        "{answered:?}"
    );
    person.browser().drive_end(session, &tab).await.unwrap();
    let text = agent.snapshot(&tab).await.unwrap().content.text;
    assert!(text.contains("Grace"), "{text}");
    assert!(text.contains("false"), "{text}");
}

/// A person who opens an address that never answers can stop it, or hand the
/// tab back at once.
#[tokio::test]
async fn a_person_sees_that_a_tab_loads_and_stops_it() {
    let (service, base) = (Service::start().await, fixtures().await);
    let never = never_answers().await;
    let token = service.owner_token();
    let mut person = Client::connect(&service.socket, &token).await.unwrap();
    let grant = person
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let session = &grant.workspace;
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let page = format!("{base}/counter.html");
    let tab = agent.open_tab(Some(&page)).await.unwrap();
    let state = person
        .browser()
        .watched_dialog(session, &tab)
        .await
        .unwrap();
    assert!(!state.opening && !state.loading, "{state:?}");

    for stop in [true, false] {
        let started = Instant::now();
        let go = DriveInput::Navigate { url: never.clone() };
        person.browser().drive(session, &tab, go).await.unwrap();
        loop {
            let state = person
                .browser()
                .watched_dialog(session, &tab)
                .await
                .unwrap();
            if state.opening && state.loading {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if stop {
            person
                .browser()
                .drive(session, &tab, DriveInput::Stop)
                .await
                .unwrap();
            let state = person
                .browser()
                .watched_dialog(session, &tab)
                .await
                .unwrap();
            assert!(!state.opening && !state.loading, "{state:?}");
        }
        person.browser().drive_end(session, &tab).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "it waited");
        let text = agent.snapshot(&tab).await.unwrap().content.text;
        assert!(text.contains("Count: 0"), "{text}");
    }
}

/// Firefox does not say whether a tab can go back: it is asked, and a tab with
/// nowhere to go stays with its agent.
#[tokio::test]
async fn a_history_button_takes_a_firefox_tab_only_when_it_leads_somewhere() {
    let (service, base) = (Service::start().await, fixtures().await);
    let token = service.owner_token();
    let mut person = Client::connect(&service.socket, &token).await.unwrap();
    let grant = person
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Firefox))
        .await
        .unwrap();
    let session = &grant.workspace;
    let mut agent = Client::connect(&service.socket, &grant.token)
        .await
        .unwrap();
    let first = format!("{base}/counter.html");
    let tab = agent.open_tab(Some(&first)).await.unwrap();
    let nowhere = person
        .browser()
        .drive(session, &tab, DriveInput::Forward)
        .await;
    assert_eq!(
        nowhere.unwrap_err().code(),
        Some(ErrorCode::NavigationFailed)
    );
    let second = format!("{base}/form.html");
    agent.navigate(&tab, &second).await.unwrap();

    person
        .browser()
        .drive(session, &tab, DriveInput::Back)
        .await
        .unwrap();
    let refused = agent.navigate(&tab, &second).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::UnderHumanControl));
    person.browser().drive_end(session, &tab).await.unwrap();
    // The step back is answered before the page is there, and a snapshot
    // taken as it arrives is refused.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let page = agent.snapshot(&tab).await.map(|page| page.content.text);
        if page.as_ref().is_ok_and(|text| text.contains("Count: 0")) {
            return;
        }
        assert!(Instant::now() < deadline, "{page:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
