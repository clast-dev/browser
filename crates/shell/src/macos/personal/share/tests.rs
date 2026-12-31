use std::sync::Mutex;

use clast_browser_engine_fake::FakeEngine;
use clast_browser_sdk::{Gesture, JoinRole, NoteStatus, Origin, Role, Unit, UploadSource};
use clast_browser_view::personal::{DriveInput, Personal};

use super::*;
use crate::watched_notes::{self, Command as NotesCommand};
use crate::{Frame, NotesAction, PickerState, TabCommand};
use clast_browser_kit::tabs::TabChange;

/// Counts its loads, so that a reload shows; the title follows the field.
const PAGE: &str = "<!doctype html><title>start</title>
        <input aria-label='Name' oninput='document.title = this.value + n'>
        <button onclick='document.title = confirm(\"Sure?\") ? \"yes\" : \"no\"'>Ask</button>
        <button onclick='document.title = \"clicked\" + n'>Go</button>
        <a href='other.html' target='_blank'>Open</a>
        <input type=file multiple aria-label='Files' onchange='document.title =
            [...this.files].map(f => f.name + \":\" + f.size).join(\" \")'>
        <button id=pad style='position:absolute;top:3000px;left:50px;width:200px;height:200px;
            border:0;padding:0'>Pad</button>
        <script>
            const n = sessionStorage.n = +(sessionStorage.n || 0) + 1;
            const at = e => {
                const box = pad.getBoundingClientRect();
                return Math.round(e.clientX - box.x) + ',' + Math.round(e.clientY - box.y)
                    + (e.shiftKey ? 'S' : '');
            };
            pad.onmousedown = e => { document.title = 'down ' + at(e) };
            document.onmouseup = e => {
                if (document.title.startsWith('down')) document.title += ' up ' + at(e);
            };
        </script>";

struct Fixture {
    dir: tempfile::TempDir,
    endpoint: Endpoint,
    service: Arc<clast_browser_service::Service>,
    personal: Personal,
    relays: Relays,
    updates: mpsc::Receiver<Update>,
}

impl Fixture {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint {
            socket: dir.path().join("browser.sock"),
            state_dir: Some(dir.path().to_owned()),
            token: None,
            host_token: None,
        };
        let files = dir.path().join("files");
        let (service, owner) = clast_browser_service::Service::new(FakeEngine, files);
        std::fs::write(dir.path().join("owner-token"), owner).unwrap();
        let listener = tokio::net::UnixListener::bind(&endpoint.socket).unwrap();
        tokio::spawn(service.clone().serve(listener));
        std::fs::write(dir.path().join("page.html"), PAGE).unwrap();
        std::fs::write(dir.path().join("other.html"), "<title>other</title>").unwrap();
        let (sender, updates) = mpsc::channel(256);
        Self {
            relays: Relays::new(Some(endpoint.clone()), sender),
            personal: Personal::new(dir.path().to_owned()),
            endpoint,
            service,
            updates,
            dir,
        }
    }

    /// Shares `tab` with a new agent, and what that agent calls it.
    async fn claim(&mut self, tab: &Tab) -> (Client, Tab) {
        let code = self.copy(tab).await;
        let agent = Client::claim_tab(&self.endpoint.socket, &code).await;
        let agent = agent.unwrap();
        self.state(|shared| shared.claimed).await;
        let Role::Tab { tab, .. } = agent.role().clone() else {
            panic!("a tab grant")
        };
        (agent, Tab(tab))
    }

    async fn open(&mut self) -> Tab {
        let page = self.personal.open().await.unwrap();
        let file = self.dir.path().join("page.html");
        let url = url::Url::from_file_path(file).unwrap();
        let context = self.personal.context_for(&page).unwrap();
        context.navigate(&page, url.as_str()).await.unwrap();
        Tab(page.0)
    }

    fn run(&mut self, tab: &Tab, command: Command) {
        let page = TabId(tab.0.clone());
        let context = self.personal.context_for(&page).unwrap();
        self.relays.run(tab.clone(), command, context);
    }

    async fn title(&self, tab: &Tab) -> String {
        let page = TabId(tab.0.clone());
        let context = self.personal.context_for(&page).unwrap();
        context.tab_info(&page).await.unwrap().title
    }

    /// Waits until the title is `wanted`: it arrives by event, after the
    /// answer to what changed it.
    async fn titled(&self, tab: &Tab, wanted: &str) {
        self.titled_as(tab, |title| title == wanted).await;
    }

    /// Waits for the page of a tab that the link opened. The tab is known
    /// before: a snapshot is refused when the page commits meanwhile.
    async fn loaded(&self, tab: &Tab) {
        self.titled(tab, "other").await;
    }

    async fn titled_as(&self, tab: &Tab, wanted: impl Fn(&str) -> bool) {
        let titled = async {
            while !wanted(&self.title(tab).await) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), titled)
            .await
            .is_err()
        {
            panic!("the title is {:?}", self.title(tab).await);
        }
    }

    /// The first reply `wanted` picks, within 10 seconds.
    async fn reply<T>(&mut self, mut wanted: impl FnMut(ShareReply) -> Option<T>) -> T {
        let picked = async {
            loop {
                let update = self.updates.recv().await.expect("a relay runs");
                if let Update::Personal(Reply::Share(_, reply)) = update
                    && let Some(picked) = wanted(reply)
                {
                    return picked;
                }
            }
        };
        let picked = tokio::time::timeout(Duration::from_secs(10), picked).await;
        picked.expect("the relay answers in time")
    }

    async fn copy(&mut self, tab: &Tab) -> String {
        self.run(tab, Command::Copy { notes: false });
        self.reply(|reply| match reply {
            ShareReply::Copied { code, .. } => Some(code),
            ShareReply::Failed(error) => panic!("{error}"),
            _ => None,
        })
        .await
    }

    async fn state(&mut self, wanted: impl Fn(&Shared) -> bool) -> Shared {
        self.reply(|reply| match reply {
            ShareReply::State(shared) if wanted(&shared) => Some(shared),
            _ => None,
        })
        .await
    }

    async fn ended(&mut self) {
        self.reply(|reply| matches!(reply, ShareReply::Ended).then_some(()))
            .await;
    }

    async fn sessions(&self) -> usize {
        let mut owner = self.endpoint.driver().await.unwrap();
        let listed = owner.browser().list_sessions().await.unwrap();
        listed.len()
    }

    /// Waits until the service has no workspace left.
    async fn forgotten(&self) {
        let none = async {
            while self.sessions().await > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let none = tokio::time::timeout(Duration::from_secs(5), none).await;
        none.expect("the workspace ends with its share");
    }
}

fn code<T>(result: Result<T, Error>) -> Option<ErrorCode> {
    result.err().expect("the call is refused").code()
}

/// The ref of the element `line` names in a snapshot of `tab`.
async fn find(agent: &mut Client, tab: &Tab, line: &str) -> String {
    let text = agent.snapshot(tab).await.unwrap().content.text;
    let found = text.lines().find(|l| l.contains(line));
    let found = found.unwrap_or_else(|| panic!("no {line} in {text}"));
    let start = found.find("[ref=").expect("a ref") + 5;
    found[start..].split(']').next().unwrap().to_owned()
}

#[tokio::test]
async fn only_the_shared_tab_is_reached_and_only_while_it_is_shared() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let private = f.open().await;
    // A form half filled by the person.
    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let click = DriveInput::Click {
        at: [20.0, 20.0],
        count: 1,
        extend: false,
    };
    context.drive(&page, &click).await.unwrap();
    let typed = DriveInput::Text("Ada".into());
    context.drive(&page, &typed).await.unwrap();
    f.titled(&shared, "Ada1").await;
    assert_eq!(f.sessions().await, 0, "the service knows of neither tab");

    let old = f.copy(&shared).await;
    let current = f.copy(&shared).await;
    let socket = f.endpoint.socket.clone();
    let replaced = Client::claim_tab(&socket, &old).await;
    assert_eq!(code(replaced), Some(ErrorCode::InvalidCode));
    let grant = Client::pair(&socket)
        .await
        .unwrap()
        .claim_tab_grant(&current)
        .await
        .unwrap();
    let mut agent = Client::connect(&socket, &grant.token).await.unwrap();
    let again = Client::claim_tab(&socket, &current).await;
    assert_eq!(code(again), Some(ErrorCode::InvalidCode));
    let state = f.state(|shared| shared.claimed).await;
    assert!(state.pages.contains_key(&shared) && !state.pages.contains_key(&private));

    let Role::Tab { tab, .. } = agent.role().clone() else {
        panic!("a tab grant")
    };
    let tab = Tab(tab);
    let listed = agent.list_tabs().await.unwrap();
    assert_eq!(listed.iter().map(|t| &t.tab).collect::<Vec<_>>(), [&tab]);
    assert_eq!(listed[0].title.text, "Ada1");
    let other = Tab(format!("p-{}", private.0));
    for tab in [&other, &private] {
        assert_eq!(code(agent.snapshot(tab).await), Some(ErrorCode::Forbidden));
    }

    let go = find(&mut agent, &tab, "Go").await;
    agent.click(&tab, &go).await.unwrap();
    assert_eq!(
        f.title(&shared).await,
        "clicked1",
        "the page did not reload"
    );
    let field = find(&mut agent, &tab, "Name").await;
    agent.fill(&tab, &field, "Grace").await.unwrap();
    f.titled(&shared, "Grace1").await;

    f.run(&shared, Command::Hold(true));
    f.state(|state| state.pages[&shared].held).await;
    let held = agent.click(&tab, &go).await;
    assert_eq!(code(held), Some(ErrorCode::UnderHumanControl));
    f.run(&shared, Command::Hold(false));
    f.state(|state| !state.pages[&shared].held).await;
    let go = find(&mut agent, &tab, "Go").await;
    agent.click(&tab, &go).await.unwrap();

    f.run(&shared, Command::Stop);
    f.ended().await;
    assert!(agent.snapshot(&tab).await.is_err());
    let back = Client::connect(&socket, &grant.token).await;
    assert_eq!(code(back), Some(ErrorCode::Unauthorized));
    f.forgotten().await;
    f.titled(&shared, "clicked1").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn an_agent_answers_dialogs_and_follows_tabs_its_page_opens() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;

    let ask = find(&mut agent, &tab, "Ask").await;
    let asked = agent.click(&tab, &ask).await;
    assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
    agent.answer_dialog(&tab, true, None).await.unwrap();
    f.titled(&shared, "yes").await;

    let link = find(&mut agent, &tab, "Open").await;
    agent.click(&tab, &link).await.unwrap();
    // The window's actor does this when Chromium names a new page.
    let opened = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            f.personal.sync_pages().await;
            let listed = agent.list_tabs().await.unwrap();
            if let Some(opened) = listed.into_iter().find(|t| t.tab != tab) {
                return opened;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the agent sees the tab its click opened");
    assert_eq!(opened.opener.as_ref(), Some(&tab));
    let popup = Tab(opened.tab.0.strip_prefix("p-").unwrap().to_owned());
    f.loaded(&popup).await;
    agent.snapshot(&opened.tab).await.unwrap();

    // Closing the shared tab ends access to both.
    let page = TabId(shared.0.clone());
    f.personal.close(&page).await.unwrap();
    f.ended().await;
    assert!(agent.snapshot(&opened.tab).await.is_err());
    f.relays.end().await;
    f.personal.shutdown().await;
}

/// Passes on what the window and the service at `service` say, but answers
/// the page's first dialog itself and keeps the agent's answer back until
/// the window told of the second one.
async fn replaces_the_first_dialog(
    listener: tokio::net::UnixListener,
    service: std::path::PathBuf,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    const OWN: u64 = 1 << 40;
    while let Ok((window, _)) = listener.accept().await {
        let service = tokio::net::UnixStream::connect(&service).await.unwrap();
        let (from_window, mut to_window) = window.into_split();
        let (from_service, mut to_service) = service.into_split();
        let replaced = Arc::new(tokio::sync::Notify::new());
        let told = replaced.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(from_window).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let said: serde_json::Value = serde_json::from_str(&line).unwrap();
                if said["type"] == "host_reply" && said["id"] == OWN {
                    continue;
                }
                let _ = to_service.write_all(format!("{line}\n").as_bytes()).await;
                if said["event"]["dialog"]["message"] == "Second?" {
                    told.notify_one();
                }
            }
        });
        tokio::spawn(async move {
            let mut lines = BufReader::new(from_service).lines();
            let mut first = true;
            while let Ok(Some(line)) = lines.next_line().await {
                let mut said: serde_json::Value = serde_json::from_str(&line).unwrap();
                if said["call"]["kind"] == "answer_dialog" && std::mem::take(&mut first) {
                    said["id"] = OWN.into();
                    let _ = to_window.write_all(format!("{said}\n").as_bytes()).await;
                    replaced.notified().await;
                }
                let _ = to_window.write_all(format!("{line}\n").as_bytes()).await;
            }
        });
    }
}

/// #815
#[tokio::test]
async fn an_answer_never_reaches_the_dialog_that_replaced_its_own() {
    let mut f = Fixture::start().await;
    let through = f.dir.path().join("through.sock");
    let listener = tokio::net::UnixListener::bind(&through).unwrap();
    let service = f.endpoint.socket.clone();
    tokio::spawn(replaces_the_first_dialog(listener, service));
    let (sender, updates) = mpsc::channel(256);
    let endpoint = Endpoint {
        socket: through,
        ..f.endpoint.clone()
    };
    (f.relays, f.updates) = (Relays::new(Some(endpoint), sender), updates);
    let shared = f.open().await;
    let page = TabId(shared.0.clone());
    let asks = "data:text/html,<title>start</title><button onclick=\"document.title = \
                [confirm('First?'), confirm('Second?')]\">Ask</button>";
    let context = f.personal.context_for(&page).unwrap();
    context.navigate(&page, asks).await.unwrap();
    let (mut agent, tab) = f.claim(&shared).await;

    let ask = find(&mut agent, &tab, "Ask").await;
    let asked = agent.click(&tab, &ask).await;
    assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
    let late = agent.answer_dialog(&tab, true, None).await;
    assert_eq!(code(late), Some(ErrorCode::NoDialog));
    let refused = agent.click(&tab, &ask).await.unwrap_err();
    assert!(refused.to_string().contains("Second?"), "{refused}");
    agent.answer_dialog(&tab, false, None).await.unwrap();
    f.titled(&shared, "true,false").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_tab_shown_during_an_agents_dialog_waits_for_the_answer() {
    use crate::macos::watch::{Stream, WatchUpdate, Watching};
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let ask = find(&mut agent, &tab, "Ask").await;
    let asked = agent.click(&tab, &ask).await;
    assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");

    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let (_watch, start) = Watching::personal(shared.clone());
    let (sender, mut shown) = mpsc::channel(64);
    let _stream = Stream::personal(context, start, sender);
    // Longer than the window tries to start a stream for.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    agent.answer_dialog(&tab, true, None).await.unwrap();
    let (mut notices, mut over, mut frame) = (0, false, false);
    let streams = async {
        while !(over && frame) {
            match shown.recv().await.unwrap() {
                Update::Personal(Reply::DialogWaits(_, said)) => match said {
                    Some(_) => notices += 1,
                    None => over = true,
                },
                Update::Watch(_, WatchUpdate::Frame) => frame = true,
                Update::Watch(_, WatchUpdate::Ended(why)) => panic!("{why}"),
                _ => {}
            }
        }
    };
    let streams = tokio::time::timeout(Duration::from_secs(10), streams).await;
    streams.expect("the page streams once the agent answered");
    assert_eq!(notices, 1);
    f.titled(&shared, "yes").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn an_agents_pointer_keys_and_files_reach_the_shared_page() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;

    // Below the fold: the pointer scrolls it into view first.
    let pad = find(&mut agent, &tab, "Pad").await;
    let mut point = async |gesture| {
        agent
            .pointer(&tab, &pad, gesture, Origin::Content, Unit::Px)
            .await
    };
    point(Gesture::Click { x: 10.0, y: 20.0 }).await.unwrap();
    f.titled(&shared, "down 10,20 up 10,20").await;
    let path = vec![[5.0, 5.0], [30.0, 40.0]];
    point(Gesture::Drag { path }).await.unwrap();
    f.titled(&shared, "down 5,5 up 30,40").await;
    let outside = point(Gesture::Click { x: 900.0, y: 5.0 }).await;
    assert_eq!(code(outside), Some(ErrorCode::OutsideBox));

    // An element's picture says how its pixels map onto the element.
    let area = clast_browser_sdk::Area::Element(pad.clone());
    let shot = agent.screenshot_of(&tab, area).await.unwrap();
    assert!(shot.element.is_some());

    let field = find(&mut agent, &tab, "Name").await;
    agent.click(&tab, &field).await.unwrap();
    agent.key_down(&tab, "Shift").await.unwrap();
    let click = Gesture::Click { x: 10.0, y: 20.0 };
    let held = agent.pointer(&tab, &pad, click, Origin::Content, Unit::Px);
    held.await.unwrap();
    f.titled(&shared, "down 10,20S up 10,20S").await;
    agent.click(&tab, &field).await.unwrap();
    agent.press(&tab, None, "a").await.unwrap();
    agent.key_up(&tab, "Shift").await.unwrap();
    f.titled_as(&shared, |t| t.eq_ignore_ascii_case("a1")).await;

    let chooser = find(&mut agent, &tab, "Files").await;
    let file = |name: &str, bytes: &[u8]| UploadSource {
        name: name.into(),
        mime: "text/plain".into(),
        bytes: bytes.to_vec(),
    };
    // An empty file has no bytes to send, wherever it stands.
    let files = [
        file("none.txt", b""),
        file("a.txt", b"hello"),
        file("last.txt", b""),
    ];
    agent.upload(&tab, &chooser, &files).await.unwrap();
    f.titled(&shared, "none.txt:0 a.txt:5 last.txt:0").await;

    // An agent that leaves with the button down does not leave it down.
    let pad = find(&mut agent, &tab, "Pad").await;
    let down = Gesture::Down { x: 5.0, y: 5.0 };
    let held = agent.pointer(&tab, &pad, down, Origin::Content, Unit::Px);
    held.await.unwrap();
    f.run(&shared, Command::Stop);
    f.ended().await;
    f.titled_as(&shared, |t| t.contains(" up ")).await;
    f.personal.shutdown().await;
}

/// #919: the window knows what the password fields of the person's page held, and
/// the service does not.
#[tokio::test]
async fn an_agent_sees_no_password_that_the_shared_page_copied() {
    const LOGIN: &str = "<!doctype html><title>Login</title>
        <input type=password aria-label='Code' id=code>
        <button onclick='copy()'>Copy</button>
        <button onclick='alert(document.title)'>Say</button>
        <p id=copied>Nothing</p>
        <script>
            function copy() {
                copied.dataset.testid = document.title = `Key ${code.value}`;
                history.pushState({}, '', `#${code.value}`);
                code.remove();
            }
        </script>";
    let mut f = Fixture::start().await;
    std::fs::write(f.dir.path().join("page.html"), LOGIN).unwrap();
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let field = find(&mut agent, &tab, "Code").await;
    agent.fill(&tab, &field, "Hunter22").await.unwrap();
    let copy = find(&mut agent, &tab, "Copy").await;
    agent.click(&tab, &copy).await.unwrap();
    f.titled(&shared, "Key Hunter22").await;
    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    while !context.tab_info(&page).await.unwrap().url.contains('#') {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let snapshot = agent.snapshot(&tab).await.unwrap();
    assert!(!format!("{snapshot:?}").contains("Hunter"), "{snapshot:?}");
    let info = agent.tab_info(&tab).await.unwrap();
    assert!(info.url.ends_with("page.html#[secret]"), "{info:?}");
    assert_eq!(info.title.text, "Key [secret]");
    let listed = agent.list_tabs().await.unwrap();
    assert_eq!(listed[0].url, info.url);

    let target = clast_browser_sdk::Target::Selector("#copied".into());
    let read = agent.inspect().element(&tab, target, None, None).await;
    let read = read.unwrap();
    assert!(read.html.contains("Key [secret]"), "{read:?}");
    assert!(!format!("{read:?}").contains("Hunter"), "{read:?}");

    let say = find(&mut agent, &tab, "Say").await;
    let said = agent.click(&tab, &say).await;
    let Err(clast_browser_sdk::Error::DialogOpened(dialog)) = said else {
        panic!("the click opens a dialog: {said:?}")
    };
    assert_eq!(dialog.message.text, "Key [secret]");
    agent.answer_dialog(&tab, true, None).await.unwrap();
    f.personal.shutdown().await;
}

/// #1021: nor does a feature let in there, which may read what the page logged
/// and sent.
#[tokio::test]
async fn a_feature_sees_no_password_in_the_console_and_traffic_of_the_shared_page() {
    const LOGIN: &str = "<!doctype html><title>Login</title>
        <input type=password aria-label='Code' id=code>
        <button onclick='send(code.value)'>Send</button>
        <script>
            async function send(value) {
                console.log(`typed ${value}`);
                const init = { method: 'POST', headers: { 'x-code': value }, body: value };
                await (await fetch('/echo?q=' + value, init)).text();
                await (await fetch('/raw?q=' + value)).arrayBuffer();
                document.title = 'sent';
            }
        </script>";
    let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = site.accept().await.unwrap();
            let mut read = Vec::new();
            let request = loop {
                let more = tokio::io::AsyncReadExt::read_buf(&mut stream, &mut read);
                let ended = more.await.unwrap() == 0;
                let request = String::from_utf8_lossy(&read);
                let sent = request.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    !head.starts_with("POST") || body.len() == "Hunter22".len()
                });
                if ended || sent {
                    break request.into_owned();
                }
            };
            let path = request.split(' ').nth(1).unwrap_or_default();
            let (kind, body) = match path.split_once("?q=") {
                Some(("/echo", q)) => ("application/json", format!("{{\"echo\":\"{q}\"}}")),
                Some((_, q)) => ("application/octet-stream", format!("\0{q}\0")),
                None => ("text/html", LOGIN.to_owned()),
            };
            let head = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: {kind}");
            let all = format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let sent = tokio::io::AsyncWriteExt::write_all(&mut stream, all.as_bytes());
            sent.await.unwrap();
        }
    });
    let mut f = Fixture::start().await;
    let told = f.tap();
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    agent.navigate(&tab, &url).await.unwrap();
    let field = find(&mut agent, &tab, "Code").await;
    agent.click(&tab, &field).await.unwrap();
    // The person types it, so that no agent tells the service.
    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let typed = DriveInput::Text("Hunter22".into());
    context.drive(&page, &typed).await.unwrap();
    let send = find(&mut agent, &tab, "Send").await;
    agent.click(&tab, &send).await.unwrap();
    f.titled(&shared, "sent").await;

    let mut owner = f.endpoint.driver().await.unwrap();
    let id = owner.browser().list_sessions().await.unwrap()[0].id.clone();
    let grant = owner
        .browser()
        .issue_grant(&id, "feature", JoinRole::Feature);
    let token = grant.await.unwrap().token;
    let mut feature = Client::connect(&f.endpoint.socket, &token).await.unwrap();
    let console = feature.inspect().console(&tab, None).await.unwrap();
    let console = format!("{console:?}");
    assert!(console.contains("typed [secret]"), "{console}");
    let network = feature.inspect().network(&tab, Default::default()).await;
    let network = network.unwrap();
    let request = |path: &str| {
        let found = network.requests.iter().find(|r| r.url.contains(path));
        found.unwrap_or_else(|| panic!("no {path} in {network:?}"))
    };
    let (echo, raw) = (request("/echo"), request("/raw"));
    assert!(echo.url.ends_with("/echo?q=[secret]"), "{echo:?}");
    let details = feature
        .inspect()
        .request_details(&tab, &echo.id, None)
        .await;
    let details = format!("{:?}", details.unwrap());
    assert!(details.contains("x-code"), "{details}");
    let body = feature.inspect().response_body(&tab, &echo.id, None).await;
    let body = format!("{:?}", body.unwrap());
    assert!(body.contains("[secret]"), "{body}");
    let refused = feature.inspect().response_body(&tab, &raw.id, None).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("it holds a typed password"), "{refused}");
    for shown in [console, format!("{network:?}"), details, body] {
        assert!(!shown.contains("Hunter"), "{shown}");
    }
    // Nor does the service get it, also not in a sent body's base64.
    let told = String::from_utf8_lossy(&told.lock().unwrap()).into_owned();
    assert!(told.contains("typed [secret]"), "{told}");
    assert!(
        !told.contains("Hunter") && !told.contains("SHVudGVy"),
        "{told}"
    );
    f.personal.shutdown().await;
}

impl Fixture {
    /// What the window tells the service from now on.
    fn tap(&mut self) -> Arc<Mutex<Vec<u8>>> {
        let service = self.endpoint.socket.clone();
        let mut endpoint = self.endpoint.clone();
        endpoint.socket = self.dir.path().join("tap.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint.socket).unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        tokio::spawn(async move {
            while let Ok((window, _)) = listener.accept().await {
                let service = tokio::net::UnixStream::connect(&service).await.unwrap();
                let (mut from_window, mut to_window) = window.into_split();
                let (mut from_service, mut to_service) = service.into_split();
                let heard = heard.clone();
                tokio::spawn(async move {
                    let mut part = vec![0; 64 << 10];
                    while let Ok(n @ 1..) =
                        tokio::io::AsyncReadExt::read(&mut from_window, &mut part).await
                    {
                        heard.lock().unwrap().extend(&part[..n]);
                        let sent = tokio::io::AsyncWriteExt::write_all(&mut to_service, &part[..n]);
                        if sent.await.is_err() {
                            break;
                        }
                    }
                });
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut from_service, &mut to_window).await;
                });
            }
        });
        let (sender, updates) = mpsc::channel(256);
        self.relays = Relays::new(Some(endpoint), sender);
        self.updates = updates;
        told
    }

    /// The page the person opens from `tab`'s link.
    async fn follow_link(&mut self, tab: &Tab) -> Tab {
        let page = TabId(tab.0.clone());
        let context = self.personal.context_for(&page).unwrap().clone();
        let before = self.personal.sync_pages().await;
        assert!(before.0.is_empty(), "nothing opened yet");
        // The link takes the focus after the field and the two buttons.
        let field = DriveInput::Click {
            at: [20.0, 20.0],
            count: 1,
            extend: false,
        };
        context.drive(&page, &field).await.unwrap();
        for key in ["Tab", "Tab", "Tab", "Enter"] {
            let key = DriveInput::Key(key.parse().unwrap());
            context.drive(&page, &key).await.unwrap();
        }
        let opened = async {
            loop {
                let (opened, _) = self.personal.sync_pages().await;
                if let Some(page) = opened.into_iter().next() {
                    return Tab(page.0);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let opened = tokio::time::timeout(Duration::from_secs(10), opened).await;
        opened.expect("the link opens a tab")
    }
}

#[tokio::test]
async fn an_agent_reaches_no_tab_opened_before_its_code() {
    let named = |page: &Tab| Tab(format!("p-{}", page.0));
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let earlier = f.follow_link(&shared).await;
    f.copy(&shared).await;
    let between = f.follow_link(&shared).await;
    // Claims a new code, made right after that tab opened.
    let (mut agent, tab) = f.claim(&shared).await;
    let later = f.follow_link(&shared).await;
    let reached = f.state(|shared| shared.pages.contains_key(&later)).await;
    for out in [&earlier, &between] {
        assert!(!reached.pages.contains_key(out));
        let refused = agent.snapshot(&named(out)).await;
        assert_eq!(code(refused), Some(ErrorCode::Forbidden));
    }
    let listed = agent.list_tabs().await.unwrap();
    let listed: Vec<_> = listed.into_iter().map(|t| t.tab).collect();
    assert_eq!(listed, [tab, named(&later)]);
    f.personal.shutdown().await;
}

#[tokio::test]
async fn the_person_holds_a_page_against_every_agent_that_reaches_it() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut first, tab) = f.claim(&shared).await;
    let popup = f.follow_link(&shared).await;
    f.state(|state| state.pages.contains_key(&popup)).await;
    f.run(&popup, Command::Hold(true));
    f.state(|state| state.pages[&popup].held).await;

    // The person still has it when the next agent comes with its own code.
    let (mut second, own) = f.claim(&popup).await;
    for agent in [&mut first, &mut second] {
        let refused = agent.navigate(&own, "about:blank").await;
        assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    }
    f.run(&popup, Command::Hold(false));
    f.state(|state| state.pages.get(&popup).is_some_and(|page| !page.held))
        .await;
    second.navigate(&own, "about:blank").await.unwrap();
    first.snapshot(&own).await.unwrap();
    assert!(second.snapshot(&tab).await.is_err(), "only its own tab");

    // Each share names its own agent, whichever acted last.
    f.run(&popup, Command::Hold(false));
    let mut agents = Vec::new();
    while agents.len() < 2 {
        let state = f.state(|state| state.pages.contains_key(&popup)).await;
        let agent = state.agent.expect("an agent claimed it").grant;
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }

    // The end of one share changes nothing for the other.
    f.run(&shared, Command::Stop);
    f.ended().await;
    assert!(first.snapshot(&own).await.is_err());
    second.snapshot(&own).await.unwrap();
    f.personal.shutdown().await;
}

/// The notes of `tab` in the workspace that serves it, as the window runs
/// them.
struct Notes {
    commands: mpsc::UnboundedSender<NotesCommand>,
    updates: mpsc::Receiver<watched_notes::Update>,
    tab: Tab,
}

impl Notes {
    async fn on(f: &mut Fixture, tab: &Tab) -> Self {
        let (known, workspace) = oneshot::channel();
        f.run(tab, Command::Annotate(known));
        let workspace = workspace.await.expect("the service knows the tab");
        let endpoint = clast_browser_sdk::LocalEndpoint::from(&f.endpoint);
        let made = Some(workspace.created_ms);
        let (commands, received) = mpsc::unbounded_channel();
        let (sender, updates) = mpsc::channel(64);
        let tab = service_tab(&TabId(tab.0.clone()));
        tokio::spawn(watched_notes::run(
            endpoint.for_session(&workspace.id, made),
            workspace.id,
            tab.clone(),
            received,
            sender,
            |update| update,
        ));
        Self {
            commands,
            updates,
            tab,
        }
    }

    async fn see(&mut self, ready: impl Fn(&Frame) -> bool) -> Frame {
        let seen = async {
            loop {
                let update = self.updates.recv().await.expect("the notes still run");
                assert_eq!(update.error, None);
                if ready(&update.frame) {
                    return update.frame;
                }
            }
        };
        let seen = tokio::time::timeout(Duration::from_secs(10), seen).await;
        seen.expect("the notes change in time")
    }

    fn act(&self, action: NotesAction) {
        self.commands.send(NotesCommand::Act(action)).ok().unwrap();
    }

    async fn pick(&mut self) -> PickerState {
        self.act(NotesAction::Annotate(self.tab.clone()));
        let tab = self.tab.clone();
        let picker = |frame: &Frame| frame.notes().picker(&tab).cloned();
        self.see(|frame| picker(frame) == Some(PickerState::Picking))
            .await;
        // The first field of the page.
        let click = clast_browser_sdk::DriveInput::Click {
            x: 20.0,
            y: 20.0,
            count: 1,
            extend: false,
        };
        self.commands.send(NotesCommand::Input(click)).ok().unwrap();
        let frame = self
            .see(|frame| matches!(picker(frame), Some(PickerState::Picked { .. })))
            .await;
        picker(&frame).unwrap()
    }

    /// Writes `text` beside the page's first field.
    async fn write(&mut self, text: &str) {
        self.pick().await;
        self.act(NotesAction::Queue {
            tab: self.tab.clone(),
            text: text.into(),
        });
        let written = |frame: &Frame| frame.notes().items().iter().any(|note| note.text == text);
        self.see(written).await;
    }
}

#[tokio::test]
async fn a_note_stays_private_until_the_person_hands_it_over() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let mut notes = Notes::on(&mut f, &shared).await;
    assert_eq!(notes.tab, tab);

    // The agent waits while the person picks, and the page gets nothing.
    let first = notes.pick().await;
    for key in ["ArrowRight", "Shift+Enter"]
        .into_iter()
        .chain(std::iter::repeat_n("ArrowRight", 8))
    {
        let input = clast_browser_sdk::DriveInput::Key { key: key.into() };
        notes
            .commands
            .send(NotesCommand::Input(input))
            .ok()
            .unwrap();
    }
    notes
        .see(|frame| {
            let next = frame.notes().picker(&tab);
            matches!(next, Some(PickerState::Picked { .. })) && next != Some(&first)
        })
        .await;
    let go = find(&mut agent, &tab, "Go").await;
    let refused = agent.click(&tab, &go).await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    notes.act(NotesAction::Discard(tab.clone()));
    notes
        .see(|frame| frame.notes().picker(&tab).is_none())
        .await;
    f.titled(&shared, "start").await;

    notes.write("Ask for the full name").await;
    assert_eq!(agent.notes().list_notes(true).await.unwrap(), []);
    notes.act(NotesAction::Send(tab.clone()));
    let open = |frame: &Frame| frame.notes().items()[0].status == NoteStatus::Open;
    notes.see(open).await;
    let sent = agent.notes().list_notes(false).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "Ask for the full name");

    // Without the agent the notes stay. A code without them gives a new one
    // nothing until the person sends the note again.
    let unreached = |frame: &Frame| frame.notes().items()[0].unreached;
    f.run(&shared, Command::Stop);
    f.ended().await;
    notes.see(unreached).await;
    assert!(agent.list_tabs().await.is_err());
    let (mut agent, _) = f.claim(&shared).await;
    assert!(unreached(&notes.see(|_| true).await));
    assert_eq!(agent.notes().list_notes(false).await.unwrap(), []);
    notes.act(NotesAction::SendAgain(sent[0].note.clone()));
    notes.see(|frame| !unreached(frame)).await;
    let again = agent.notes().list_notes(false).await.unwrap();
    assert_eq!(again[0].text, "Ask for the full name");

    // Or the person makes a code with the notes.
    notes.write("And the address").await;
    f.run(&shared, Command::Stop);
    f.ended().await;
    assert!(agent.list_tabs().await.is_err());
    f.run(&shared, Command::Copy { notes: true });
    let (code, drafts) = f
        .reply(|reply| match reply {
            ShareReply::Copied { code, notes } => Some((code, notes)),
            _ => None,
        })
        .await;
    assert_eq!(drafts, Some(1));
    let mut agent = Client::claim_tab(&f.endpoint.socket, &code).await.unwrap();
    let handed = agent.notes().list_notes(false).await.unwrap();
    let handed: Vec<_> = handed.iter().map(|note| note.text.as_str()).collect();
    assert_eq!(handed, ["Ask for the full name", "And the address"]);
    f.personal.shutdown().await;
}

#[tokio::test]
async fn notes_handed_over_with_a_code_go_to_no_other_agent_of_the_tab() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut first, _) = f.claim(&shared).await;
    let popup = f.follow_link(&shared).await;
    f.state(|state| state.pages.contains_key(&popup)).await;
    let page = TabId(popup.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let form = url::Url::from_file_path(f.dir.path().join("page.html")).unwrap();
    context.navigate(&page, form.as_str()).await.unwrap();
    let mut notes = Notes::on(&mut f, &popup).await;
    notes.write("For the second").await;

    f.run(&popup, Command::Copy { notes: true });
    let code = f
        .reply(|reply| match reply {
            ShareReply::Copied { code, .. } => Some(code),
            _ => None,
        })
        .await;
    let mut second = Client::claim_tab(&f.endpoint.socket, &code).await.unwrap();
    let handed = second.notes().list_notes(false).await.unwrap();
    assert_eq!(handed.len(), 1);
    first.snapshot(&notes.tab).await.unwrap();
    assert_eq!(first.notes().list_notes(true).await.unwrap(), []);

    // What the person sends goes to both.
    notes.write("For both").await;
    notes.act(NotesAction::Send(notes.tab.clone()));
    let sent = |frame: &Frame| {
        let open = |note: &&clast_browser_sdk::Note| note.status == NoteStatus::Open;
        frame.notes().items().iter().filter(open).count() == 2
    };
    notes.see(sent).await;
    let listed = first.notes().list_notes(false).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].text, "For both");
    assert_eq!(second.notes().list_notes(false).await.unwrap().len(), 2);
    f.personal.shutdown().await;
}

/// The snapshot names no heading, and the engine forgets the picked element
/// once the person hands the tab back.
#[tokio::test]
async fn a_note_on_a_heading_keeps_its_element() {
    let mut f = Fixture::start().await;
    let page = "<!doctype html><title>start</title><h1 style='margin:0'>Bookshop</h1>";
    std::fs::write(f.dir.path().join("page.html"), page).unwrap();
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let mut notes = Notes::on(&mut f, &shared).await;
    notes.write("Center it").await;
    notes.act(NotesAction::Send(tab.clone()));
    let open = |frame: &Frame| frame.notes().items()[0].status == NoteStatus::Open;
    notes.see(open).await;

    // Refused until the notes gave the tab back.
    let free = async {
        while agent.click(&tab, "e1").await.err().and_then(|e| e.code())
            == Some(ErrorCode::UnderHumanControl)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let free = tokio::time::timeout(Duration::from_secs(5), free).await;
    free.expect("the notes give the tab back");
    let sent = agent.notes().list_notes(false).await.unwrap().remove(0);
    let revision = sent.request_revision.unwrap();
    let note = sent.note;
    let acknowledged = agent.notes().acknowledge_note_at(&note, revision).await;
    acknowledged.unwrap();
    let answered = agent.notes().answer_note_at(&note, revision, "Done").await;
    let answered = answered.unwrap();
    assert!(!answered.answer.unwrap().element_missing);
    let answered = |frame: &Frame| frame.notes().items()[0].status == NoteStatus::Answered;
    let mut frame = notes.see(answered).await;
    // The markers follow each change.
    let settled = Duration::from_millis(500);
    while let Ok(Some(update)) = tokio::time::timeout(settled, notes.updates.recv()).await {
        frame = update.frame;
    }
    assert!(!frame.notes().missing(&frame.notes().items()[0]));
    f.personal.shutdown().await;
}

#[tokio::test]
async fn notes_outlive_the_tab_that_opened_theirs_and_a_closed_watch() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (_agent, _) = f.claim(&shared).await;
    let popup = f.follow_link(&shared).await;
    f.state(|state| state.pages.contains_key(&popup)).await;
    let context = {
        let page = TabId(popup.0.clone());
        let context = f.personal.context_for(&page).unwrap().clone();
        let form = url::Url::from_file_path(f.dir.path().join("page.html")).unwrap();
        context.navigate(&page, form.as_str()).await.unwrap();
        context
    };
    let mut notes = Notes::on(&mut f, &popup).await;
    notes.write("Keep me").await;
    drop(notes);

    f.personal.close(&TabId(shared.0.clone())).await.unwrap();
    f.ended().await;
    let mut notes = Notes::on(&mut f, &popup).await;
    let kept = |frame: &Frame| frame.notes().items().iter().any(|n| n.text == "Keep me");
    notes.see(kept).await;
    assert_eq!(f.sessions().await, 1);

    // The last tab takes the workspace along.
    drop(notes);
    f.relays.run(popup.clone(), Command::Stop, &context);
    f.personal.close(&TabId(popup.0)).await.unwrap();
    f.forgotten().await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn an_agent_hears_that_the_shared_page_crashed() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let _ = context.navigate(&page, "chrome://crash").await;
    let failed = agent.snapshot(&tab).await;
    assert_eq!(code(failed), Some(ErrorCode::PageCrashed));
    // A load brings it back, for the agent too.
    agent.navigate(&tab, "about:blank").await.unwrap();
    agent.snapshot(&tab).await.unwrap();
    f.personal.shutdown().await;
}

#[tokio::test]
async fn an_agent_opens_only_web_pages_in_the_persons_profile() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let file = url::Url::from_file_path(f.dir.path().join("other.html")).unwrap();
    for url in [
        file.as_str(),
        "chrome://settings/",
        " chrome://settings/",
        "view-source:https://example.test/",
        "javascript:document.title='x'",
    ] {
        let refused = agent.navigate(&tab, url).await;
        assert_eq!(code(refused), Some(ErrorCode::Engine), "{url}");
    }
    f.titled(&shared, "start").await;
    agent.navigate(&tab, "about:blank").await.unwrap();
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_load_that_waited_its_turn_does_not_start_once_the_person_has_the_page() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let socket = f.endpoint.socket.clone();
    let copied = f.copy(&shared).await;
    let mut pairing = Client::pair(&socket).await.unwrap();
    let grant = pairing.claim_tab_grant(&copied).await.unwrap();
    // Holds each request until it is told to answer.
    let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", site.local_addr().unwrap());
    let go = |path: &str| {
        let (socket, token) = (socket.clone(), grant.token.clone());
        let url = format!("{url}{path}");
        tokio::spawn(async move {
            let mut agent = Client::connect(&socket, &token).await?;
            let Role::Tab { tab, .. } = agent.role().clone() else {
                panic!("a tab grant")
            };
            agent.navigate(&Tab(tab), &url).await
        })
    };
    let first = go("first");
    let request = async |path: &str| loop {
        let (mut stream, _) = site.accept().await.unwrap();
        let mut line = [0; 64];
        let read = tokio::io::AsyncReadExt::read(&mut stream, &mut line);
        read.await.unwrap();
        if line.starts_with(format!("GET /{path} ").as_bytes()) {
            break stream;
        }
    };
    let mut stream = request("first").await;
    let second = go("second");
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.run(&shared, Command::Hold(true));
    f.state(|state| state.pages[&shared].held).await;
    let answer = async |stream: &mut tokio::net::TcpStream, title: &str| {
        let body = format!("<title>{title}</title>");
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length";
        let all = format!("{head}: {}\r\n\r\n{body}", body.len());
        let sent = tokio::io::AsyncWriteExt::write_all(stream, all.as_bytes());
        sent.await.unwrap();
    };
    answer(&mut stream, "first").await;
    first.await.unwrap().unwrap();
    let refused = second.await.unwrap();
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    f.titled(&shared, "first").await;
    f.run(&shared, Command::Hold(false));
    f.state(|state| !state.pages[&shared].held).await;

    // Nor one that waits in Chromium, for a load of the person's.
    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let own = format!("{url}own");
    let own = tokio::spawn(async move { context.navigate(&page, &own).await });
    let mut stream = request("own").await;
    let third = go("third");
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.run(&shared, Command::Hold(true));
    f.state(|state| state.pages[&shared].held).await;
    answer(&mut stream, "own").await;
    own.await.unwrap().unwrap();
    let refused = third.await.unwrap();
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    f.titled(&shared, "own").await;
    f.run(&shared, Command::Hold(false));
    f.state(|state| !state.pages[&shared].held).await;

    // Nor once its agent lost the tab, which stays there for its notes.
    let _notes = Notes::on(&mut f, &shared).await;
    let fourth = go("fourth");
    let mut stream = request("fourth").await;
    let fifth = go("fifth");
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.run(&shared, Command::Stop);
    f.ended().await;
    answer(&mut stream, "fourth").await;
    assert!(fourth.await.unwrap().is_err() && fifth.await.unwrap().is_err());
    let late = tokio::time::timeout(Duration::from_secs(1), request("fifth")).await;
    assert!(late.is_err(), "the page does not load it");
    f.titled(&shared, "fourth").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_copy_right_after_stop_sharing_starts_a_new_share() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut first, _) = f.claim(&shared).await;
    let popup = f.follow_link(&shared).await;
    f.state(|state| state.pages.contains_key(&popup)).await;
    f.run(&shared, Command::Stop);
    let (mut second, tab) = f.claim(&shared).await;
    assert!(first.list_tabs().await.is_err());
    second.snapshot(&tab).await.unwrap();

    // Also for a tab the ending share had from its page.
    let popup = f.follow_link(&shared).await;
    f.state(|state| state.pages.contains_key(&popup)).await;
    f.run(&shared, Command::Stop);
    let (mut third, own) = f.claim(&popup).await;
    assert!(second.list_tabs().await.is_err());
    f.loaded(&popup).await;
    third.snapshot(&own).await.unwrap();
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_tab_is_shared_again_while_another_keeps_the_workspace() {
    let mut f = Fixture::start().await;
    let (shared, other) = (f.open().await, f.open().await);
    let (mut elsewhere, others) = f.claim(&other).await;
    f.claim(&shared).await;
    f.run(&shared, Command::Stop);
    f.ended().await;
    let (mut again, tab) = f.claim(&shared).await;
    again.snapshot(&tab).await.unwrap();
    elsewhere.snapshot(&others).await.unwrap();
    assert_eq!(f.sessions().await, 1);
    f.personal.shutdown().await;
}

#[tokio::test]
async fn lost_events_give_a_code_no_tab_from_before_it() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let root = TabId(shared.0.clone());
    let context = f.personal.context_for(&root).unwrap().clone();
    let mut owner = f.endpoint.driver().await.unwrap();
    let grant = owner.browser().create_lent_workspace().await.unwrap();
    let host = TabHost::connect(context, &f.endpoint.socket, &grant.host_token);
    let host = host.await.unwrap();
    let pages = host.pages();
    let reached = |tab: &Tab| pages.reached(&root).contains(&TabId(tab.0.clone()));

    // Annotated only, so what it opens is nobody's.
    pages.serve(&root).await.unwrap();
    pages.annotate(&root);
    let before = f.follow_link(&shared).await;
    pages.settled().await.unwrap().copied(&root);
    pages.reread().await.unwrap();
    assert!(reached(&shared) && !reached(&before));
    let since = f.follow_link(&shared).await;
    pages.reread().await.unwrap();
    assert!(reached(&since));

    // The next code leaves out what the last one reached.
    pages.settled().await.unwrap().copied(&root);
    pages.forget_unused().await;
    pages.reread().await.unwrap();
    assert!(reached(&shared) && !reached(&before) && !reached(&since));
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_page_no_agent_has_any_more_is_free_to_annotate() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (_agent, _) = f.claim(&shared).await;
    let popup = f.follow_link(&shared).await;
    f.state(|state| state.pages.contains_key(&popup)).await;
    let page = TabId(popup.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let form = url::Url::from_file_path(f.dir.path().join("page.html")).unwrap();
    context.navigate(&page, form.as_str()).await.unwrap();
    f.run(&popup, Command::Hold(true));
    f.state(|state| state.pages[&popup].held).await;

    // Its own code is still unclaimed when the only agent goes.
    f.copy(&popup).await;
    f.run(&shared, Command::Stop);
    f.ended().await;
    f.state(|state| state.pages.get(&popup).is_some_and(|page| !page.held))
        .await;
    let mut notes = Notes::on(&mut f, &popup).await;
    notes.write("Mine again").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_dialog_while_the_person_annotates_is_not_left_to_the_agent() {
    let mut f = Fixture::start().await;
    let asks = "<!doctype html><title>start</title><input aria-label='Name'>
        <script>onresize = () => { document.title = confirm('Sure?') ? 'yes' : 'no' }</script>";
    std::fs::write(f.dir.path().join("page.html"), asks).unwrap();
    let shared = f.open().await;
    let (_agent, _) = f.claim(&shared).await;
    let mut notes = Notes::on(&mut f, &shared).await;
    notes.pick().await;
    // The notes have the tab. Taking it for more than that changes nothing.
    f.run(&shared, Command::Hold(true));
    f.reply(|reply| matches!(reply, ShareReply::Failed(_)).then_some(()))
        .await;
    let page = TabId(shared.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    let resized = context.set_view(&page, [500.0, 400.0], 1.0);
    // The window asks this of every dialog. The hold may dismiss it first.
    let asked = async {
        while matches!(context.dismiss_dialog(&page).await, Ok(None)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let asked = async { tokio::join!(resized, asked) };
    let asked = tokio::time::timeout(Duration::from_secs(5), asked).await;
    // The resize may answer that a dialog opened.
    let _ = asked.expect("the page asks");
    f.titled(&shared, "no").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn holding_one_page_leaves_the_dialog_of_another_to_the_agent() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    let (mut agent, tab) = f.claim(&shared).await;
    let popup = f.follow_link(&shared).await;
    f.state(|shared| shared.pages.contains_key(&popup)).await;
    let ask = find(&mut agent, &tab, "Ask").await;
    let asked = agent.click(&tab, &ask).await;
    assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
    f.run(&popup, Command::Hold(true));
    f.state(|state| state.pages[&popup].held).await;
    agent.answer_dialog(&tab, true, None).await.unwrap();
    f.titled(&shared, "yes").await;

    // Taking the page itself dismisses its dialog.
    let ask = find(&mut agent, &tab, "Ask").await;
    let asked = agent.click(&tab, &ask).await;
    assert!(matches!(asked, Err(Error::DialogOpened(_))), "{asked:?}");
    f.run(&shared, Command::Hold(true));
    f.state(|state| state.pages[&shared].held).await;
    f.titled(&shared, "no").await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_tab_that_closed_before_its_share_began_is_not_announced() {
    let mut f = Fixture::start().await;
    let (gone, _kept) = (f.open().await, f.open().await);
    let page = TabId(gone.0.clone());
    let context = f.personal.context_for(&page).unwrap().clone();
    f.personal.close(&page).await.unwrap();
    f.relays.run(gone, Command::Copy { notes: false }, &context);
    let failed = |reply| matches!(reply, ShareReply::Failed(_)).then_some(());
    f.reply(failed).await;
    f.forgotten().await;
    f.personal.shutdown().await;
}

#[tokio::test]
async fn a_crash_of_chromium_ends_the_share_with_no_request() {
    let f = Fixture::start().await;
    let dir = f.dir.path().to_owned();
    let (updates, mut replies) = mpsc::channel(256);
    let (requests, _actor) =
        super::super::start(Some(dir.clone()), Some(f.endpoint.clone()), updates);
    requests
        .send(super::super::Request::Tab(TabCommand::Open(None)))
        .await
        .unwrap();
    let mut next = async || match replies.recv().await.unwrap() {
        Update::Personal(reply) => Some(reply),
        _ => None,
    };
    let tab = loop {
        if let Some(Reply::Tab(TabChange::Opened(tab))) = next().await {
            break tab;
        }
    };
    let share = super::super::Request::Share(tab, Command::Copy { notes: false });
    requests.send(share).await.unwrap();
    let copied = loop {
        if let Some(Reply::Share(_, ShareReply::Copied { code, .. })) = next().await {
            break code;
        }
    };
    let socket = &f.endpoint.socket;
    let mut agent = Client::claim_tab(socket, &copied).await.unwrap();
    let profile = dir.join("personal-chromium");
    let killed = std::process::Command::new("pkill")
        .args(["-KILL", "-f", profile.to_str().unwrap()])
        .status();
    assert!(killed.unwrap().success());
    let ended = async {
        let (mut exited, mut ended) = (false, false);
        while !(exited && ended) {
            match next().await {
                Some(Reply::Exited) => exited = true,
                Some(Reply::Share(_, ShareReply::Ended)) => ended = true,
                _ => {}
            }
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(10), ended).await;
    ended.expect("the window hears of the crash on its own");
    assert!(agent.list_tabs().await.is_err());
}

#[tokio::test]
async fn a_code_nobody_claims_ends_the_share() {
    let mut f = Fixture::start().await;
    let shared = f.open().await;
    f.service.set_share_code_ttl(Duration::from_millis(300));
    let code = f.copy(&shared).await;
    f.ended().await;
    f.forgotten().await;
    let late = Client::claim_tab(&f.endpoint.socket, &code).await;
    assert!(late.is_err());

    // The next copy starts over.
    f.service.set_share_code_ttl(Duration::from_secs(600));
    let (mut agent, tab) = f.claim(&shared).await;
    agent.snapshot(&tab).await.unwrap();
    f.personal.shutdown().await;
}
