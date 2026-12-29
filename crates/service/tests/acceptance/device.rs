//! #622: touch input and a mobile user agent on one tab, each on its own and
//! from a preset.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_sdk::{
    Capability, Client, DeviceEmulation, ErrorCode, Gesture, Origin, Tab, Touch, Unit, UserAgent,
    WorkspaceEngine, WorkspaceOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Service, fixture_dir, ref_of};

/// Path, `user-agent` and `sec-ch-ua-mobile` of each request.
type Requests = Arc<Mutex<Vec<[String; 3]>>>;

/// Tells the user agent that each kind of worker has.
const WORKERS: &str = "<title>Workers</title><p></p><script>
    const agents = {};
    const show = (kind) => (e) => {
        agents[kind] = e.data.includes('Mobile') ? 'mobile' : 'own';
        const { dedicated, shared, service } = agents;
        document.querySelector('p').textContent =
            `dedicated ${dedicated}, shared ${shared}, service ${service}`;
    };
    new Worker('/dedicated.js').onmessage = show('dedicated');
    new SharedWorker('/shared.js').port.onmessage = show('shared');
    navigator.serviceWorker.onmessage = show('service');
    navigator.serviceWorker.register('/service.js');
    navigator.serviceWorker.ready.then((ready) => ready.active.postMessage(''));
    </script>";

/// Serves `touch.html`, at `/outer` a page with it in a frame of another
/// site, and at `/workers` [`WORKERS`].
async fn serve() -> (String, Requests) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Requests::default();
    let log = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut request = [0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let header = |wanted: &str| {
                    let lines = request.lines().filter_map(|line| line.split_once(": "));
                    let mut found = lines.filter(|(name, _)| name.eq_ignore_ascii_case(wanted));
                    found.next().map(|(_, v)| v.to_owned()).unwrap_or_default()
                };
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                let script = path.ends_with(".js");
                let body = match path.as_str() {
                    "/workers" => WORKERS.to_owned(),
                    "/dedicated.js" => "postMessage(navigator.userAgent)".to_owned(),
                    "/shared.js" => {
                        "onconnect = (e) => e.ports[0].postMessage(navigator.userAgent)".to_owned()
                    }
                    "/service.js" => {
                        "onmessage = (e) => e.source.postMessage(navigator.userAgent)".to_owned()
                    }
                    "/outer" => format!(
                        "<title>Outer</title><iframe width=400 height=500 \
                         src='http://localhost:{port}/framed'></iframe>"
                    ),
                    _ => std::fs::read_to_string(fixture_dir().join("touch.html")).unwrap(),
                };
                let seen = [path, header("user-agent"), header("sec-ch-ua-mobile")];
                log.lock().unwrap().push(seen);
                let kind = if script { "javascript" } else { "html" };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/{kind}\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), requests)
}

fn asked(requests: &Requests, path: &str) -> [String; 2] {
    let requests = requests.lock().unwrap();
    let last = requests.iter().rev().find(|r| r[0] == path);
    let [_, agent, mobile] = last.unwrap_or_else(|| panic!("no {path} in {requests:?}"));
    [agent.clone(), mobile.clone()]
}

fn count(requests: &Requests, path: &str) -> usize {
    let requests = requests.lock().unwrap();
    requests.iter().filter(|r| r[0] == path).count()
}

/// The tab's snapshot once it holds every one of `parts`.
async fn shows(ws: &mut Client, tab: &Tab, parts: &[&str]) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = ws.snapshot(tab).await.unwrap().content.text;
        if parts.iter().all(|part| text.contains(part)) {
            return text;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no {parts:?} in:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn workspace(service: &Service) -> Client {
    let mut owner = Client::connect(&service.socket, &service.owner_token())
        .await
        .unwrap();
    let grant = owner
        .create_workspace_on(WorkspaceOptions::new(WorkspaceEngine::Chromium))
        .await
        .unwrap();
    Client::connect_negotiated(&service.socket, &grant.token)
        .await
        .unwrap()
}

const fn device(touch: Option<Touch>, user_agent: Option<UserAgent>) -> DeviceEmulation {
    DeviceEmulation { touch, user_agent }
}

#[tokio::test]
async fn a_phone_preset_taps_swipes_and_asks_as_a_phone_in_one_tab() {
    let service = Service::start().await;
    let (base, requests) = serve().await;
    let mut ws = workspace(&service).await;
    let offered = ws.workspace_capabilities().await.unwrap().capabilities;
    assert!(offered.contains(&Capability::EmulateDevice));
    let other = ws.open_tab(Some(&format!("{base}/other"))).await.unwrap();
    shows(&mut ws, &other, &["0 touch points", "touch events false"]).await;
    let [own_agent, _] = asked(&requests, "/other");
    assert!(!own_agent.contains("Mobile"), "{own_agent}");

    let tab = ws.open_tab(None).await.unwrap();
    let none = DeviceEmulation::default();
    ws.emulate_device(&tab, Some("phone"), none).await.unwrap();
    let version = own_agent.split("Chrome/").nth(1).unwrap();
    let major = version.split('.').next().unwrap();
    // The tab's first request has the device already. On Linux, Chromium
    // itself moves a mouse to (0, 0) in a tab's first page of a site, so the
    // page that must hear of no mouse is the second one.
    let mut page = String::new();
    for path in ["/first", "/phone"] {
        ws.navigate(&tab, &format!("{base}{path}")).await.unwrap();
        let [agent, mobile] = asked(&requests, path);
        assert!(
            agent.contains("Android") && agent.contains("Mobile Safari"),
            "{agent}"
        );
        assert!(agent.contains(&format!("Chrome/{major}.0.0.0 ")), "{agent}");
        assert_eq!(mobile, "?1");
        let agent = format!("page: {agent} (mobile hint), 5 touch points");
        let phone = [
            agent.as_str(),
            "touch events true, coarse pointer true",
            "393 wide",
        ];
        page = shows(&mut ws, &tab, &phone).await;
    }

    // A tap: the touch-only control hears it, and no mouse comes, not even
    // to hover.
    let only = ref_of(&page, "button \"Touch only\" [ref=");
    ws.click(&tab, &only).await.unwrap();
    let tapped = "events: pointerdown/touch touchstart pointerup/touch touchend click/touch.";
    let page = shows(&mut ws, &tab, &["taps 1", tapped]).await;
    let tap = Gesture::Click { x: 20.0, y: 20.0 };
    ws.pointer(&tab, &only, tap, Origin::Border, Unit::Px)
        .await
        .unwrap();
    shows(&mut ws, &tab, &["taps 2"]).await;

    // A swipe up by 150 px scrolls the list by about that, and it stays there.
    let row = ref_of(&page, "button \"Long row\" [ref=");
    let swipe = |from: f64, to: f64| Gesture::Drag {
        path: vec![[100.0, from], [100.0, to]],
    };
    ws.pointer(&tab, &row, swipe(180.0, 30.0), Origin::Border, Unit::Px)
        .await
        .unwrap();
    let list_at = |text: &str| -> i64 {
        let at = text.split("list at ").nth(1).unwrap();
        let digits: String = at.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().unwrap()
    };
    let page = shows(&mut ws, &tab, &["pointercancel/touch"]).await;
    let at = list_at(&page);
    // The finger moves a little before the list follows it.
    assert!((120..=165).contains(&at), "the list is at {at}:\n{page}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(ws.snapshot(&tab).await.unwrap().content.text, page);
    assert!(page.contains("taps 2"), "{page}");

    // A finger held across calls.
    let step = async |ws: &mut Client, gesture| {
        ws.pointer(&tab, &only, gesture, Origin::Border, Unit::Px)
            .await
    };
    step(&mut ws, Gesture::Down { x: 20.0, y: 20.0 })
        .await
        .unwrap();
    shows(&mut ws, &tab, &["taps 2", "pointerdown/touch touchstart."]).await;
    step(&mut ws, Gesture::Move { x: 90.0, y: 20.0 })
        .await
        .unwrap();
    let page = shows(&mut ws, &tab, &["taps 2", "touchmove"]).await;
    let held = page.rsplit("touchstart").next().unwrap();
    assert!(!held.contains("touchend"), "{page}");
    // It lifts where the call says, not where it was.
    step(&mut ws, Gesture::Up { x: 120.0, y: 20.0 })
        .await
        .unwrap();
    shows(&mut ws, &tab, &["taps 3"]).await;
    // A finger that scrolls takes the element along. A lift at a point that
    // is out of view by then is refused instead of scrolling back to it.
    let hold = async |ws: &mut Client, gesture| {
        let done = ws.pointer(&tab, &row, gesture, Origin::Border, Unit::Px);
        done.await.map(drop)
    };
    hold(&mut ws, Gesture::Down { x: 100.0, y: 330.0 })
        .await
        .unwrap();
    hold(&mut ws, Gesture::Move { x: 100.0, y: 230.0 })
        .await
        .unwrap();
    let scrolled = async |ws: &mut Client| loop {
        let page = shows(ws, &tab, &["list at"]).await;
        if list_at(&page) > at + 50 {
            break list_at(&page);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let within = Duration::from_secs(10);
    let now = tokio::time::timeout(within, scrolled(&mut ws))
        .await
        .unwrap();
    let out_of_view = Gesture::Up { x: 100.0, y: 10.0 };
    let refused = hold(&mut ws, out_of_view).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::OutsideBox), "{refused}");
    let page = shows(&mut ws, &tab, &["list at"]).await;
    assert!((list_at(&page) - now).abs() <= 60, "{now}: {page}");
    let y = now as f64 + 60.0;
    hold(&mut ws, Gesture::Up { x: 100.0, y }).await.unwrap();
    let before = shows(&mut ws, &tab, &["taps 3"]).await;
    // What only a mouse can do is refused, and the page gets nothing.
    for mouse in [
        Gesture::Hover { x: 20.0, y: 20.0 },
        Gesture::Move { x: 20.0, y: 20.0 },
    ] {
        let refused = step(&mut ws, mouse).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::Unsupported), "{refused}");
    }
    assert_eq!(ws.snapshot(&tab).await.unwrap().content.text, before);

    // The other tab kept its mouse and its user agent.
    let earlier = count(&requests, "/other");
    ws.reload(&other).await.unwrap();
    assert!(count(&requests, "/other") > earlier);
    assert_eq!(asked(&requests, "/other")[0], own_agent);
    let own = ["0 touch points", "touch events false", "800 wide"];
    let page = shows(&mut ws, &other, &own).await;
    let only = ref_of(&page, "button \"Touch only\" [ref=");
    ws.click(&other, &only).await.unwrap();
    // The hover before a mouse's click shows that the page tells of one.
    let clicked = "events: pointermove/mouse pointerdown/mouse pointerup/mouse click/mouse.";
    shows(&mut ws, &other, &["taps 0", clicked]).await;

    // Reset: the next request, page and click are the browser's own again.
    let reset = device(Some(Touch::Default), Some(UserAgent::Default));
    ws.emulate_device(&tab, None, reset).await.unwrap();
    ws.reload(&tab).await.unwrap();
    assert_eq!(asked(&requests, "/phone")[0], own_agent);
    let page = shows(
        &mut ws,
        &tab,
        &["0 touch points", "touch events false", "393 wide"],
    )
    .await;
    let only = ref_of(&page, "button \"Touch only\" [ref=");
    ws.click(&tab, &only).await.unwrap();
    shows(
        &mut ws,
        &tab,
        &["taps 0", "pointerdown/mouse", "click/mouse"],
    )
    .await;
}

#[tokio::test]
async fn touch_and_the_user_agent_change_alone_and_reach_a_cross_site_frame() {
    let service = Service::start().await;
    let (base, requests) = serve().await;
    let mut ws = workspace(&service).await;
    let tab = ws.open_tab(None).await.unwrap();

    ws.emulate_device(&tab, None, device(Some(Touch::On), None))
        .await
        .unwrap();
    ws.navigate(&tab, &format!("{base}/a")).await.unwrap();
    assert!(!asked(&requests, "/a")[0].contains("Mobile"));
    shows(&mut ws, &tab, &["5 touch points", "no mobile hint"]).await;

    let only_agent = device(Some(Touch::Default), Some(UserAgent::Mobile));
    ws.emulate_device(&tab, None, only_agent).await.unwrap();
    ws.navigate(&tab, &format!("{base}/b")).await.unwrap();
    assert!(asked(&requests, "/b")[0].contains("Mobile"));
    shows(&mut ws, &tab, &["0 touch points", "touch events false"]).await;

    // A bad call changes nothing.
    for (preset, change) in [
        (None, DeviceEmulation::default()),
        (Some("watch"), device(Some(Touch::On), None)),
    ] {
        let refused = ws.emulate_device(&tab, preset, change).await.unwrap_err();
        assert_eq!(refused.code(), Some(ErrorCode::BadRequest), "{refused}");
    }
    ws.navigate(&tab, &format!("{base}/c")).await.unwrap();
    assert!(asked(&requests, "/c")[0].contains("Mobile"));
    shows(&mut ws, &tab, &["0 touch points", "touch events false"]).await;
    // Tabs share the other kinds of workers, so those stay as they are.
    ws.navigate(&tab, &format!("{base}/workers")).await.unwrap();
    let agents = "dedicated mobile, shared own, service own";
    shows(&mut ws, &tab, &[agents]).await;

    // The omitted user agent stays; both reach the frame, and so does a tap.
    ws.emulate_device(&tab, None, device(Some(Touch::On), None))
        .await
        .unwrap();
    ws.navigate(&tab, &format!("{base}/outer")).await.unwrap();
    let framed = ["(mobile hint), 5 touch points", "touch events true"];
    let page = shows(&mut ws, &tab, &framed).await;
    assert!(asked(&requests, "/framed")[0].contains("Mobile"));
    let only = ref_of(&page, "button \"Touch only\" [ref=");
    ws.click(&tab, &only).await.unwrap();
    shows(&mut ws, &tab, &["taps 1", "touchend click/touch"]).await;
}
