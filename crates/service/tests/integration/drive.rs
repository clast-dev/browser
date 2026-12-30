//! #10: a person drives an agent's headless tab from its watch, over the
//! socket with the fake engine. The owner token drives and watches; agents
//! use the workspace token. What the engine saw is read from its log.

mod hanging;
mod multiplex;

use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_engine_fake::{DrivingEngine, FAKE_JPEG, FAKE_PNG, KeyLog};
use clast_browser_sdk::{
    Client, DriveInput, ErrorCode, Event, FrameFormat, Gesture, Origin, Popup, Press, Subscription,
    Tab, Unit, Watch, WatchFrame,
};
use clast_browser_service::Service;

struct Env {
    _service: Arc<Service>,
    log: KeyLog,
    socket: std::path::PathBuf,
    owner: String,
    token: String,
    host: String,
    session: String,
    tab: Tab,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("browser.sock");
    let listener = clast_browser_os::local::Listener::bind(&socket).unwrap();
    let log = KeyLog::default();
    let (service, owner) = Service::new(DrivingEngine(log.clone()), dir.path().join("files"));
    tokio::spawn(service.clone().serve(listener));
    let grant = Client::connect(&socket, &owner)
        .await
        .unwrap()
        .create_workspace()
        .await
        .unwrap();
    let mut setup = Client::connect(&socket, &grant.token).await.unwrap();
    let tab = setup.open_tab(Some("http://fixture.test/a")).await.unwrap();
    Env {
        _service: service,
        log,
        socket,
        owner,
        token: grant.token,
        host: grant.host_token,
        session: grant.workspace,
        tab,
        _dir: dir,
    }
}

impl Env {
    async fn agent(&self) -> Client {
        Client::connect(&self.socket, &self.token).await.unwrap()
    }

    async fn owner(&self) -> Client {
        Client::connect(&self.socket, &self.owner).await.unwrap()
    }

    async fn events(&self) -> Subscription {
        self.agent().await.subscribe().await.unwrap()
    }

    async fn watch(&self, tab: &Tab) -> Watch {
        Watch::open(self.owner().await, &self.session, tab)
            .await
            .unwrap()
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn lines(&self, prefix: &str) -> Vec<String> {
        let log = self.log();
        log.into_iter().filter(|l| l.starts_with(prefix)).collect()
    }
}

fn click(x: f64, y: f64) -> DriveInput {
    DriveInput::Click {
        x,
        y,
        count: 1,
        extend: false,
    }
}

fn code<T: std::fmt::Debug>(result: clast_browser_sdk::Result<T>) -> Option<ErrorCode> {
    result.expect_err("the call ran").code()
}

#[tokio::test]
async fn watching_and_answering_a_dialog_preserves_density_until_hand_back() {
    let env = start().await;
    let (session, tab) = (&env.session, &env.tab);
    let mut agent = env.agent().await;
    agent
        .navigate(tab, "http://fixture.test/dialog")
        .await
        .unwrap();
    assert_eq!(
        code(agent.press(tab, None, "Enter").await),
        Some(ErrorCode::DialogOpen)
    );
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(session, tab, click(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(session, tab, DriveInput::Scale { scale: 2.0 })
        .await
        .unwrap();
    let open = driver
        .browser()
        .watched_dialog(session, tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    assert_eq!(env.lines("drive_scale"), ["drive_scale t1 2"]);
    driver
        .browser()
        .answer_watched_dialog(session, tab, open.id, true, None)
        .await
        .unwrap();
    assert_eq!(env.lines("drive_scale"), ["drive_scale t1 2"]);
    driver.browser().drive_end(session, tab).await.unwrap();
    assert_eq!(
        env.lines("drive_scale"),
        ["drive_scale t1 2", "drive_scale t1 1"]
    );
}

#[tokio::test]
async fn watched_dialog_answers_belong_to_the_active_driver_and_the_observed_dialog() {
    let env = start().await;
    let (session, tab) = (&env.session, &env.tab);
    let mut agent = env.agent().await;
    let mut driver = env.owner().await;
    let mut other_owner = env.owner().await;
    agent
        .navigate(tab, "http://fixture.test/dialog")
        .await
        .unwrap();
    assert_eq!(
        code(agent.press(tab, None, "Enter").await),
        Some(ErrorCode::DialogOpen)
    );
    let before = driver.browser().watched_dialog(session, tab).await.unwrap();
    assert!(!before.driving);
    let first = before.dialog.unwrap();
    assert_eq!(
        code(agent.browser().watched_dialog(session, tab).await),
        Some(ErrorCode::Forbidden)
    );
    assert_eq!(
        code(
            driver
                .browser()
                .answer_watched_dialog(session, tab, first.id, true, None)
                .await
        ),
        Some(ErrorCode::Forbidden)
    );
    let take = || DriveInput::Compose {
        text: String::new(),
        selection: None,
    };
    driver.browser().drive(session, tab, take()).await.unwrap();
    assert!(
        driver
            .browser()
            .watched_dialog(session, tab)
            .await
            .unwrap()
            .driving
    );
    assert_eq!(
        code(agent.answer_dialog(tab, true, None).await),
        Some(ErrorCode::UnderHumanControl)
    );
    assert_eq!(
        code(
            other_owner
                .browser()
                .answer_watched_dialog(session, tab, first.id, true, None)
                .await
        ),
        Some(ErrorCode::UnderHumanControl)
    );
    assert!(
        driver
            .browser()
            .answer_watched_dialog(session, tab, first.id, true, None)
            .await
            .unwrap()
            .dialog
            .is_none()
    );
    driver.browser().drive_end(session, tab).await.unwrap();

    assert_eq!(
        code(agent.press(tab, None, "Enter").await),
        Some(ErrorCode::DialogOpen)
    );
    let second = driver
        .browser()
        .watched_dialog(session, tab)
        .await
        .unwrap()
        .dialog
        .unwrap();
    assert_ne!(first.id, second.id);
    driver.browser().drive(session, tab, take()).await.unwrap();
    assert_eq!(
        code(
            driver
                .browser()
                .answer_watched_dialog(session, tab, first.id, true, None)
                .await
        ),
        Some(ErrorCode::NoDialog)
    );
    assert_eq!(
        driver
            .browser()
            .watched_dialog(session, tab)
            .await
            .unwrap()
            .dialog
            .unwrap()
            .id,
        second.id
    );
    driver.browser().drive_end(session, tab).await.unwrap();
    agent.answer_dialog(tab, true, None).await.unwrap();
    let after = driver.browser().watched_dialog(session, tab).await.unwrap();
    assert!(!after.driving);
    assert!(after.dialog.is_none());
    agent.navigate(tab, "http://fixture.test/a").await.unwrap();
}

/// The next lease event, skipping page events.
async fn lease_event(events: &mut Subscription) -> Event {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .expect("an event in time")
            .unwrap()
            .expect("the stream is open");
        if matches!(event, Event::TakenOver { .. } | Event::HandedBack { .. }) {
            return event;
        }
    }
}

/// The next frame `watch` sends.
async fn frame(watch: &mut Watch) -> WatchFrame {
    tokio::time::timeout(Duration::from_secs(5), watch.next())
        .await
        .expect("a frame in time")
        .unwrap()
        .expect("the watch is open")
}

/// Waits until `check` holds for the engine's log.
async fn until(env: &Env, check: impl Fn(&[String]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check(&env.log()) {
        assert!(Instant::now() < deadline, "never: {:?}", env.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn an_agent_is_refused_while_the_person_drives_and_works_after_hand_back() {
    let env = start().await;
    let (mut agent, mut events, mut driver) =
        (env.agent().await, env.events().await, env.owner().await);

    driver
        .browser()
        .drive(&env.session, &env.tab, click(10.0, 20.0))
        .await
        .unwrap();
    let taken = Event::TakenOver {
        tab: env.tab.0.clone(),
    };
    assert_eq!(lease_event(&mut events).await, taken);
    let refused = agent.navigate(&env.tab, "http://fixture.test/b").await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    assert_eq!(
        code(agent.key_down(&env.tab, "a").await),
        Some(ErrorCode::UnderHumanControl)
    );

    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    let back = Event::HandedBack {
        tab: env.tab.0.clone(),
        disconnected: false,
    };
    assert_eq!(lease_event(&mut events).await, back);
    // Nobody holds it now: a no-op.
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    agent
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();
    assert_eq!(env.lines("drive_"), ["drive_click t1 10,20 1"]);
}

#[tokio::test]
async fn the_first_click_lands_once_after_the_agents_call_in_flight() {
    let env = start().await;
    let (mut holder, mut other) = (env.agent().await, env.agent().await);
    // The agent's key press stalls in the engine, holding the tab's input.
    other
        .navigate(&env.tab, "http://fixture.test/stall")
        .await
        .unwrap();
    let tab = env.tab.clone();
    let pressing = tokio::spawn(async move { holder.key_down(&tab, "a").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (session, tab) = (env.session.clone(), env.tab.clone());
    let mut driver = env.owner().await;
    let driving = tokio::spawn(async move {
        driver
            .browser()
            .drive(&session, &tab, click(400.5, 300.25))
            .await
            .map(|_| driver)
    });

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !driving.is_finished(),
        "the click waits for the agent's call"
    );
    assert!(env.lines("drive_").is_empty());

    other
        .navigate(&env.tab, "http://fixture.test/a")
        .await
        .unwrap();
    pressing.await.unwrap().expect("the agent's call finishes");
    let _driver = driving.await.unwrap().unwrap();
    let log = env.log();
    let at = |line: &str| log.iter().position(|l| l == line).expect(line);
    assert!(
        at("key_down t1 KeyA") < at("release_keys t1 KeyA"),
        "{log:?}"
    );
    assert!(
        at("release_keys t1 KeyA") < at("drive_click t1 400.5,300.25 1"),
        "{log:?}"
    );
    assert_eq!(env.lines("drive_"), ["drive_click t1 400.5,300.25 1"]);
}

/// #608: a stream can wait seconds for its page to start.
#[tokio::test]
async fn a_hand_back_ends_a_stream_that_still_starts() {
    let env = start().await;
    let slow = Some("http://fixture.test/slowstream");
    let slow = env.agent().await.open_tab(slow).await.unwrap();
    let mut watch = env.watch(&slow).await;
    assert_eq!(frame(&mut watch).await.format, FrameFormat::Png);
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &slow, click(1.0, 2.0))
        .await
        .unwrap();
    until(&env, |log| log.iter().any(|l| l == "frames_start t2")).await;
    driver
        .browser()
        .drive_end(&env.session, &slow)
        .await
        .unwrap();
    until(&env, |log| log.iter().any(|l| l == "frames_end t2")).await;
}

#[tokio::test]
async fn a_second_drive_ends_the_first_and_only_one_stream_runs() {
    let env = start().await;
    let other = env
        .agent()
        .await
        .open_tab(Some("http://fixture.test/b"))
        .await
        .unwrap();
    let mut events = env.events().await;
    let (mut first_watch, mut second_watch) = (env.watch(&env.tab).await, env.watch(&other).await);
    for watch in [&mut first_watch, &mut second_watch] {
        let still = frame(watch).await;
        assert_eq!(
            (still.image.as_slice(), still.format),
            (FAKE_PNG, FrameFormat::Png)
        );
        assert_eq!(still.css_size, Some([800.0, 600.0]));
    }

    let mut first = env.owner().await;
    first
        .browser()
        .drive(&env.session, &env.tab, click(1.0, 2.0))
        .await
        .unwrap();
    let streamed = frame(&mut first_watch).await;
    assert_eq!(
        (streamed.image.as_slice(), streamed.format),
        (FAKE_JPEG, FrameFormat::Jpeg)
    );
    assert_eq!(streamed.css_size, Some([800.0, 600.0]));
    assert_eq!(env.lines("frames_"), ["frames_start t1"]);

    // Another connection drives another tab: the first goes back first.
    let mut second = env.owner().await;
    second
        .browser()
        .drive(&env.session, &other, DriveInput::Text { text: "hi".into() })
        .await
        .unwrap();
    let mut leases = Vec::new();
    for _ in 0..3 {
        leases.push(lease_event(&mut events).await);
    }
    let handed = Event::HandedBack {
        tab: env.tab.0.clone(),
        disconnected: false,
    };
    let taken = |tab: &Tab| Event::TakenOver { tab: tab.0.clone() };
    assert_eq!(leases, [taken(&env.tab), handed, taken(&other)]);
    let back = frame(&mut first_watch).await;
    assert_eq!(
        back.format,
        FrameFormat::Png,
        "the first watch is at watch rate"
    );
    assert_eq!(frame(&mut second_watch).await.format, FrameFormat::Jpeg);
    until(&env, |log| log.iter().any(|l| l == "frames_end t1")).await;
    let starts = env.lines("frames_start").len();
    let ends = env.lines("frames_end").len();
    assert_eq!((starts, ends), (2, 1), "{:?}", env.log());
    assert_eq!(
        env.lines("frames_start")[1],
        format!("frames_start {}", other.0)
    );

    // The first connection holds nothing any more.
    env.agent()
        .await
        .navigate(&env.tab, "http://fixture.test/c")
        .await
        .unwrap();
    assert_eq!(
        code(
            env.agent()
                .await
                .navigate(&other, "http://fixture.test/c")
                .await
        ),
        Some(ErrorCode::UnderHumanControl)
    );
}

#[tokio::test]
async fn another_connection_driving_the_same_tab_is_refused_and_the_first_keeps_it() {
    let env = start().await;
    let mut events = env.events().await;
    let (mut first, mut second) = (env.owner().await, env.owner().await);
    first
        .browser()
        .drive(&env.session, &env.tab, click(1.0, 2.0))
        .await
        .unwrap();
    lease_event(&mut events).await;

    let refused = second
        .browser()
        .drive(&env.session, &env.tab, click(3.0, 4.0))
        .await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    let refused = second.browser().drive_end(&env.session, &env.tab).await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    first
        .browser()
        .drive(&env.session, &env.tab, click(5.0, 6.0))
        .await
        .unwrap();
    assert_eq!(
        env.lines("drive_"),
        ["drive_click t1 1,2 1", "drive_click t1 5,6 1"]
    );
    let refused = env
        .agent()
        .await
        .navigate(&env.tab, "http://fixture.test/b")
        .await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    // Nothing was handed back meanwhile.
    drop(first);
    let back = Event::HandedBack {
        tab: env.tab.0.clone(),
        disconnected: true,
    };
    assert_eq!(lease_event(&mut events).await, back);
}

#[tokio::test]
async fn disconnecting_the_driver_releases_control() {
    let env = start().await;
    let mut events = env.events().await;
    let mut watch = env.watch(&env.tab).await;
    frame(&mut watch).await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(
            &env.session,
            &env.tab,
            DriveInput::Key {
                key: "Enter".into(),
            },
        )
        .await
        .unwrap();
    lease_event(&mut events).await;
    assert_eq!(frame(&mut watch).await.format, FrameFormat::Jpeg);

    drop(driver);
    let back = Event::HandedBack {
        tab: env.tab.0.clone(),
        disconnected: true,
    };
    assert_eq!(lease_event(&mut events).await, back);
    assert_eq!(frame(&mut watch).await.format, FrameFormat::Png);
    env.agent()
        .await
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();
    until(&env, |log| log.iter().any(|l| l == "frames_end t1")).await;
    assert_eq!(env.lines("drive_"), ["drive_key t1 Enter"]);
}

#[tokio::test]
async fn watching_a_page_that_stays_the_same_takes_no_screenshots_until_it_changes() {
    let env = start().await;
    let mut watch = env.watch(&env.tab).await;
    frame(&mut watch).await;
    let shots = || env.lines("screenshot t1").len();
    // The watch settles once a tick finds nothing new.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let settled = shots();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(shots(), settled, "five ticks of a still page");
    // It looks for itself from time to time.
    until(&env, |_| shots() > settled).await;

    let before = shots();
    let url = "http://fixture.test/b";
    env.agent().await.navigate(&env.tab, url).await.unwrap();
    assert_eq!(frame(&mut watch).await.url.as_deref(), Some(url));
    assert!(shots() > before);
}

/// #1059: the engine has no picture of a page between documents.
#[tokio::test]
async fn a_watch_waits_for_the_first_picture_until_its_client_leaves() {
    let env = start().await;
    let nothing = Some("http://fixture.test/nopicture");
    let tab = env.agent().await.open_tab(nothing).await.unwrap();
    let tries = || env.lines("screenshot t2").len();

    // One that leaves while it waits.
    tokio::select! {
        _ = env.watch(&tab) => panic!("there is no picture"),
        () = until(&env, |_| tries() > 1) => {}
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let left = tries();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(tries(), left, "nobody waits any more");

    let url = "http://fixture.test/b";
    let (mut watch, ()) = tokio::join!(env.watch(&tab), async {
        until(&env, |_| tries() > left).await;
        env.agent().await.navigate(&tab, url).await.unwrap();
    });
    assert_eq!(frame(&mut watch).await.url.as_deref(), Some(url));
}

/// #1084: the engine waits for a page that takes long to come, and has no
/// picture of it at first.
#[tokio::test]
async fn each_page_has_its_own_time_to_give_a_watch_its_first_picture() {
    let env = start().await;
    let nothing = Some("http://fixture.test/nopicture");
    let slow = env.agent().await.open_tab(nothing).await.unwrap();
    let broken = env.agent().await.open_tab(nothing).await.unwrap();
    let started = tokio::time::Instant::now();
    let (mut watch, ended, ()) = tokio::join!(
        env.watch(&slow),
        async {
            let watch = Watch::open(env.owner().await, &env.session, &broken).await;
            (watch.err().expect("no picture"), started.elapsed())
        },
        async {
            for (at, url) in [
                (3, "http://fixture.test/nopicture2"),
                (7, "http://fixture.test/b"),
            ] {
                tokio::time::sleep_until(started + Duration::from_secs(at)).await;
                env.agent().await.navigate(&slow, url).await.unwrap();
            }
        }
    );
    let url = frame(&mut watch).await.url;
    assert_eq!(url.as_deref(), Some("http://fixture.test/b"));
    let (error, after) = ended;
    assert_eq!(error.code(), Some(ErrorCode::Engine));
    assert!(error.to_string().contains("no picture yet"), "{error}");
    assert!(after < Duration::from_secs(7), "{after:?}");
}

#[tokio::test]
async fn bad_input_and_agents_are_refused_before_any_takeover() {
    let env = start().await;
    let mut driver = env.owner().await;
    for input in [
        DriveInput::Key {
            key: "Escape".into(),
        },
        DriveInput::Click {
            x: 1.0,
            y: 1.0,
            count: 3,
            extend: false,
        },
        DriveInput::Text {
            text: String::new(),
        },
    ] {
        let refused = driver.browser().drive(&env.session, &env.tab, input).await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    }
    let refused = driver
        .browser()
        .drive("w999", &env.tab, click(1.0, 1.0))
        .await;
    assert_eq!(code(refused), Some(ErrorCode::UnknownSession));
    let refused = env
        .agent()
        .await
        .browser()
        .drive(&env.session, &env.tab, click(1.0, 1.0))
        .await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));

    // Nothing was taken: the agent still acts.
    env.agent()
        .await
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();
    assert!(env.lines("drive_").is_empty());
}

// #408: the person's history buttons.
#[tokio::test]
async fn a_history_button_takes_the_tab_only_when_there_is_history_that_way() {
    let env = start().await;
    let (mut agent, mut driver) = (env.agent().await, env.owner().await);
    for button in [DriveInput::Back, DriveInput::Forward] {
        let refused = driver.browser().drive(&env.session, &env.tab, button).await;
        assert_eq!(code(refused), Some(ErrorCode::NavigationFailed));
    }
    // The agent still has the tab, and now there is a page to go back to.
    agent
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();
    assert!(env.lines("drive_").is_empty());

    driver
        .browser()
        .drive(&env.session, &env.tab, DriveInput::Back)
        .await
        .unwrap();
    assert_eq!(env.lines("drive_"), [format!("drive_back {}", env.tab.0)]);
    let refused = agent.navigate(&env.tab, "http://fixture.test/c").await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
}

// #455: the person's address bar.
#[tokio::test]
async fn an_address_takes_the_tab_unless_it_is_no_web_page() {
    let env = start().await;
    let (mut agent, mut driver) = (env.agent().await, env.owner().await);
    let open = |url: &str| DriveInput::Navigate { url: url.into() };
    let refused = driver
        .browser()
        .drive(&env.session, &env.tab, open("file:///etc/passwd"))
        .await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    // Nor does a stop take a tab.
    let refused = driver
        .browser()
        .drive(&env.session, &env.tab, DriveInput::Stop)
        .await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    agent
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();
    assert!(env.lines("drive_").is_empty());

    for input in [
        open("http://fixture.test/c"),
        DriveInput::Stop,
        DriveInput::Reload,
    ] {
        driver
            .browser()
            .drive(&env.session, &env.tab, input)
            .await
            .unwrap();
    }
    let tab = &env.tab.0;
    assert_eq!(
        env.lines("drive_"),
        [
            format!("drive_navigate {tab} http://fixture.test/c"),
            format!("drive_stop {tab}"),
            format!("drive_reload {tab}")
        ]
    );
    let refused = agent.navigate(&env.tab, "http://fixture.test/d").await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));

    // While the server has not answered, the watched state says so.
    for (input, opening) in [
        (open("http://fixture.test/never"), true),
        (DriveInput::Stop, false),
    ] {
        driver
            .browser()
            .drive(&env.session, &env.tab, input)
            .await
            .unwrap();
        let state = driver
            .browser()
            .watched_dialog(&env.session, &env.tab)
            .await
            .unwrap();
        assert_eq!(state.opening, opening);
        // The page loads while another is on its way.
        assert_eq!(state.loading, opening);
    }

    // A reload takes the tab as well.
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    driver
        .browser()
        .drive(&env.session, &env.tab, DriveInput::Reload)
        .await
        .unwrap();
    let refused = agent.navigate(&env.tab, "http://fixture.test/d").await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
}

// #1092: an app sends one of its person's tabs on while they drive another.
#[tokio::test]
async fn a_host_starts_a_load_in_a_tab_that_nobody_drives() {
    let env = start().await;
    let (mut agent, mut driver) = (env.agent().await, env.owner().await);
    let mut host = Client::connect(&env.socket, &env.host).await.unwrap();
    let shown = agent.open_tab(None).await.unwrap();
    let go = "http://fixture.test/never";
    let drive = async |driver: &mut Client, tab: &Tab| {
        let input = DriveInput::Reload;
        let driven = driver.browser().drive(&env.session, tab, input).await;
        driven.unwrap();
    };

    drive(&mut driver, &shown).await;
    host.browser().start_load(&env.tab, go).await.unwrap();
    let sent = [format!("drive_navigate {} {go}", env.tab.0)];
    assert_eq!(env.lines("drive_navigate"), sent);
    let watched = driver.browser().watched_dialog(&env.session, &shown).await;
    assert!(watched.unwrap().driving, "the person keeps the other tab");
    agent
        .navigate(&env.tab, "http://fixture.test/b")
        .await
        .unwrap();

    let refused = agent.browser().start_load(&env.tab, go).await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));
    let refused = host
        .browser()
        .start_load(&env.tab, "file:///etc/passwd")
        .await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    drive(&mut driver, &env.tab).await;
    let refused = host.browser().start_load(&env.tab, go).await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    assert_eq!(env.lines("drive_navigate"), sent, "a refusal sends nothing");
}

// #14: typing, shortcuts and the clipboard in a driven tab.

#[tokio::test]
async fn compositions_shortcuts_and_the_clipboard_reach_the_engine() {
    let env = start().await;
    let mut driver = env.owner().await;
    for input in [
        click(10.0, 20.0),
        DriveInput::Compose {
            text: "^".into(),
            selection: None,
        },
        DriveInput::Text { text: "^ä".into() },
        DriveInput::Compose {
            text: "日本語".into(),
            selection: Some([1, 3]),
        },
        DriveInput::Text {
            text: "日本語".into(),
        },
        DriveInput::Key {
            key: "Mod+Shift+Z".into(),
        },
        DriveInput::Paste {
            text: "pasted".into(),
        },
    ] {
        driver
            .browser()
            .drive(&env.session, &env.tab, input)
            .await
            .unwrap();
    }
    let copied = driver
        .browser()
        .drive_copy(&env.session, &env.tab, true)
        .await;
    assert_eq!(copied.unwrap(), "fake selection");
    assert_eq!(
        env.lines("drive_"),
        [
            "drive_click t1 10,20 1",
            "drive_compose t1 ^",
            "drive_text t1 ^ä",
            "drive_compose t1 日本語 1..3",
            "drive_text t1 日本語",
            "drive_key t1 KeyZ",
            "drive_paste t1 pasted",
            "drive_copy t1 true",
        ]
    );
}

#[tokio::test]
async fn handing_back_cancels_a_composition_the_person_left_open() {
    let env = start().await;
    let mut driver = env.owner().await;
    for input in [
        click(10.0, 20.0),
        DriveInput::Compose {
            text: "^".into(),
            selection: None,
        },
    ] {
        driver
            .browser()
            .drive(&env.session, &env.tab, input)
            .await
            .unwrap();
    }
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    // A committed composition needs no cancel; a disconnect cancels an
    // open one as Hand back does.
    for input in [
        click(10.0, 20.0),
        DriveInput::Compose {
            text: "´".into(),
            selection: None,
        },
        DriveInput::Text { text: "é".into() },
        DriveInput::Compose {
            text: "^".into(),
            selection: None,
        },
    ] {
        driver
            .browser()
            .drive(&env.session, &env.tab, input)
            .await
            .unwrap();
    }
    drop(driver);
    let cancels = |log: &[String]| log.iter().filter(|l| *l == "drive_compose t1 ").count();
    until(&env, |log| cancels(log) == 2).await;
    assert_eq!(
        env.lines("drive_"),
        [
            "drive_click t1 10,20 1",
            "drive_compose t1 ^",
            "drive_compose t1 ",
            "drive_click t1 10,20 1",
            "drive_compose t1 ´",
            "drive_text t1 é",
            "drive_compose t1 ^",
            "drive_compose t1 ",
        ]
    );
}

/// #1180: the composition can be in the page although its answer is late.
#[tokio::test]
async fn a_hand_back_cancels_a_composition_that_timed_out() {
    let env = start().await;
    let mut agent = env.agent().await;
    let tab = agent
        .open_tab(Some("http://fixture.test/answers-late"))
        .await
        .unwrap();
    let mut driver = env.owner().await;
    let compose = DriveInput::Compose {
        text: "^".into(),
        selection: None,
    };
    let late = driver.browser().drive(&env.session, &tab, compose).await;
    assert_eq!(code(late), Some(ErrorCode::Timeout));
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    assert_eq!(
        env.lines("drive_"),
        ["drive_compose t2 ^", "drive_compose t2 "]
    );
}

/// #1180: a cancel that failed twice is not sent again once the person
/// composes: it would end the new composition.
#[tokio::test]
async fn a_failed_cancel_does_not_end_the_next_composition() {
    let env = start().await;
    let mut agent = env.agent().await;
    let tab = agent
        .open_tab(Some("http://fixture.test/refuse-twice"))
        .await
        .unwrap();
    let mut driver = env.owner().await;
    let compose = |text: &str| DriveInput::Compose {
        text: text.into(),
        selection: None,
    };
    let sent = driver
        .browser()
        .drive(&env.session, &tab, compose("^"))
        .await;
    sent.unwrap();
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    for text in ["n", "ni"] {
        let sent = driver
            .browser()
            .drive(&env.session, &tab, compose(text))
            .await;
        sent.unwrap();
    }
    assert_eq!(
        env.lines("drive_"),
        [
            "drive_compose t2 ^",
            "drive_compose t2 n",
            "drive_compose t2 ni"
        ]
    );
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    until(&env, |log| log.iter().any(|l| l == "drive_compose t2 ")).await;
}

#[tokio::test]
async fn a_clipboard_chord_or_a_bare_letter_is_refused_as_a_drive_key() {
    let env = start().await;
    let mut driver = env.owner().await;
    for key in ["Mod+V", "Mod+C", "A", "Ctrl+A"] {
        let input = DriveInput::Key { key: key.into() };
        let refused = driver.browser().drive(&env.session, &env.tab, input).await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest), "{key}");
    }
    let refused = env
        .agent()
        .await
        .browser()
        .drive_copy(&env.session, &env.tab, false)
        .await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden), "owner only");
    assert!(env.lines("drive_").is_empty());
}

// #15: a press, moves and a release as one gesture, hover cursors, and
// frames at the watching display's density.

fn down(x: f64, y: f64) -> DriveInput {
    DriveInput::Down { x, y, count: 1 }
}

fn pressed_move(x: f64, y: f64) -> DriveInput {
    DriveInput::Move {
        x,
        y,
        pressed: true,
    }
}

#[tokio::test]
async fn right_click_reaches_only_the_driver_and_leaves_no_button_to_release() {
    let env = start().await;
    let (session, tab) = (&env.session, &env.tab);
    let (mut driver, mut other, mut agent) =
        (env.owner().await, env.owner().await, env.agent().await);
    let click = DriveInput::RightClick { x: 30.0, y: 40.0 };
    assert_eq!(
        code(agent.browser().drive(session, tab, click.clone()).await),
        Some(ErrorCode::Forbidden)
    );
    driver
        .browser()
        .drive(session, tab, down(10.0, 20.0))
        .await
        .unwrap();
    assert_eq!(
        code(other.browser().drive(session, tab, click.clone()).await),
        Some(ErrorCode::UnderHumanControl)
    );
    driver
        .browser()
        .drive(session, tab, click.clone())
        .await
        .unwrap();
    driver
        .browser()
        .drive(session, tab, pressed_move(20.0, 30.0))
        .await
        .unwrap();
    assert!(env.lines("drive_right_click").is_empty());
    driver.browser().drive_end(session, tab).await.unwrap();
    assert_eq!(env.lines("drive_up"), ["drive_up t1 -1,-1 0"]);

    driver.browser().drive(session, tab, click).await.unwrap();
    driver.browser().drive_end(session, tab).await.unwrap();
    assert_eq!(
        env.lines("drive_right_click"),
        ["drive_right_click t1 30,40"]
    );
    assert_eq!(env.lines("drive_up"), ["drive_up t1 -1,-1 0"]);
    agent
        .navigate(tab, "http://fixture.test/after")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_press_in_a_tab_that_closed_itself_does_not_block_the_next_tabs_right_click() {
    let env = start().await;
    let mut agent = env.agent().await;
    let closing = agent
        .open_tab(Some("http://fixture.test/closes-itself"))
        .await
        .unwrap();
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &closing, down(10.0, 20.0))
        .await
        .unwrap();
    let gone = driver
        .browser()
        .watched_dialog(&env.session, &closing)
        .await;
    assert_eq!(code(gone), Some(ErrorCode::UnknownTab));
    driver
        .browser()
        .drive_end(&env.session, &closing)
        .await
        .ok();
    drop(driver);

    let click = DriveInput::RightClick { x: 30.0, y: 40.0 };
    env.owner()
        .await
        .browser()
        .drive(&env.session, &env.tab, click)
        .await
        .unwrap();
    assert_eq!(env.lines("drive_right_click").len(), 1, "{:?}", env.log());
}

#[tokio::test]
async fn a_press_moves_and_release_reach_the_engine_in_order_and_a_hover_answers_a_cursor() {
    let env = start().await;
    let (mut driver, mut events) = (env.owner().await, env.events().await);
    // The press takes the tab, as a click does, and lands once.
    driver
        .browser()
        .drive(&env.session, &env.tab, down(10.0, 20.0))
        .await
        .unwrap();
    let taken = Event::TakenOver {
        tab: env.tab.0.clone(),
    };
    assert_eq!(lease_event(&mut events).await, taken);
    driver
        .browser()
        .drive(&env.session, &env.tab, pressed_move(30.0, 40.0))
        .await
        .unwrap();
    let up = DriveInput::Up {
        x: 50.0,
        y: 60.0,
        count: 1,
    };
    driver
        .browser()
        .drive(&env.session, &env.tab, up)
        .await
        .unwrap();
    let cursor = driver
        .browser()
        .drive_hover(&env.session, &env.tab, [5.0, 6.0])
        .await
        .unwrap();
    assert_eq!(cursor, "pointer");
    assert_eq!(
        env.lines("drive_"),
        [
            "drive_down t1 10,20 1",
            "drive_move t1 30,40 true",
            "drive_up t1 50,60 1",
            "drive_move t1 5,6 false",
        ]
    );
    let bad = DriveInput::Down {
        x: 1.0,
        y: 1.0,
        count: 3,
    };
    let refused = driver.browser().drive(&env.session, &env.tab, bad).await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
}

#[tokio::test]
async fn handing_back_or_disconnecting_releases_a_button_the_person_left_down() {
    let env = start().await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &env.tab, down(10.0, 20.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(&env.session, &env.tab, pressed_move(30.0, 40.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    // Moved out of the viewport, then released: the page sees neither a
    // click on what was pressed nor a drop where the pointer last was.
    assert_eq!(env.lines("drive_up"), ["drive_up t1 -1,-1 0"]);
    assert_eq!(
        env.lines("drive_move")[1],
        "drive_move t1 -1,-1 true",
        "{:?}",
        env.log()
    );
    // A release the person sent leaves nothing to undo.
    let up = DriveInput::Up {
        x: 1.0,
        y: 2.0,
        count: 1,
    };
    driver
        .browser()
        .drive(&env.session, &env.tab, down(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(&env.session, &env.tab, up)
        .await
        .unwrap();
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    assert_eq!(env.lines("drive_up").len(), 2, "{:?}", env.log());

    // The connection closing mid-drag releases it too.
    driver
        .browser()
        .drive(&env.session, &env.tab, down(7.0, 8.0))
        .await
        .unwrap();
    drop(driver);
    until(&env, |log| {
        log.iter().filter(|l| *l == "drive_up t1 -1,-1 0").count() == 2
    })
    .await;
}

#[tokio::test]
async fn a_display_scale_reaches_the_engine_and_hand_back_restores_the_tabs_own() {
    let env = start().await;
    let mut driver = env.owner().await;
    // A density continues a drive: it never takes the tab, so it is the
    // press that comes first, and the density after it.
    let scale = DriveInput::Scale { scale: 2.0 };
    let early = driver
        .browser()
        .drive(&env.session, &env.tab, scale.clone())
        .await;
    assert_eq!(code(early), Some(ErrorCode::BadRequest));
    assert!(env.lines("drive_").is_empty(), "{:?}", env.log());
    driver
        .browser()
        .drive(&env.session, &env.tab, down(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(&env.session, &env.tab, scale)
        .await
        .unwrap();
    for bad in [0.5, 5.0] {
        let refused = driver
            .browser()
            .drive(&env.session, &env.tab, DriveInput::Scale { scale: bad })
            .await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest), "{bad}");
    }
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    assert_eq!(
        env.lines("drive_"),
        [
            "drive_down t1 1,2 1",
            "drive_scale t1 2",
            "drive_move t1 -1,-1 true",
            "drive_up t1 -1,-1 0",
            "drive_scale t1 1",
        ]
    );
    // At 1 there is nothing to restore.
    driver
        .browser()
        .drive(&env.session, &env.tab, click(1.0, 2.0))
        .await
        .unwrap();
    let one = DriveInput::Scale { scale: 1.0 };
    driver
        .browser()
        .drive(&env.session, &env.tab, one)
        .await
        .unwrap();
    driver
        .browser()
        .drive_end(&env.session, &env.tab)
        .await
        .unwrap();
    assert_eq!(env.lines("drive_scale").len(), 3, "{:?}", env.log());

    // The connection closing restores it too.
    driver
        .browser()
        .drive(&env.session, &env.tab, click(1.0, 2.0))
        .await
        .unwrap();
    let scale = DriveInput::Scale { scale: 2.0 };
    driver
        .browser()
        .drive(&env.session, &env.tab, scale)
        .await
        .unwrap();
    drop(driver);
    until(&env, |log| {
        log.iter().filter(|l| *l == "drive_scale t1 1").count() == 3
    })
    .await;
}

/// A second tab of the session, for tests with two drivers.
async fn second_tab(env: &Env) -> Tab {
    env.agent()
        .await
        .open_tab(Some("http://fixture.test/b"))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_driver_that_lost_the_tab_cannot_take_it_back_with_a_late_input() {
    let env = start().await;
    let other = second_tab(&env).await;
    let (mut first, mut second) = (env.owner().await, env.owner().await);
    first
        .browser()
        .drive(&env.session, &env.tab, down(1.0, 2.0))
        .await
        .unwrap();
    // The second driver takes the machine's drive: the first is handed back.
    second
        .browser()
        .drive(&env.session, &other, click(3.0, 4.0))
        .await
        .unwrap();
    let before = env.lines("drive_").len();

    // The first driver's queued continuations arrive late.
    let late = [
        pressed_move(5.0, 6.0),
        DriveInput::Move {
            x: 5.0,
            y: 6.0,
            pressed: false,
        },
        DriveInput::Up {
            x: 5.0,
            y: 6.0,
            count: 1,
        },
        DriveInput::Wheel {
            x: 5.0,
            y: 6.0,
            delta_x: 0.0,
            delta_y: 9.0,
        },
        DriveInput::Scale { scale: 2.0 },
    ];
    for input in late {
        let refused = first.browser().drive(&env.session, &env.tab, input).await;
        assert!(refused.is_err(), "a late input was accepted");
    }
    assert_eq!(env.lines("drive_").len(), before, "{:?}", env.log());
    // The second driver still has its tab and the first's is nobody's.
    let mut agent = env.agent().await;
    let refused = agent.navigate(&other, "http://fixture.test/c").await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    agent
        .navigate(&env.tab, "http://fixture.test/c")
        .await
        .unwrap();
    second
        .browser()
        .drive(&env.session, &other, click(3.0, 4.0))
        .await
        .unwrap();
}

/// A tab that refuses the first release it is sent, as a page behind a
/// dialog does.
async fn refusing_tab(env: &Env) -> Tab {
    env.agent()
        .await
        .open_tab(Some("http://fixture.test/refuse-once"))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_cleanup_the_page_refuses_is_done_before_the_agent_gets_its_next_input() {
    let env = start().await;
    let tab = refusing_tab(&env).await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &tab, down(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(&env.session, &tab, DriveInput::Scale { scale: 2.0 })
        .await
        .unwrap();
    // The hand back ends the lease, but the button and the density are
    // still the person's: nothing reached the engine yet.
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    let id = &tab.0;
    assert_eq!(env.lines("drive_up"), Vec::<String>::new());
    assert_eq!(env.lines("drive_scale"), [format!("drive_scale {id} 2")]);

    // The agent's next input finds the page closed first.
    let mut agent = env.agent().await;
    agent
        .navigate(&tab, "http://fixture.test/refuse-once/next")
        .await
        .unwrap();
    let log = env.log();
    let at = |line: &str| log.iter().position(|l| l == line).expect(line);
    let (up, restore) = (
        format!("drive_up {id} -1,-1 0"),
        format!("drive_scale {id} 1"),
    );
    assert!(at(&up) < at(&restore), "{log:?}");
}

#[tokio::test]
async fn a_disconnect_does_not_drop_a_cleanup_the_page_refused() {
    let env = start().await;
    let tab = refusing_tab(&env).await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &tab, down(1.0, 2.0))
        .await
        .unwrap();
    drop(driver);
    // The release was refused once; it is still owed.
    let mut agent = env.agent().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match agent
            .navigate(&tab, "http://fixture.test/refuse-once/next")
            .await
        {
            Ok(()) => break,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("never handed back: {e}"),
        }
    }
    assert_eq!(
        env.lines("drive_up"),
        [format!("drive_up {} -1,-1 0", tab.0)],
        "{:?}",
        env.log()
    );
}

/// A person's press in a tab that refuses its release twice, handed back: the
/// release is still owed, and the next try at it fails too.
async fn owing_tab(env: &Env) -> Tab {
    let tab = env
        .agent()
        .await
        .open_tab(Some("http://fixture.test/refuse-twice"))
        .await
        .unwrap();
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &tab, down(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    tab
}

/// Sent anyway, the press would lose its button to the owed release, which
/// goes out before the drag's next move.
#[tokio::test]
async fn a_press_is_refused_while_an_earlier_release_is_still_owed() {
    let env = start().await;
    let tab = owing_tab(&env).await;
    let mut driver = env.owner().await;
    let refused = driver
        .browser()
        .drive(&env.session, &tab, down(3.0, 4.0))
        .await;
    assert_eq!(code(refused), Some(ErrorCode::Engine), "{:?}", env.log());

    // The page takes the owed release now, so the next drag stays whole.
    driver
        .browser()
        .drive(&env.session, &tab, down(5.0, 6.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive(&env.session, &tab, pressed_move(7.0, 8.0))
        .await
        .unwrap();
    let id = &tab.0;
    let log = env.lines("drive_");
    assert_eq!(
        log[log.len() - 3..],
        [
            format!("drive_up {id} -1,-1 0"),
            format!("drive_down {id} 5,6 1"),
            format!("drive_move {id} 7,8 true"),
        ],
        "{log:?}"
    );
    assert!(!log.contains(&format!("drive_down {id} 3,4 1")), "{log:?}");
}

#[tokio::test]
async fn an_agents_press_is_refused_while_a_persons_release_is_still_owed() {
    let env = start().await;
    let tab = owing_tab(&env).await;
    let mut agent = env.agent().await;
    let press = Gesture::Down { x: 3.0, y: 4.0 };
    let refused = agent
        .pointer(&tab, "e1", press, Origin::default(), Unit::default())
        .await;
    assert_eq!(code(refused), Some(ErrorCode::Engine), "{:?}", env.log());
    // Leaving the page is not a press: the agent is never stuck on it.
    agent
        .navigate(&tab, "http://fixture.test/next")
        .await
        .unwrap();
}

#[tokio::test]
async fn input_from_two_connections_waits_for_the_whole_cleanup_of_a_stranded_tab() {
    let env = start().await;
    let tab = refusing_tab(&env).await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &tab, down(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();

    // Two agents act at once; the cleanup (a move out, a slow release)
    // is owed first, and neither gets between its parts.
    let (mut one, mut two) = (env.agent().await, env.agent().await);
    let (a, b) = tokio::join!(one.key_down(&tab, "a"), two.key_down(&tab, "b"));
    let _ = (a, b);
    let log = env.log();
    let at = |line: &str| log.iter().position(|l| l == line).expect(line);
    let id = &tab.0;
    let (away, up) = (
        at(&format!("drive_move {id} -1,-1 true")),
        at(&format!("drive_up {id} -1,-1 0")),
    );
    let keys: Vec<usize> = (0..log.len())
        .filter(|i| log[*i].starts_with(&format!("key_down {id}")))
        .collect();
    assert!(!keys.is_empty(), "{log:?}");
    assert!(
        keys.iter().all(|key| *key > up) && away < up,
        "input got between the cleanup's move and its release: {log:?}"
    );
}

#[tokio::test]
async fn a_workflow_waits_for_the_cleanup_a_hand_back_could_not_finish() {
    use clast_browser_sdk::Step;
    let env = start().await;
    let tab = refusing_tab(&env).await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &tab, down(1.0, 2.0))
        .await
        .unwrap();
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    assert!(env.lines("drive_up").is_empty(), "{:?}", env.log());

    // The agent's workflow is the first thing to reach the page again.
    let steps = [Step::Navigate {
        url: "http://fixture.test/refuse-once/next".into(),
    }];
    env.agent()
        .await
        .automation()
        .workflow(&tab, steps)
        .await
        .unwrap();
    assert_eq!(
        env.lines("drive_up"),
        [format!("drive_up {} -1,-1 0", tab.0)],
        "{:?}",
        env.log()
    );
}

// #15: popups. A press on a `<select>` answers its menu, and the person's
// pick continues the drive.

/// A tab whose presses answer the fake engine's menu.
async fn select_tab(env: &Env) -> Tab {
    env.agent()
        .await
        .open_tab(Some("http://fixture.test/select"))
        .await
        .unwrap()
}

/// The menu a press with popups answers on a [`select_tab`].
async fn menu(env: &Env, driver: &mut Client, tab: &Tab) -> (u64, Popup) {
    let popup = driver
        .browser()
        .drive_popups(&env.session, tab, down(15.0, 25.0))
        .await;
    let popup = popup
        .unwrap()
        .expect("a press on the select answers its menu");
    (popup.id(), popup)
}

#[tokio::test]
async fn a_press_on_a_select_answers_its_menu_and_the_driver_chooses_from_it() {
    let env = start().await;
    let tab = select_tab(&env).await;
    let mut driver = env.owner().await;
    let (popup, menu_shown) = menu(&env, &mut driver, &tab).await;
    let Popup::Select {
        bounds,
        options,
        selected,
        ..
    } = menu_shown
    else {
        panic!("a select's menu: {menu_shown:?}");
    };
    assert_eq!((bounds.x, bounds.y, bounds.width), (10.0, 20.0, 200.0));
    assert_eq!(selected, Some(0));
    let labels: Vec<_> = options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["One", "Two"]);
    assert_eq!((options[1].index, options[1].value.as_str()), (1, "two"));
    assert_eq!(options[1].group.as_deref(), Some("More"));

    let choose = |popup, index| DriveInput::Choose { popup, index };
    let chose = driver
        .browser()
        .drive_popups(&env.session, &tab, choose(popup, 1));
    assert_eq!(chose.await.unwrap(), None);
    let color = DriveInput::Color {
        popup,
        value: "#ABCDEF".into(),
    };
    driver
        .browser()
        .drive(&env.session, &tab, color)
        .await
        .unwrap();
    let id = &tab.0;
    assert_eq!(
        env.lines("drive_"),
        [
            format!("drive_down {id} 15,25 1"),
            format!("drive_choose {id} {popup} 1"),
            format!("drive_color {id} {popup} #abcdef"),
        ]
    );
    // An option the page cannot choose leaves the person driving.
    let refused = driver
        .browser()
        .drive(&env.session, &tab, choose(popup, 7))
        .await;
    assert_eq!(code(refused), Some(ErrorCode::NotInteractable));
    let refused = env
        .agent()
        .await
        .navigate(&tab, "http://fixture.test/b")
        .await;
    assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    let bad = DriveInput::Color {
        popup,
        value: "blue".into(),
    };
    let refused = driver.browser().drive(&env.session, &tab, bad).await;
    assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    // A pick for a menu a later press replaced reaches nothing.
    let (later, _) = menu(&env, &mut driver, &tab).await;
    assert_ne!(later, popup);
    let late = driver
        .browser()
        .drive(&env.session, &tab, choose(popup, 0))
        .await;
    assert_eq!(code(late), Some(ErrorCode::NotInteractable));
    driver
        .browser()
        .drive(&env.session, &tab, choose(later, 0))
        .await
        .unwrap();
    assert_eq!(
        env.lines("drive_choose"),
        [
            format!("drive_choose {id} {popup} 1"),
            format!("drive_choose {id} {later} 0"),
        ]
    );
}

/// A client opts in to popups (#15): without, as an older shell, a press
/// on a select answers no popup, which that shell could not read.
#[tokio::test]
async fn a_press_answers_a_popup_only_to_a_client_that_shows_them() {
    let env = start().await;
    let tab = select_tab(&env).await;
    let mut driver = env.owner().await;
    driver
        .browser()
        .drive(&env.session, &tab, down(15.0, 25.0))
        .await
        .unwrap();
    // Nothing is open to pick from.
    let pick = DriveInput::Choose { popup: 1, index: 0 };
    let refused = driver.browser().drive(&env.session, &tab, pick).await;
    assert_eq!(code(refused), Some(ErrorCode::NotInteractable));
    let (popup, _) = menu(&env, &mut driver, &tab).await;
    let pick = DriveInput::Choose { popup, index: 0 };
    driver
        .browser()
        .drive(&env.session, &tab, pick)
        .await
        .unwrap();
}

#[tokio::test]
async fn only_the_driver_chooses_and_a_choice_never_takes_the_tab() {
    let env = start().await;
    let tab = select_tab(&env).await;
    let (mut driver, mut other) = (env.owner().await, env.owner().await);
    let picks = |popup| {
        [
            DriveInput::Choose { popup, index: 0 },
            DriveInput::Color {
                popup,
                value: "#000000".into(),
            },
        ]
    };
    // Nobody drives: a pick takes nothing.
    for pick in picks(1) {
        let refused = other.browser().drive(&env.session, &tab, pick).await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    }
    let (popup, _) = menu(&env, &mut driver, &tab).await;
    // Another owner connection, or an agent, cannot pick for the person.
    for pick in picks(popup) {
        let refused = other.browser().drive(&env.session, &tab, pick).await;
        assert_eq!(code(refused), Some(ErrorCode::UnderHumanControl));
    }
    let refused = env
        .agent()
        .await
        .browser()
        .drive(&env.session, &tab, picks(popup)[0].clone())
        .await;
    assert_eq!(code(refused), Some(ErrorCode::Forbidden));
    // After the hand back, a late pick does not take the tab again.
    driver
        .browser()
        .drive_end(&env.session, &tab)
        .await
        .unwrap();
    for pick in picks(popup) {
        let refused = driver.browser().drive(&env.session, &tab, pick).await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    }
    env.agent()
        .await
        .navigate(&tab, "http://fixture.test/b")
        .await
        .unwrap();
    let picked = |l: &String| l.starts_with("drive_choose") || l.starts_with("drive_color");
    assert!(!env.log().iter().any(picked), "{:?}", env.log());
}

/// The popup a driver left open is forgotten with the hand back, even when
/// the page refused its cleanup (stranded): a later driver's pick for it,
/// without a press of its own that opened one, reaches nothing.
#[tokio::test]
async fn a_later_driver_picks_from_no_popup_an_earlier_one_left() {
    for url in [
        "http://fixture.test/select",
        "http://fixture.test/select/refuse-once",
    ] {
        let env = start().await;
        let tab = env.agent().await.open_tab(Some(url)).await.unwrap();
        let mut earlier = env.owner().await;
        let (popup, _) = menu(&env, &mut earlier, &tab).await;
        earlier
            .browser()
            .drive_end(&env.session, &tab)
            .await
            .unwrap();
        drop(earlier);
        let mut later = env.owner().await;
        let key = DriveInput::Key { key: "Tab".into() };
        later
            .browser()
            .drive(&env.session, &tab, key)
            .await
            .unwrap();
        for pick in [
            DriveInput::Choose { popup, index: 0 },
            DriveInput::Color {
                popup,
                value: "#000000".into(),
            },
        ] {
            let refused = later.browser().drive(&env.session, &tab, pick).await;
            assert_eq!(code(refused), Some(ErrorCode::NotInteractable), "{url}");
        }
        let picked = |l: &String| l.starts_with("drive_choose") || l.starts_with("drive_color");
        assert!(!env.log().iter().any(picked), "{url}: {:?}", env.log());
        // The earlier drive's release, stranded or not, came first.
        assert_eq!(
            env.lines("drive_up"),
            [format!("drive_up {} -1,-1 0", tab.0)],
            "{url}: {:?}",
            env.log()
        );
    }
}

/// #1050: the engine gets the button and the keys of a press, and nothing of
/// them is left for the agent.
#[tokio::test]
async fn a_press_tells_the_engine_its_button_and_keys() {
    let env = start().await;
    let (session, tab) = (&env.session, &env.tab);
    let mut driver = env.owner().await;
    let browser = driver.browser();
    let state = browser.watched_dialog(session, tab).await.unwrap();
    assert!(state.middle_click);

    let held = Press {
        platform: true,
        shift: true,
        ..Press::default()
    };
    let middle = Press {
        middle: true,
        ..Press::default()
    };
    let down = |x| DriveInput::Down {
        x,
        y: 2.0,
        count: 1,
    };
    let up = DriveInput::Up {
        x: 1.0,
        y: 2.0,
        count: 1,
    };
    // The middle button clicks, and only that.
    let refused = driver
        .browser()
        .drive_press(session, tab, down(1.0), middle);
    assert_eq!(code(refused.await), Some(ErrorCode::BadRequest));
    assert!(env.lines("drive_").is_empty());

    for (input, press) in [
        (down(1.0), held),
        // Not while the left button is down.
        (click(5.0, 5.0), middle),
        (up, held),
        (click(3.0, 4.0), middle),
        (click(3.0, 4.0), Press::default()),
    ] {
        let sent = driver.browser().drive_press(session, tab, input, press);
        sent.await.unwrap();
    }
    driver.browser().drive_end(session, tab).await.unwrap();
    assert_eq!(
        env.lines("drive_"),
        [
            "drive_press t1 mod shift",
            "drive_down t1 1,2 1",
            "drive_press t1 mod shift",
            "drive_up t1 1,2 1",
            "drive_press t1 middle",
            "drive_click t1 3,4 1",
            "drive_click t1 3,4 1",
        ]
    );
}

/// #1073: only one character is typed with a key.
#[tokio::test]
async fn a_typed_character_reaches_the_engine_with_its_key() {
    let env = start().await;
    let (session, tab) = (&env.session, &env.tab);
    let mut driver = env.owner().await;
    let key = Press {
        key: true,
        shift: true,
        ..Press::default()
    };
    let text = |text: &str| DriveInput::Text { text: text.into() };
    for input in [text("ab"), text("\n"), click(1.0, 2.0)] {
        let refused = driver.browser().drive_press(session, tab, input, key).await;
        assert_eq!(code(refused), Some(ErrorCode::BadRequest));
    }
    assert!(env.lines("drive_").is_empty());

    let sent = driver.browser().drive_press(session, tab, text("Ä"), key);
    sent.await.unwrap();
    driver.browser().drive_end(session, tab).await.unwrap();
    assert_eq!(
        env.lines("drive_"),
        ["drive_press t1 shift key", "drive_text t1 Ä"]
    );
}
