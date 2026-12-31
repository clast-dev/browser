//! The window with servers that have a service each, and one on this computer:
//! all with the same session and tab ids. Bash stands in for `ssh`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_engine_fake::{DrivingEngine, KeyLog};
use clast_browser_sdk::{
    BridgeOptions, Client, DriveInput, Endpoint, ErrorCode, HumanReason, RemoteEndpoint, Tab,
};
use clast_browser_service::Service;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use gpui_component::Root;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use super::background::Background;
use super::browser_window::{BrowserWindow, Showing};
use super::leave::Target;
use super::{Command, Link, Notice, WatchWindow, shown};
use crate::NotesAction;
use crate::alerts::{self, Alerts, Permission, Step};
use crate::servers::Server;
use crate::ui::servers::{Servers, set_app_servers};
use crate::ui::sidebar::Selected;

const SESSION_ENDED: &str = "The watched session ended.";

const CLICK: DriveInput = DriveInput::Click {
    x: 10.,
    y: 10.,
    count: 1,
    extend: false,
};

/// A service and an agent with a tab.
struct Browser {
    endpoint: Endpoint,
    agent: Client,
    session: String,
    tab: Tab,
    /// What the engine was told to do.
    log: KeyLog,
    _dir: tempfile::TempDir,
}

impl Browser {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint {
            socket: dir.path().join("browser.sock"),
            state_dir: Some(dir.path().to_owned()),
            token: None,
            host_token: None,
        };
        let log = KeyLog::default();
        let (service, owner) = Service::new(DrivingEngine(log.clone()), dir.path().join("files"));
        std::fs::write(dir.path().join("owner-token"), owner).unwrap();
        tokio::spawn(service.serve(UnixListener::bind(&endpoint.socket).unwrap()));
        let grant = (endpoint.journal().await.unwrap().create_workspace().await).unwrap();
        let mut agent = Client::connect(&endpoint.socket, &grant.token)
            .await
            .unwrap();
        let tab = agent.open_tab(Some("http://fixture.test/a")).await.unwrap();
        Self {
            endpoint,
            agent,
            session: grant.workspace,
            tab,
            log,
            _dir: dir,
        }
    }

    fn driven(&self) -> Vec<String> {
        let log = self.log.lock().unwrap();
        let driven = log.iter().filter(|line| line.starts_with("drive_"));
        // It takes a tab without a click.
        let driven = driven.filter(|line| !line.starts_with("drive_compose"));
        driven.cloned().collect()
    }
}

/// What "SSH" leads to.
struct Line {
    to: Option<Endpoint>,
    connections: JoinSet<()>,
    /// What came over it, by the name of the operation.
    asked: BTreeSet<String>,
    /// Ends the connection that last asked for pictures, alone.
    pictures: Arc<Notify>,
}

/// A machine that `ssh` reaches.
struct Machine {
    name: String,
    runtime: Runtime,
    browser: Browser,
    line: Arc<Mutex<Line>>,
}

impl Machine {
    fn new(name: &str) -> Self {
        let runtime = Runtime::new().unwrap();
        let browser = runtime.block_on(Browser::new());
        let line = Arc::new(Mutex::new(Line {
            to: Some(browser.endpoint.clone()),
            connections: JoinSet::new(),
            asked: BTreeSet::new(),
            pictures: Arc::default(),
        }));
        let near = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = near.local_addr().unwrap().port();
        runtime.spawn(sshd(near, line.clone()));
        Self {
            name: format!("{name}.{port}"),
            runtime,
            browser,
            line,
        }
    }

    fn held_by_the_person(&mut self) -> bool {
        let Browser { agent, tab, .. } = &mut self.browser;
        match self.runtime.block_on(agent.reload(tab)) {
            Ok(()) => false,
            Err(error) if error.code() == Some(ErrorCode::UnderHumanControl) => true,
            Err(error) => panic!("{error}"),
        }
    }

    /// Ends every connection. New ones lead to `to`, or nowhere.
    fn lead(&self, to: Option<Endpoint>) {
        let mut line = self.line.lock().unwrap();
        line.connections.abort_all();
        line.to = to;
    }

    /// Ends the connection with the pictures. Others stay, and none is new.
    fn lose_pictures(&self) {
        let mut line = self.line.lock().unwrap();
        line.pictures.notify_one();
        line.to = None;
    }

    fn asked(&self) -> BTreeSet<String> {
        self.line.lock().unwrap().asked.clone()
    }
}

/// Runs the bridge for each connection, as `ssh` does on the server.
async fn sshd(near: TcpListener, line: Arc<Mutex<Line>>) {
    loop {
        let (stream, _) = near.accept().await.unwrap();
        let mut open = line.lock().unwrap();
        if let Some(endpoint) = open.to.clone() {
            open.connections
                .spawn(bridge(stream, endpoint, line.clone()));
        }
    }
}

async fn bridge(stream: TcpStream, endpoint: Endpoint, line: Arc<Mutex<Line>>) {
    let (read, write) = stream.into_split();
    let (mut on, input) = tokio::io::duplex(1 << 16);
    let ends = Arc::new(Notify::new());
    let ended = ends.clone();
    let hears = async move {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(text)) = lines.next_line().await {
            let said: serde_json::Value = serde_json::from_str(&text).unwrap();
            if let Some(op) = said["op"]["op"].as_str() {
                let mut line = line.lock().unwrap();
                line.asked.insert(op.to_owned());
                if op == "watch" {
                    line.pictures = ends.clone();
                }
            }
            if on.write_all(format!("{text}\n").as_bytes()).await.is_err() {
                return;
            }
        }
    };
    let options = BridgeOptions {
        silence_limit: None,
        newest_picture: true,
    };
    let runs = async {
        tokio::join!(hears, async {
            let _ = endpoint.bridge(input, write, options).await;
        });
    };
    tokio::select! {
        () = runs => {}
        () = ended.notified() => {}
    }
}

/// This computer's service, which restarts: from then on another one is at its
/// socket, with the same ids.
struct Restarts {
    endpoint: Endpoint,
    line: Arc<Mutex<Restart>>,
    _dir: tempfile::TempDir,
}

struct Restart {
    /// The socket of the service there now, and its owner token.
    now: (PathBuf, String),
    /// The one after the restart.
    next: Option<(PathBuf, String)>,
    /// It restarts once a new connection has had the list of sessions.
    after_a_look: bool,
    connections: JoinSet<()>,
    /// What came to the second one, by the name of the operation.
    asked: BTreeSet<String>,
}

impl Restarts {
    fn new(first: &Machine, second: &Machine) -> Self {
        let service = |machine: &Machine| {
            let endpoint = &machine.browser.endpoint;
            let token = endpoint.state_dir.as_ref().unwrap().join("owner-token");
            let token = std::fs::read_to_string(token).unwrap();
            (endpoint.socket.clone(), token)
        };
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint {
            socket: dir.path().join("browser.sock"),
            state_dir: Some(dir.path().to_owned()),
            token: None,
            host_token: None,
        };
        let (now, next) = (service(first), service(second));
        std::fs::write(dir.path().join("owner-token"), &now.1).unwrap();
        let line = Arc::new(Mutex::new(Restart {
            now,
            next: Some(next),
            after_a_look: false,
            connections: JoinSet::new(),
            asked: BTreeSet::new(),
        }));
        let _runs = first.runtime.enter();
        let near = UnixListener::bind(&endpoint.socket).unwrap();
        tokio::spawn(accept(near, line.clone()));
        Self {
            endpoint,
            line,
            _dir: dir,
        }
    }

    fn restart(&self) {
        let mut line = self.line.lock().unwrap();
        line.connections.abort_all();
        line.now = line.next.take().unwrap();
    }

    fn restart_after_a_look(&self) {
        self.line.lock().unwrap().after_a_look = true;
    }

    fn has_restarted(&self) -> bool {
        self.line.lock().unwrap().next.is_none()
    }

    fn asked(&self) -> BTreeSet<String> {
        self.line.lock().unwrap().asked.clone()
    }
}

async fn accept(near: UnixListener, line: Arc<Mutex<Restart>>) {
    let first = line.lock().unwrap().now.1.clone();
    loop {
        let (stream, _) = near.accept().await.unwrap();
        let mut open = line.lock().unwrap();
        // Now: it can restart before the task runs.
        let at = At {
            to: open.now.clone(),
            is_second: open.next.is_none(),
            looks: open.after_a_look,
        };
        let passes = pass(stream, first.clone(), at, line.clone());
        open.connections.spawn(passes);
    }
}

/// Where a connection goes.
struct At {
    to: (PathBuf, String),
    is_second: bool,
    /// The service restarts once this one has had the list of sessions.
    looks: bool,
}

/// To the service of `at`, whose token takes the place of `first`.
async fn pass(near: UnixStream, first: String, at: At, line: Arc<Mutex<Restart>>) {
    let At {
        to: (socket, token),
        is_second,
        looks,
    } = at;
    let (read, mut write) = near.into_split();
    let far = UnixStream::connect(socket).await.unwrap();
    let (answers, mut asks) = far.into_split();
    let looked = AtomicBool::new(false);
    let there = async {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(text)) = lines.next_line().await {
            let said: serde_json::Value = serde_json::from_str(&text).unwrap();
            if let Some(op) = said["op"]["op"].as_str().or(said["op"].as_str()) {
                looked.fetch_or(op == "list_sessions", Ordering::Relaxed);
                if is_second {
                    line.lock().unwrap().asked.insert(op.to_owned());
                }
            }
            let text = text.replace(&first, &token);
            if asks
                .write_all(format!("{text}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    };
    let back = async {
        let mut answers = BufReader::new(answers);
        let mut answer = Vec::new();
        while answers
            .read_until(b'\n', &mut answer)
            .await
            .is_ok_and(|n| n > 0)
        {
            if write.write_all(&answer).await.is_err() {
                return;
            }
            if looks && looked.load(Ordering::Relaxed) {
                let mut line = line.lock().unwrap();
                if let Some(next) = line.next.take() {
                    line.now = next;
                }
            }
            answer.clear();
        }
    };
    tokio::select! {
        () = there => {}
        () = back => {}
    }
}

/// `ssh` to a [`Machine`], whose name ends with its port.
fn ssh(server: &Server) -> Result<RemoteEndpoint, String> {
    let connects = r#"
        [ "$1" = -G ] && exec echo user agent
        while [ "$1" != -- ]; do shift; done
        exec 3<>"/dev/tcp/127.0.0.1/${2##*.}" || exit 255
        cat <&3 &
        exec cat >&3"#;
    Ok(server.endpoint()?.with_ssh("bash", ["-c", connects, "ssh"]))
}

/// The window, and what its side of the connections runs on. The window's
/// scheduler wants every wake on its own thread, so that runs only in
/// [`Person::until`].
struct Person<'a> {
    runtime: Runtime,
    servers: Entity<Servers>,
    cx: &'a mut VisualTestContext,
}

impl<'a> Person<'a> {
    /// With these servers in the list, and this computer's service.
    fn new(machines: &[&Machine], here: Endpoint, cx: &'a mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        cx.update(crate::ui::init);
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        let state = here.state_dir.clone().unwrap();
        crate::servers::change(&state, |kept| {
            kept.extend(machines.iter().map(|machine| Server::new(&machine.name)));
            Ok(())
        })
        .unwrap();
        let tasks = runtime.handle().clone();
        let servers = cx.new(|cx| Servers::new(Some(state), tasks.clone(), ssh, cx));
        cx.update(|cx| set_app_servers(servers.clone(), cx));
        let svg = cx.update(|cx| cx.svg_renderer());
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| BrowserWindow::new(here, tasks, svg, None, window, cx));
            Root::new(view, window, cx)
        });
        Self {
            runtime,
            servers,
            cx,
        }
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let started = Instant::now();
        loop {
            self.cx.run_until_parked();
            if done(self) {
                return;
            }
            if started.elapsed() > Duration::from_secs(20) {
                let answers = (self.servers).read_with(self.cx, |servers, _| servers.answers());
                panic!("{what}: {answers}");
            }
            let wait = async { tokio::time::sleep(Duration::from_millis(20)).await };
            self.runtime.block_on(wait);
        }
    }

    fn frame(&mut self) -> Entity<BrowserWindow> {
        super::tests::frame(self.cx)
    }

    /// The frame, with no tab in it.
    fn home(&mut self) -> Entity<BrowserWindow> {
        let frame = self.frame();
        let home = frame.read_with(self.cx, |view, _| {
            matches!(view.showing, Showing::Home) && view.screen.is_none()
        });
        assert!(home, "no tab is on show");
        frame
    }

    fn watched(&mut self) -> Entity<WatchWindow> {
        let watched = self
            .frame()
            .read_with(self.cx, |view, _| view.agent().cloned());
        watched.expect("a watched tab")
    }

    fn selected(&mut self) -> Option<Selected> {
        let frame = self.frame();
        frame.read_with(self.cx, |view, cx| view.sidebar.read(cx).selected(cx))
    }

    fn go_to(&mut self, target: Target) {
        let frame = self.frame();
        frame.update_in(self.cx, |view, window, cx| view.go_to(target, window, cx));
        self.cx.run_until_parked();
    }

    fn press(&mut self, keys: &'static str) {
        crate::ui::press_keys(self.cx, keys);
    }

    /// Chooses the session of `machine` with the keys, once it is listed.
    fn choose(&mut self, machine: &Machine) {
        let home = self.home();
        let id = (self.servers).read_with(self.cx, |servers, _| servers.id_of(&machine.name));
        let there = |selected: Selected| match selected {
            Selected::There(at) if at.session.is_some() => Some(at.server),
            _ => None,
        };
        self.until("the server lists its session", |person| {
            let stops = home.read_with(person.cx, |home, cx| home.sidebar.read(cx).stops(cx));
            stops.into_iter().filter_map(there).any(|at| Some(at) == id)
        });
        home.update_in(self.cx, |home, window, cx| {
            home.sidebar.update(cx, |view, cx| view.enter(window, cx));
        });
        for _ in 0..8 {
            self.press("down");
            if self.selected().and_then(there) == id {
                return;
            }
        }
        panic!("the keys do not come to it");
    }

    fn take_control(&mut self) {
        let watched = self.watched();
        watched.update_in(self.cx, |view, window, cx| view.change_control(window, cx));
        self.until("the person takes the tab", |person| {
            watched.read_with(person.cx, |view, _| view.control.driving)
        });
    }

    fn notice(&mut self) -> Option<(Notice, String)> {
        let watched = self.watched();
        watched.read_with(self.cx, |view, _| {
            let (notice, text) = view.notice()?;
            Some((notice, text.into_owned()))
        })
    }
}

/// The endpoint of a service that does not run, with a state directory.
fn stopped(dir: &tempfile::TempDir) -> Endpoint {
    std::fs::write(dir.path().join("owner-token"), "t").unwrap();
    Endpoint {
        socket: dir.path().join("none"),
        state_dir: Some(dir.path().to_owned()),
        token: None,
        host_token: None,
    }
}

/// The input reaches the tab the person sees, and its server hears nothing
/// but what a viewer asks. What works only here is not offered there.
#[gpui::test]
fn the_person_helps_on_the_server_they_picked(cx: &mut TestAppContext) {
    let (mut one, mut two) = (Machine::new("one"), Machine::new("two"));
    // This computer.
    let mut here = Machine::new("here");
    let ids = |machine: &Machine| (machine.browser.session.clone(), machine.browser.tab.clone());
    assert!(ids(&one) == ids(&two) && ids(&two) == ids(&here));
    let mut person = Person::new(&[&one, &two], here.browser.endpoint.clone(), cx);
    person.choose(&two);
    let left = person.selected();
    person.press("enter");

    let watched = person.watched();
    person.until("the sidebar lists the tab", |person| {
        watched.read_with(person.cx, |view, _| view.tabs.is_some())
    });
    assert!(person.cx.debug_bounds("watched-tab").is_some());
    person.cx.simulate_resize(size(px(420.), px(260.)));
    person.cx.run_until_parked();
    let mark = person.cx.debug_bounds("server-mark").expect("its name");
    let status = person.cx.debug_bounds("status-words").expect("who has it");
    assert!(mark.right() <= status.left() && status.left() < px(420.));
    let title = person.cx.window_title().unwrap();
    assert!(title.ends_with(&two.name), "{title}");
    for here_only in ["pick-clip", "annotate", "toggle-notes"] {
        assert!(person.cx.debug_bounds(here_only).is_none(), "{here_only}");
    }
    watched.update_in(person.cx, |view, window, cx| {
        assert!(!view.chromium);
        // Nor do they start in another way.
        view.start_notes(window, cx);
        view.record(cx);
        assert!(!view.annotating() && !view.recording.read(cx).is_open());
    });

    person.take_control();
    watched.update(person.cx, |view, _| view.input(CLICK));
    person.until("the click arrives", |_| {
        two.browser.driven() == ["drive_click t1 10,10 1"]
    });
    assert!(two.held_by_the_person());
    assert!(!one.held_by_the_person() && !here.held_by_the_person());
    assert!(one.browser.driven().is_empty() && here.browser.driven().is_empty());

    person.go_to(Target::Home);
    let why = "Hand back control before you leave this tab.";
    assert_eq!(person.notice(), Some((Notice::Stay, why.into())));
    watched.update_in(person.cx, |view, window, cx| {
        view.change_control(window, cx)
    });
    person.until("the agent has its tab back", |_| !two.held_by_the_person());
    person.until("the window knows", |person| {
        watched.read_with(person.cx, |view, _| view.pending.is_none())
    });

    // A notification is about the tab of the same name here.
    let link = Link::new(
        &here.browser.endpoint,
        &two.browser.session,
        None,
        person.runtime.handle().clone(),
        person.cx.update(|_, cx| cx.svg_renderer()),
    );
    person.go_to(Target::Tab(link.into(), two.browser.tab.clone()));
    let on_here = person.watched();
    assert!(on_here.read_with(person.cx, |view, _| view.link.server.is_none()));
    assert!(person.cx.debug_bounds("server-mark").is_none());
    assert_ne!(on_here, watched);
    person.go_to(Target::Home);

    person.choose(&two);
    person.press("enter");
    person.watched();
    person.go_to(Target::Home);
    person.home();
    assert_eq!(person.selected(), left, "the row they came from is marked");

    let asked = two.asked();
    // `get_browser_app` only keeps the connection alive.
    let viewer = [
        "drive",
        "drive_end",
        "get_browser_app",
        "list_session_tabs",
        "list_sessions",
        "watch",
        "watched_dialog",
    ];
    assert!(asked.contains("drive"), "{asked:?}");
    let other: Vec<_> = (asked.iter().filter(|op| !viewer.contains(&op.as_str()))).collect();
    assert!(other.is_empty(), "{other:?}");
}

/// While the person watches, Tab goes around the window. While they drive, it
/// goes to the page, and only the shortcut hands back.
#[gpui::test]
fn keys_alone_take_control_hand_it_back_and_leave(cx: &mut TestAppContext) {
    let mut there = Machine::new("there");
    let mut here = Machine::new("here");
    let mut person = Person::new(&[&there], here.browser.endpoint.clone(), cx);
    for on_server in [true, false] {
        person.choose(&there);
        person.press("enter");
        let machine = if on_server { &mut there } else { &mut here };
        if !on_server {
            let link = Link::new(
                &machine.browser.endpoint,
                &machine.browser.session,
                None,
                person.runtime.handle().clone(),
                person.cx.update(|_, cx| cx.svg_renderer()),
            );
            person.go_to(Target::Tab(link.into(), machine.browser.tab.clone()));
        }
        let watched = person.watched();
        let driving = |person: &mut Person, driving: bool| {
            person.until("control changes", |person| {
                watched.read_with(person.cx, |view, _| {
                    view.control.driving == driving && view.pending.is_none()
                })
            });
        };
        // The fake engine's picture is none, and without one nothing is taken.
        let image = super::tests::empty_page(person.cx);
        watched.update(person.cx, |view, cx| {
            view.frame = Some(super::Frame {
                image,
                css: [1280., 720.],
                revision: 1,
                url: String::new(),
            });
            cx.notify();
        });
        person.press("tab enter");
        driving(&mut person, true);
        assert!(machine.held_by_the_person(), "{on_server}");
        person.press("tab enter");
        person.until("the page gets the keys", |_| {
            let driven = machine.browser.driven();
            driven.ends_with(&["drive_key t1 Tab".into(), "drive_key t1 Enter".into()])
        });
        person.press("ctrl-alt-h");
        driving(&mut person, false);
        person.press("ctrl-alt-h");
        driving(&mut person, true);
        person.press("ctrl-alt-h");
        driving(&mut person, false);
        assert!(!machine.held_by_the_person(), "{on_server}");
        // Past the control, to the first of the sidebar.
        person.press("tab tab enter");
        person.home();
    }
}

/// The agents on two servers and here ask with the same ids. Each alert comes
/// once and opens the tab it is about, with a window or without one.
#[gpui::test]
fn each_alert_opens_the_tab_on_its_own_server(cx: &mut TestAppContext) {
    let (mut one, mut two) = (Machine::new("one"), Machine::new("two"));
    let mut here = Machine::new("here");
    let requests = [&mut one, &mut two, &mut here].map(|machine| {
        let Browser { agent, tab, .. } = &mut machine.browser;
        let asked = agent.request_human(tab, HumanReason::Login, None);
        machine.runtime.block_on(asked).unwrap()
    });
    assert!(requests.iter().all(|request| *request == requests[0]));
    let mut person = Person::new(&[&one, &two], here.browser.endpoint.clone(), cx);
    let answers = |person: &mut Person, which: [bool; 2]| {
        person.until("the servers answer, or do not", |person| {
            let heard = person.servers.read_with(person.cx, |s, _| s.heard());
            heard.iter().map(|(_, said)| said.is_some()).eq(which)
        });
        person.servers.read_with(person.cx, |s, _| s.heard())
    };
    let mut told = Alerts::new(Permission::Granted);
    let heard = answers(&mut person, [true, true]);
    let ids: Vec<_> = (told.update_servers(&heard).into_iter())
        .map(|step| match step {
            Step::Notify(alert) => alert.id(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);

    // Nothing is said again after the connection is lost.
    one.lead(None);
    let heard = answers(&mut person, [false, true]);
    assert_eq!(told.update_servers(&heard), []);
    one.lead(Some(one.browser.endpoint.clone()));
    person.servers.update(person.cx, |servers, cx| {
        servers.ask_again(servers.id_of(&one.name).unwrap(), cx);
    });
    let heard = answers(&mut person, [true, true]);
    assert_eq!(told.update_servers(&heard), []);

    let sessions = here.runtime.block_on(here.browser.endpoint.list_sessions());
    let sessions = sessions.unwrap();
    let requests = alerts::open_requests(&sessions);
    let on_here = requests[0].id();
    let mut background = Background {
        endpoint: here.browser.endpoint.clone(),
        tasks: person.runtime.handle().clone(),
        svg: person.cx.update(|_, cx| cx.svg_renderer()),
        window: person.cx.windows()[0],
        requests: requests.clone(),
        servers: person.servers.clone(),
        waiting: None,
    };
    // Opened before the server answered: the list shows until it does, and
    // stays when the person went on to something there.
    for goes_on in [Some("up"), Some("enter"), None] {
        person.servers.update(person.cx, |servers, cx| {
            servers.ask_again(servers.id_of(&two.name).unwrap(), cx);
        });
        let app: &mut TestAppContext = person.cx;
        app.update(|cx| background.show(Some(&ids[1]), cx));
        app.run_until_parked();
        app.update(|cx| background.follow(cx));
        let home = person.home();
        if let Some(key) = goes_on {
            person.press(key);
        }
        answers(&mut person, [true, true]);
        let app: &mut TestAppContext = person.cx;
        app.update(|cx| background.follow(cx));
        app.run_until_parked();
        if goes_on.is_some() {
            assert_eq!(person.home(), home);
            continue;
        }
        let watched = person.watched();
        watched.read_with(person.cx, |view, _| {
            assert_eq!(view.link.server.as_ref().unwrap().name, two.name);
        });
    }
    // A notification from before this computer's service restarted, whose
    // session had the same id.
    let mut before = requests[0].clone();
    before.created_ms = before.created_ms.map(|made| made - 1);
    let watched = person.watched();
    let app: &mut TestAppContext = person.cx;
    app.update(|cx| background.show(Some(&before.id()), cx));
    app.run_until_parked();
    assert_eq!(person.watched(), watched, "it opens no other session");
    let mut open = |person: &mut Person, id: &str| {
        // Not from inside the window, which `VisualTestContext::update` is.
        let app: &mut TestAppContext = person.cx;
        app.update(|cx| background.show(Some(id), cx));
        person.cx.run_until_parked();
        let window = person.cx.windows()[0];
        let shown = window.update(person.cx, |root, _, cx| {
            let view = shown(root, cx).expect("the frame");
            let view = view.read(cx).agent().expect("a watched tab").read(cx);
            assert!(view.link.created_ms().is_some(), "the alert knows which");
            let server = view.link.server.as_ref().map(|on| on.name.clone());
            (server, view.tab.clone())
        });
        shown.unwrap()
    };
    let tab = one.browser.tab.clone();
    let mut check = |person: &mut Person| {
        for (id, name) in [
            (&ids[1], Some(&two.name)),
            (&ids[0], Some(&one.name)),
            (&on_here, None),
        ] {
            let at = (name.cloned(), tab.clone());
            assert_eq!(open(person, id), at);
            assert_eq!(open(person, id), at, "again");
        }
    };
    check(&mut person);
    for id in [&ids[1], &on_here, &ids[0]] {
        person.cx.windows()[0]
            .update(person.cx, |_, window, _| window.remove_window())
            .unwrap();
        person.cx.run_until_parked();
        assert!(person.cx.windows().is_empty());
        let (server, _) = open(&mut person, id);
        let own = [&one.name, &two.name]
            .into_iter()
            .find(|name| id.contains(*name));
        assert_eq!(server.as_ref(), own);
    }

    // The person takes a server off the list.
    person.servers.update(person.cx, |servers, cx| {
        let id = servers.id_of(&one.name).unwrap();
        servers.take_off(id, cx);
    });
    let heard = person.servers.read_with(person.cx, |s, _| s.heard());
    let steps = told.update_servers(&heard);
    assert_eq!(steps, [Step::Withdraw(ids[0].clone())]);
}

/// This computer's service is stopped all the while.
#[gpui::test]
fn the_agent_has_its_tab_when_the_connection_is_lost_or_the_server_goes(cx: &mut TestAppContext) {
    let (mut one, mut two) = (Machine::new("one"), Machine::new("two"));
    let dir = tempfile::tempdir().unwrap();
    let mut person = Person::new(&[&one, &two], stopped(&dir), cx);
    person.choose(&one);
    let home = person.home();
    // The server's answer can come before this computer's.
    person.until("this computer's service is not running", |person| {
        let why = home.read_with(person.cx, |home, cx| home.sidebar.read(cx).message.clone());
        why.as_deref() == Some(super::session_list::NOT_RUNNING)
    });
    person.press("enter");
    person.take_control();
    assert!(one.held_by_the_person());
    one.lead(None);
    person.until("the window says so", |person| {
        matches!(person.notice(), Some((Notice::Ended, _)))
    });
    let (_, why) = person.notice().unwrap();
    assert!(why.starts_with(&format!("{}: ", one.name)), "{why}");
    person.until("the agent has its tab back", |_| !one.held_by_the_person());

    person.go_to(Target::Home);
    person.choose(&two);
    person.press("enter");
    person.take_control();
    assert!(two.held_by_the_person());
    person.servers.update(person.cx, |servers, cx| {
        let id = servers.id_of(&two.name).unwrap();
        servers.take_off(id, cx);
    });
    person.cx.run_until_parked();
    let why = "This server is not in your list any more.";
    let why = format!("{}: {why}", two.name);
    assert_eq!(person.notice(), Some((Notice::Ended, why)));
    let watched = person.watched();
    let tabs = watched.read_with(person.cx, |view, _| view.tabs.clone());
    assert_eq!(tabs, None, "there is no way back to it");
    person.until("the agent has its tab back", |_| !two.held_by_the_person());
}

/// The way back, an offer and an alert were there before the server went.
#[gpui::test]
fn no_way_leads_to_a_server_that_is_off_the_list(cx: &mut TestAppContext) {
    let one = Machine::new("one");
    let dir = tempfile::tempdir().unwrap();
    let mut person = Person::new(&[&one], stopped(&dir), cx);
    person.choose(&one);
    person.press("enter");
    person.take_control();
    let watched = person.watched();
    watched.update_in(person.cx, |view, window, cx| {
        view.change_control(window, cx)
    });
    person.until("the agent has its tab back", |person| {
        watched.read_with(person.cx, |view, _| !view.control.driving)
    });
    let link = watched.read_with(person.cx, |view, _| view.link.clone());
    person.press("ctrl-,");
    let settings = (person.frame()).read_with(person.cx, |view, _| view.screen.is_some());
    assert!(settings);
    drop(watched);
    person.servers.update(person.cx, |servers, cx| {
        let id = servers.id_of(&one.name).unwrap();
        servers.take_off(id, cx);
    });
    person.cx.run_until_parked();
    one.line.lock().unwrap().asked.clear();
    person.press("escape");
    person.home();
    person.go_to(Target::Tab(link.into(), one.browser.tab.clone()));
    person.home();
    let until = Instant::now() + Duration::from_millis(300);
    person.until("a connection had the time", |_| Instant::now() > until);
    assert_eq!(one.asked(), BTreeSet::new());
}

/// A restarted service on this computer gives the id to another session.
#[gpui::test]
fn a_session_here_that_got_the_id_since_is_never_driven(cx: &mut TestAppContext) {
    let mut here = Machine::new("here");
    let mut person = Person::new(&[], here.browser.endpoint.clone(), cx);
    let listed = here.runtime.block_on(here.browser.endpoint.list_sessions());
    let made = listed.unwrap()[0].created_ms;
    let link = |created_ms, person: &mut Person| {
        Link::new(
            &here.browser.endpoint,
            &here.browser.session,
            Some(created_ms),
            person.runtime.handle().clone(),
            person.cx.update(|_, cx| cx.svg_renderer()),
        )
    };
    let (earlier, same) = (link(made - 1, &mut person), link(made, &mut person));
    let tab = here.browser.tab.clone();
    person.go_to(Target::Tab(earlier.into(), tab.clone()));
    let watched = person.watched();
    // Keys can ask before anything shows.
    watched.update_in(person.cx, |view, window, cx| {
        view.change_control(window, cx);
        assert!(view.pending.is_some());
    });
    person.until("the watch ends", |person| {
        person.notice() == Some((Notice::Ended, SESSION_ENDED.to_owned()))
    });
    watched.read_with(person.cx, |view, _| {
        assert!(view.frame.is_none(), "nor does the person see it");
        assert_eq!(view.link.created_ms(), Some(made - 1));
    });
    assert!(!here.held_by_the_person());

    person.go_to(Target::Tab(same.into(), tab));
    person.take_control();
    assert!(here.held_by_the_person());
}

/// The two sessions of a computer whose service restarts, and the window.
fn restarts<'a>(cx: &'a mut TestAppContext) -> (Machine, Machine, Restarts, Person<'a>) {
    let first = Machine::new("first");
    // Only the time tells the two sessions apart.
    std::thread::sleep(Duration::from_millis(5));
    let second = Machine::new("second");
    let service = Restarts::new(&first, &second);
    let person = Person::new(&[], service.endpoint.clone(), cx);
    (first, second, service, person)
}

/// Nothing of the person's came to the session that has the id now.
fn is_untouched(second: &mut Machine, service: &Restarts) {
    assert!(!second.held_by_the_person());
    assert!(second.browser.driven().is_empty());
    let asked = service.asked();
    // What the window lists, and what it asks of a service as such.
    let of_a_tab = |op: &&String| {
        ["watch", "drive", "session_tabs", "grant"]
            .iter()
            .any(|of| op.contains(of))
    };
    let touched: Vec<_> = asked.iter().filter(of_a_tab).collect();
    assert!(touched.is_empty(), "{asked:?}");
}

/// The service restarts right after a connection found the session.
#[gpui::test]
fn a_restart_between_two_connections_leads_to_no_other_session(cx: &mut TestAppContext) {
    restarts_after_a_look(true, cx);
}

/// An alert and the command line know the id alone. The first connection finds
/// out which session that is, for all of them.
#[gpui::test]
fn a_restart_after_the_first_look_leads_to_no_other_session(cx: &mut TestAppContext) {
    restarts_after_a_look(false, cx);
}

fn restarts_after_a_look(known: bool, cx: &mut TestAppContext) {
    let (first, mut second, service, mut person) = restarts(cx);
    let listed = (first.runtime).block_on(first.browser.endpoint.list_sessions());
    let made = listed.unwrap()[0].created_ms;
    let link = Link::new(
        &service.endpoint,
        &first.browser.session,
        known.then_some(made),
        person.runtime.handle().clone(),
        person.cx.update(|_, cx| cx.svg_renderer()),
    );
    let frame = person.frame();
    person.until("the sidebar has its own connection", |person| {
        let sidebar = frame.read_with(person.cx, |view, _| view.sidebar.clone());
        !sidebar
            .read_with(person.cx, |view, cx| view.stops(cx))
            .is_empty()
    });
    service.restart_after_a_look();
    let tab = first.browser.tab.clone();
    person.go_to(Target::Tab(link.clone().into(), tab.clone()));
    person.until("the service restarts", |_| service.has_restarted());
    person.until("the session is known", |_| link.created_ms() == Some(made));
    // What connected before that is still with the first one. Now all of it
    // connects again.
    person.go_to(Target::Home);
    person.go_to(Target::Tab(link.into(), tab));
    let watched = person.watched();
    watched.update_in(person.cx, |view, window, cx| {
        view.change_control(window, cx)
    });
    person.until("the watch ends", |person| {
        person.notice() == Some((Notice::Ended, SESSION_ENDED.to_owned()))
    });
    assert!(service.asked().contains("list_sessions"));
    is_untouched(&mut second, &service);
}

/// The person chooses in the list, which knows the session, what the window
/// shows by its id alone and has not reached yet.
#[gpui::test]
fn a_session_the_window_does_not_know_yet_is_not_the_one_of_the_list(cx: &mut TestAppContext) {
    let (_first, _second, service, person) = restarts(cx);
    let tasks = person.runtime.handle().clone();
    let svg = person.cx.update(|_, cx| cx.svg_renderer());
    let link = |made| Link::new(&service.endpoint, "w1", made, tasks.clone(), svg.clone());
    let (unknown, known, later) = (link(None), link(Some(1)), link(Some(2)));
    assert!(!unknown.same_session(&known));
    assert!(unknown.same_session(&link(None)));
    assert!(known.same_session(&unknown), "an alert opens in its watch");
    assert!(known.same_session(&known.clone()));
    assert!(!known.same_session(&later));
}

/// The window takes a tab of the person's own by itself.
#[gpui::test]
fn after_a_restart_no_other_tab_is_taken_for_the_persons_own(cx: &mut TestAppContext) {
    let (first, mut second, service, mut person) = restarts(cx);
    let listed = (first.runtime).block_on(first.browser.endpoint.list_sessions());
    let mut link = Link::new(
        &service.endpoint,
        &first.browser.session,
        Some(listed.unwrap()[0].created_ms),
        person.runtime.handle().clone(),
        person.cx.update(|_, cx| cx.svg_renderer()),
    );
    link.own = Some(Default::default());
    service.restart();
    let mut own = link.open(&first.browser.tab);
    own.tasks.remove(0).abort();
    own.send.send(Command::TakeControl).unwrap();
    person.until("it is refused", |_| own.control.borrow().error.is_some());
    is_untouched(&mut second, &service);
}

/// Each part of the window connects again after the restart.
#[gpui::test]
fn after_a_restart_no_part_of_the_window_takes_another_session(cx: &mut TestAppContext) {
    // An alert and the command line know the id alone.
    let (first, mut second, service, mut person) = restarts(cx);
    let link = Link::new(
        &service.endpoint,
        &first.browser.session,
        None,
        person.runtime.handle().clone(),
        person.cx.update(|_, cx| cx.svg_renderer()),
    );
    person.go_to(Target::Tab(link.into(), first.browser.tab.clone()));
    person.take_control();
    let watched = person.watched();
    person.until("the window knows the session and its tab", |person| {
        watched.read_with(person.cx, |view, _| {
            view.tabs.is_some() && view.link.created_ms().is_some()
        })
    });
    service.restart();
    person.until("the watch ends", |person| {
        watched.read_with(person.cx, |view, _| view.ended.is_some())
    });
    person.until("its tabs go from the list", |person| {
        watched.read_with(person.cx, |view, _| view.tabs.is_none())
    });
    // As with a click just before that, with Notes open.
    let link = watched.read_with(person.cx, |view, _| view.link.clone());
    person.go_to(Target::Tab(link.into(), Tab("t9".into())));
    watched.update_in(person.cx, |view, window, cx| {
        assert!(view.ended.is_none());
        view.start_notes(window, cx);
        view.send.send(Command::TakeControl).unwrap();
        view.send.send(Command::Input(CLICK)).unwrap();
    });
    person.until("the session is gone", |person| {
        person.notice() == Some((Notice::Ended, SESSION_ENDED.to_owned()))
    });
    is_untouched(&mut second, &service);
}

/// Only the look before the notes fails: no new connection gets in.
#[gpui::test]
fn a_pick_whose_notes_do_not_start_does_not_wait_on(cx: &mut TestAppContext) {
    let here = Machine::new("here");
    let endpoint = here.browser.endpoint.clone();
    let mut person = Person::new(&[], endpoint.clone(), cx);
    let (tasks, svg) = (
        person.runtime.handle().clone(),
        person.cx.update(|_, cx| cx.svg_renderer()),
    );
    let link = Link::new(&endpoint, &here.browser.session, None, tasks, svg);
    let tab = here.browser.tab.clone();
    person.go_to(Target::Tab(link.into(), tab.clone()));
    person.take_control();
    let watched = person.watched();
    let token = endpoint.state_dir.unwrap().join("owner-token");
    std::fs::remove_file(token).unwrap();
    watched.update_in(person.cx, |view, window, cx| {
        view.start_pick(NotesAction::Annotate(tab), window, cx);
        assert!(view.annotating());
    });
    person.until("the pick is over", |person| {
        watched.read_with(person.cx, |view, _| !view.annotating())
    });
    watched.read_with(person.cx, |view, _| assert!(view.ended.is_none()));
}

/// The person sees nothing any more, while the connection they drive over
/// still works.
#[gpui::test]
fn no_input_follows_the_last_picture(cx: &mut TestAppContext) {
    let mut one = Machine::new("one");
    let dir = tempfile::tempdir().unwrap();
    let mut person = Person::new(&[&one], stopped(&dir), cx);
    person.choose(&one);
    person.press("enter");
    person.take_control();
    let watched = person.watched();
    // Control can come first, and then no connection has the pictures yet.
    person.until("the window asks for pictures", |_| {
        one.asked().contains("watch")
    });
    one.lose_pictures();
    let wait = |person: &Person, ms| {
        (person.runtime).block_on(async { tokio::time::sleep(Duration::from_millis(ms)).await });
    };
    // Its first task reads the pictures.
    let ended =
        |person: &Person| watched.read_with(person.cx, |view, _| view.tasks[0].is_finished());
    let started = Instant::now();
    while !ended(&person) {
        assert!(started.elapsed() < Duration::from_secs(20));
        wait(&person, 20);
    }
    // The window is busy and has not heard of it yet.
    watched.update(person.cx, |view, _| view.input(CLICK));
    wait(&person, 200);
    person.until("the window says so", |person| {
        watched.read_with(person.cx, |view, _| view.ended.is_some())
    });
    person.until("the agent has its tab back", |_| !one.held_by_the_person());
    let driven = one.browser.driven();
    assert!(driven.is_empty(), "{driven:?}");
}

/// The service restarts, or the name leads elsewhere by now: another session
/// has the ids.
#[gpui::test]
fn a_session_that_got_the_id_since_is_never_touched(cx: &mut TestAppContext) {
    let one = Machine::new("one");
    // Only the time tells the two sessions apart.
    std::thread::sleep(Duration::from_millis(5));
    let mut other = Machine::new("other");
    let dir = tempfile::tempdir().unwrap();
    let mut person = Person::new(&[&one], stopped(&dir), cx);
    person.choose(&one);
    person.press("enter");
    person.take_control();
    let watched = person.watched();
    person.until("the sidebar lists the tab", |person| {
        watched.read_with(person.cx, |view, _| view.tabs.is_some())
    });
    let tabs = watched.read_with(person.cx, |view, _| view.tabs.clone().unwrap());
    one.line.lock().unwrap().asked.clear();
    one.lead(Some(other.browser.endpoint.clone()));
    person.until("the window says that it is lost", |person| {
        watched.read_with(person.cx, |view, _| view.ended.is_some())
    });
    person.until("its tabs go from the list", |person| {
        watched.read_with(person.cx, |view, _| view.tabs.is_none())
    });
    // As with a click just before that.
    let link = watched.read_with(person.cx, |view, _| view.link.clone());
    person.go_to(Target::Tab(link.into(), Tab(tabs[0].id.clone())));
    assert_eq!(person.watched(), watched, "a tab of the same session");
    watched.update(person.cx, |view, _| {
        view.send.send(Command::TakeControl).unwrap();
        view.send.send(Command::Input(CLICK)).unwrap();
    });
    let ended = format!("{}: The watched session ended.", one.name);
    person.until("the session is gone", |person| {
        person.notice() == Some((Notice::Ended, ended.clone()))
    });
    assert!(!other.held_by_the_person());
    assert!(other.browser.driven().is_empty());
    let asked = one.asked();
    let looks = ["get_browser_app", "list_sessions"];
    assert!(
        asked.iter().all(|op| looks.contains(&op.as_str())),
        "{asked:?}"
    );
}
