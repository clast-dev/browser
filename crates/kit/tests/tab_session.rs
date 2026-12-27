//! The tab session against a scripted service: no window, no browser.
#![cfg(unix)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_kit::tabs::{
    Ability, ControlError, HostFuture, Load, MaySleep, PageHost, SessionTabs, Surface, TabChange,
    TabCommand, TabControl as _, TabEvent, TabSession, Tabs,
};
use clast_browser_sdk::{Endpoint, Event, Tab};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

/// A service with a list of tabs. It answers every request, reports a tab
/// that opens or closes, and keeps what it was asked.
struct Service {
    endpoint: Endpoint,
    state: Arc<Mutex<State>>,
    _dir: tempfile::TempDir,
}

#[derive(Default)]
struct State {
    tabs: Vec<(String, String)>,
    opened: usize,
    asked: Vec<Value>,
    subscribers: Vec<mpsc::UnboundedSender<Option<Value>>>,
    /// Navigations wait until the session gives them up.
    hold_navigation: bool,
    /// The tabs whose held navigation the session gave up.
    abandoned: Vec<String>,
    /// What the workspace's browser can do; `None` answers with an error.
    capabilities: Option<Vec<&'static str>>,
    /// The service does not list its tabs.
    refuse_lists: bool,
    /// The tabs an agent has from a code.
    shared: Vec<&'static str>,
}

impl State {
    fn event(&mut self, event: Value) {
        self.subscribers
            .retain(|events| events.send(Some(event.clone())).is_ok());
    }

    fn answer(&mut self, op: &Value) -> Value {
        self.asked.push(op.clone());
        let tab = op["tab"].as_str().unwrap_or_default().to_owned();
        let known = self.tabs.iter().any(|(id, _)| *id == tab);
        match (op["op"].as_str().unwrap(), &self.capabilities) {
            ("workspace_capabilities", Some(can)) => {
                return json!({"ok": {"kind": "workspace_capabilities", "capabilities": can}});
            }
            ("workspace_capabilities", None) => {
                return json!({"err": {"code": "host_unavailable", "message": "no host"}});
            }
            _ => {}
        }
        match op["op"].as_str().unwrap() {
            "list_tabs" if self.refuse_lists => {
                json!({"err": {"code": "timeout", "message": "the browser is busy"}})
            }
            "list_tabs" => {
                let tabs: Vec<_> = self
                    .tabs
                    .iter()
                    .map(|(id, url)| {
                        let agent = json!({"grant": "g1", "name": "agent",
                            "mark": {"color": 0, "glyph": "Ag"}});
                        let shared = self.shared.iter().filter(|shared| *shared == id);
                        let agents: Vec<_> = shared.map(|_| agent.clone()).collect();
                        json!({"tab": id, "url": url, "revision": 1, "shared_with": agents,
                            "can_go_back": false, "can_go_forward": false,
                            "title": {"origin": url, "nonce": "n", "text": ""}})
                    })
                    .collect();
                json!({"ok": {"kind": "tabs", "tabs": tabs}})
            }
            "open_tab" => {
                self.opened += 1;
                let id = format!("t{}", self.opened);
                self.tabs.push((id.clone(), "about:blank".into()));
                self.event(json!({"kind": "tab_opened", "tab": id}));
                json!({"ok": {"kind": "tab", "tab": id}})
            }
            _ if !known => json!({"err": {"code": "unknown_tab", "message": "no such tab"}}),
            "close_tab" => {
                self.tabs.retain(|(id, _)| *id != tab);
                self.event(json!({"kind": "tab_closed", "tab": tab}));
                json!({"ok": {"kind": "done"}})
            }
            "tab_info" => json!({"ok": {"kind": "tab_info", "tab": tab, "url": "about:blank",
                "revision": 1, "can_go_back": true, "can_go_forward": false,
                "title": {"origin": "", "nonce": "n", "text": ""}}}),
            _ => json!({"ok": {"kind": "done"}}),
        }
    }
}

async fn send(stream: &mut OwnedWriteHalf, message: Value) -> bool {
    let line = format!("{message}\n");
    stream.write_all(line.as_bytes()).await.is_ok()
}

async fn serve(
    mut lines: tokio::io::Lines<BufReader<OwnedReadHalf>>,
    mut stream: OwnedWriteHalf,
    state: Arc<Mutex<State>>,
) {
    let mut next = async || -> Option<Value> {
        let line = lines.next_line().await.ok()??;
        Some(serde_json::from_str(&line).unwrap())
    };
    let Some(hello) = next().await else { return };
    assert_eq!(hello["type"], "hello");
    let role = json!({"kind": "host", "workspace": "w1"});
    send(&mut stream, json!({"type": "welcome", "role": role})).await;
    while let Some(request) = next().await {
        let op = &request["op"];
        let reply =
            |result: Value| json!({"type": "response", "id": request["id"], "result": result});
        if op["op"] == "subscribe" {
            let (sender, mut events) = mpsc::unbounded_channel();
            {
                let mut state = state.lock().unwrap();
                state.asked.push(op.clone());
                state.subscribers.push(sender);
            }
            send(&mut stream, reply(json!({"ok": {"kind": "done"}}))).await;
            while let Some(Some(event)) = events.recv().await {
                if !send(&mut stream, json!({"type": "event", "event": event})).await {
                    return;
                }
            }
            return;
        }
        let held = op["op"] == "navigate" && state.lock().unwrap().hold_navigation;
        let result = state.lock().unwrap().answer(op);
        if held {
            assert!(next().await.is_none());
            let tab = op["tab"].as_str().unwrap().to_owned();
            state.lock().unwrap().abandoned.push(tab);
            return;
        }
        send(&mut stream, reply(result)).await;
    }
}

impl Service {
    fn start(tabs: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("browser.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(State {
            tabs: tabs
                .iter()
                .map(|id| ((*id).to_owned(), format!("https://{id}.test/")))
                .collect(),
            ..State::default()
        }));
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, write) = UnixStream::into_split(stream);
                let lines = BufReader::new(read).lines();
                tokio::spawn(serve(lines, write, shared.clone()));
            }
        });
        Self {
            endpoint: Endpoint {
                socket,
                state_dir: None,
                token: None,
                host_token: Some("person".into()),
            },
            state,
            _dir: dir,
        }
    }

    async fn connect(&self) -> TabSession {
        TabSession::connect(&self.endpoint).await.unwrap().0
    }

    fn event(&self, event: Value) {
        self.state.lock().unwrap().event(event);
    }

    fn asked(&self, op: &str) -> usize {
        let state = self.state.lock().unwrap();
        state.asked.iter().filter(|asked| asked["op"] == op).count()
    }

    /// Starts a load in each tab that the service holds.
    async fn hold_loads(&self, session: &mut TabSession, tabs: &[&str]) {
        self.state.lock().unwrap().hold_navigation = true;
        for tab in tabs {
            let load = Load::Address("https://slow.test/".into());
            session.load(Tab((*tab).into()), load).await.unwrap();
        }
        self.wait("the loads to arrive", || {
            self.asked("navigate") == tabs.len()
        })
        .await;
    }

    async fn abandons(&self, tabs: &[&str]) {
        self.wait("the loads to be given up", || {
            self.state.lock().unwrap().abandoned == tabs
        })
        .await;
    }

    async fn wait(&self, what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Runs the session as a window does until `ready`.
async fn until(session: &mut TabSession, mut ready: impl FnMut(&Tabs) -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready(session.tabs()) {
            if let TabEvent::Browser(event) = session.recv().await.unwrap() {
                session.apply(&event).await.unwrap();
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the tabs stayed {:?}", session.tabs()));
}

fn ids(tabs: &Tabs) -> Vec<&str> {
    tabs.tabs().iter().map(|tab| tab.tab.0.as_str()).collect()
}

fn shown(tabs: &Tabs) -> Option<&str> {
    tabs.active().map(|tab| tab.tab.0.as_str())
}

#[tokio::test]
async fn tabs_open_get_selected_and_close() {
    let service = Service::start(&["a"]);
    let mut session = service.connect().await;
    assert_eq!(
        (ids(session.tabs()), shown(session.tabs())),
        (vec!["a"], Some("a"))
    );

    session.open(None).await.unwrap();
    assert_eq!(shown(session.tabs()), Some("t1"), "a new tab is shown");
    assert!(session.tabs().shows_new_tab());

    session.select(Tab("a".into())).await.unwrap();
    assert_eq!(shown(session.tabs()), Some("a"));
    assert!(session.tabs().active().unwrap().can_go_back);
    let gone = session.select(Tab("gone".into())).await;
    assert!(gone.is_err());
    assert_eq!(
        shown(session.tabs()),
        Some("a"),
        "a failed select changes nothing"
    );

    // An agent's tab arrives as an event and does not take the window.
    service.event(json!({"kind": "tab_opened", "tab": "agent"}));
    until(&mut session, |tabs| tabs.tabs().len() == 3).await;
    assert_eq!(shown(session.tabs()), Some("a"));

    session.close(&Tab("a".into())).await.unwrap();
    until(&mut session, |tabs| tabs.tabs().len() == 2).await;
    assert_eq!(
        (ids(session.tabs()), shown(session.tabs())),
        (vec!["t1", "agent"], Some("t1"))
    );
}

/// The listing that says who has each tab is ahead of the events: a shared tab
/// that closed is gone from it before its `tab_closed` comes.
#[tokio::test]
async fn who_has_a_tab_is_read_again_without_moving_the_window() {
    let service = Service::start(&["a", "b", "c"]);
    let mut session = service.connect().await;
    session.select_now(&Tab("b".into()));
    let shared = |tabs: &Tabs| -> Vec<String> {
        let shared = tabs.tabs().iter().filter(|tab| tab.agents().count() == 1);
        shared.map(|tab| tab.tab.0.clone()).collect()
    };
    let changed = json!({"kind": "shares_changed"});
    service.state.lock().unwrap().shared = vec!["b", "c"];
    service.event(changed.clone());
    until(&mut session, |tabs| shared(tabs) == ["b", "c"]).await;

    {
        let mut state = service.state.lock().unwrap();
        state.tabs.retain(|(id, _)| id != "b");
        state.shared = vec!["c"];
    }
    service.event(changed.clone());
    until(&mut session, |tabs| shared(tabs) == ["c"]).await;
    assert_eq!(shown(session.tabs()), Some("b"), "its end is still to come");
    service.event(json!({"kind": "tab_closed", "tab": "b"}));
    until(&mut session, |tabs| tabs.tabs().len() == 2).await;
    assert_eq!(shown(session.tabs()), Some("c"), "the tab after it");

    // A tab that a shared one's page opened says so in the list only.
    {
        let mut state = service.state.lock().unwrap();
        state.tabs.push(("d".into(), "about:blank".into()));
        state.shared.push("d");
    }
    service.event(json!({"kind": "tab_opened", "tab": "d"}));
    until(&mut session, |tabs| shared(tabs) == ["c", "d"]).await;
    // A browser too busy to answer costs the window nothing.
    service.state.lock().unwrap().refuse_lists = true;
    service.event(changed);
    service.event(json!({"kind": "tab_closed", "tab": "a"}));
    until(&mut session, |tabs| ids(tabs) == ["c", "d"]).await;
    assert_eq!(shared(session.tabs()), ["c", "d"]);
}

#[tokio::test]
async fn missed_events_are_made_up_from_the_services_list() {
    let service = Service::start(&["closed", "kept"]);
    let mut session = service.connect().await;
    service.hold_loads(&mut session, &["closed", "kept"]).await;
    session.select_now(&Tab("kept".into()));

    // The service drops what a slow subscriber did not read. The old stream
    // stays open and says no more.
    let _old = {
        let mut state = service.state.lock().unwrap();
        state.tabs = vec![
            ("kept".into(), "https://moved.test/".into()),
            ("new".into(), "https://new.test/".into()),
        ];
        state.event(json!({"kind": "lagged", "missed": 7}));
        std::mem::take(&mut state.subscribers)
    };
    until(&mut session, |tabs| ids(tabs) == ["kept", "new"]).await;
    let kept = session.tabs().active().unwrap();
    assert_eq!(
        (kept.tab.0.as_str(), kept.url.as_str()),
        ("kept", "https://moved.test/")
    );
    assert!(kept.loading, "its own load still runs");
    service.abandons(&["closed"]).await;

    // Events come again, on a new subscription.
    service.event(json!({"kind": "tab_closed", "tab": "new"}));
    until(&mut session, |tabs| ids(tabs) == ["kept"]).await;
}

#[tokio::test]
async fn a_lost_connection_ends_the_wait_and_keeps_the_tabs() {
    let service = Service::start(&["a", "b"]);
    let mut session = service.connect().await;
    for events in service.state.lock().unwrap().subscribers.drain(..) {
        events.send(None).unwrap();
    }
    let lost = tokio::time::timeout(Duration::from_secs(5), session.recv()).await;
    assert!(lost.expect("the wait must end").is_err());
    assert_eq!(
        ids(session.tabs()),
        ["a", "b"],
        "the window can open them again"
    );
}

#[tokio::test]
async fn a_stop_ends_a_load_the_service_holds() {
    let service = Service::start(&["a"]);
    let mut session = service.connect().await;
    service.state.lock().unwrap().hold_navigation = true;
    let tab = Tab("a".into());
    let load = Load::Address("https://slow.test/".into());
    session.load(tab.clone(), load).await.unwrap();
    assert!(session.tabs().active().unwrap().loading);
    tokio::time::timeout(Duration::from_secs(5), session.stop(&tab))
        .await
        .expect("a stop must not wait for the page")
        .unwrap();
    let stopped = session.tabs().active().unwrap();
    assert!(!stopped.loading);
    assert_eq!(stopped.navigation_error, None);
}

/// An app's own views: loads are recorded and never end by themselves.
#[derive(Default)]
struct Views(Mutex<Vec<(String, Load)>>);

impl PageHost for Views {
    fn asleep(&self, _: &Tab) -> bool {
        false
    }

    fn navigate<'a>(&'a self, tab: &'a Tab, load: Load) -> HostFuture<'a, Result<(), String>> {
        self.0.lock().unwrap().push((tab.0.clone(), load));
        Box::pin(async { Err("The page refused.".into()) })
    }

    fn sleep_if_idle<'a>(&'a self, _: &'a Tab, _: Instant, _: MaySleep) -> HostFuture<'a, ()> {
        unreachable!("no sweep runs here")
    }
}

#[tokio::test]
async fn a_tab_the_person_holds_loads_in_the_apps_own_view() {
    let service = Service::start(&["a"]);
    let mut session = service.connect().await;
    let tab = Tab("a".into());
    session.take_control(&tab).await.unwrap();

    session.load(tab.clone(), Load::Reload).await.unwrap();
    let error = session.tabs().active().unwrap().navigation_error.clone();
    assert!(
        error.unwrap().contains("Hand back control"),
        "no view of its own"
    );

    let views = Arc::new(Views::default());
    session.set_host(views.clone());
    session.load(tab.clone(), Load::Back).await.unwrap();
    until(&mut session, |tabs| !tabs.active().unwrap().loading).await;
    let error = session.tabs().active().unwrap().navigation_error.clone();
    assert_eq!(error.as_deref(), Some("The page refused."));
    assert_eq!(*views.0.lock().unwrap(), [("a".to_owned(), Load::Back)]);

    session.hand_back(&tab).await.unwrap();
    session.load(tab, Load::Reload).await.unwrap();
    until(&mut session, |tabs| !tabs.active().unwrap().loading).await;
    assert_eq!(
        views.0.lock().unwrap().len(),
        1,
        "the service loads it again"
    );
    assert_eq!(service.asked("reload"), 1);
}

#[tokio::test]
async fn a_browsers_exit_ends_its_loads_and_a_new_tab_starts_over() {
    let service = Service::start(&["a"]);
    let mut session = service.connect().await;
    service.hold_loads(&mut session, &["a"]).await;
    session
        .apply(&Event::BrowserExited { crashed: true })
        .await
        .unwrap();
    service.abandons(&["a"]).await;
    assert!(session.tabs().tabs().is_empty());
    assert_eq!(session.tabs().browser_exit(), Some(true));

    session.open(None).await.unwrap();
    assert_eq!(shown(session.tabs()), Some("t1"));
    assert_eq!(session.tabs().browser_exit(), None);
}

/// The changes up to the one `last` accepts, without what the rows say.
async fn changes(
    from: &mut mpsc::UnboundedReceiver<TabChange>,
    last: impl Fn(&TabChange) -> bool,
) -> Vec<String> {
    let mut heard = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let change = from.recv().await.expect("the session goes on");
            heard.push(match &change {
                TabChange::Opened(tab) => format!("opened {}", tab.0),
                TabChange::Changed(row) => format!("{} at {}", row.tab.0, row.url),
                TabChange::Shown(tab) => {
                    format!("shown {}", tab.as_ref().map_or("none", |tab| &tab.0))
                }
                TabChange::Closed(tab) => format!("closed {}", tab.0),
                TabChange::Failed(tab, why) => format!("{tab:?} failed: {why}"),
            });
            if last(&change) {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only heard {heard:?}"));
    heard
}

#[tokio::test]
async fn a_window_controls_its_tabs_and_hears_what_became_of_them() {
    let service = Service::start(&["a"]);
    let (mut tabs, mut from) = SessionTabs::start(service.connect().await);
    assert_eq!(tabs.surface(), Surface::Streamed);
    let shows = |id: &'static str| {
        move |change: &TabChange| *change == TabChange::Shown(Some(Tab(id.into())))
    };
    assert_eq!(
        changes(&mut from, shows("a")).await,
        ["opened a", "a at https://a.test/", "shown a"]
    );

    tabs.control(TabCommand::Open(None)).unwrap();
    assert_eq!(
        changes(&mut from, shows("t1")).await,
        ["opened t1", "t1 at about:blank", "shown t1"]
    );
    tabs.control(TabCommand::Select(Tab("a".into()))).unwrap();
    changes(&mut from, shows("a")).await;

    let address = |address: &str| {
        let load = Load::Address(address.into());
        TabCommand::Load(Tab("a".into()), load)
    };
    tabs.control(address("ftp://a.test/")).unwrap();
    let refused = changes(&mut from, |change| matches!(change, TabChange::Failed(..))).await;
    assert!(
        refused.last().unwrap().contains("HTTP or HTTPS"),
        "{refused:?}"
    );
    tabs.control(address("a.test/next")).unwrap();
    service
        .wait("the load", || service.asked("navigate") == 1)
        .await;

    tabs.control(TabCommand::Close(Tab("a".into()))).unwrap();
    let closed = changes(&mut from, shows("t1")).await;
    assert!(closed.contains(&"closed a".to_owned()), "{closed:?}");

    // Letting go of the tabs ends the session.
    drop(tabs);
    let ended = async { while from.recv().await.is_some() {} };
    let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
    ended.expect("the session ends");
}

#[tokio::test]
async fn what_the_browser_cannot_do_is_refused_before_it_is_sent() {
    let service = Service::start(&["a"]);
    service.state.lock().unwrap().capabilities = Some(vec!["open", "navigate"]);
    let (mut tabs, _from) = SessionTabs::start(service.connect().await);
    for (ability, supported) in [
        (Ability::Open, true),
        (Ability::Go, true),
        (Ability::Select, true),
        (Ability::Close, true),
        (Ability::Back, false),
        (Ability::Forward, false),
        (Ability::Reload, false),
        (Ability::Stop, false),
    ] {
        assert_eq!(tabs.supports(ability), supported, "{ability:?}");
    }
    let back = tabs.control(TabCommand::Load(Tab("a".into()), Load::Back));
    assert_eq!(back, Err(ControlError::Unsupported(Ability::Back)));
    assert_eq!(back.unwrap_err().to_string(), "This tab cannot go back.");

    // The next command arrives, so the refused one had its chance to.
    let load = Load::Address("https://a.test/next".into());
    tabs.control(TabCommand::Load(Tab("a".into()), load))
        .unwrap();
    service
        .wait("the load", || service.asked("navigate") == 1)
        .await;
    assert_eq!(service.asked("back"), 0);

    // A tab that could not load its address is not opened blank either.
    service.state.lock().unwrap().capabilities = Some(vec!["open"]);
    let (mut tabs, _from) = SessionTabs::start(service.connect().await);
    let open = tabs.control(TabCommand::Open(Some("https://a.test/".into())));
    assert_eq!(open, Err(ControlError::Unsupported(Ability::Go)));
    assert_eq!(tabs.control(TabCommand::Open(None)), Ok(()));

    // Nor by a window that asks the session itself.
    service
        .wait("the blank tab", || service.asked("open_tab") == 1)
        .await;
    let mut session = service.connect().await;
    let open = TabCommand::Open(Some("https://a.test/".into()));
    let refused = session.control(open).await.unwrap_err();
    assert_eq!(refused.to_string(), "This tab cannot go to an address.");
    assert_eq!(service.asked("open_tab"), 1);
}

#[tokio::test]
async fn a_session_that_missed_events_ends_when_it_cannot_make_them_up() {
    let service = Service::start(&["a"]);
    let (_tabs, mut from) = SessionTabs::start(service.connect().await);
    service.state.lock().unwrap().refuse_lists = true;
    service.event(json!({"kind": "lagged", "missed": 7}));
    let failed = changes(&mut from, |change| matches!(change, TabChange::Failed(..))).await;
    assert!(failed.last().unwrap().contains("busy"), "{failed:?}");
    let next = tokio::time::timeout(Duration::from_secs(5), from.recv()).await;
    assert_eq!(next.expect("the session ends"), None);
}
