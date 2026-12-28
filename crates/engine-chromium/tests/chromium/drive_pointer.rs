//! A person's pointer in a driven tab (#15): a press, moves and a release
//! reach the page as one gesture, HTML5 drag and drop included, and a
//! hover reports the cursor the page shows there.

use crate::file_url::file_url;

use clast_browser_engine::{
    Area, Context, DriveInput, Driven, Engine, EngineError, PageScriptValue, TabId, checking_start,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};

async fn open() -> (Chromium, ChromiumContext, TabId) {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/drive-pointer.html"
    );
    let url = file_url(fixture);
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

/// The fixture's log line.
async fn log(context: &ChromiumContext, tab: &TabId) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    text.lines()
        .find(|l| l.trim_start().starts_with("- text "))
        .map(|l| {
            l.trim_start()
                .trim_start_matches("- text ")
                .trim_matches('"')
        })
        .unwrap_or_default()
        .to_owned()
}

/// Presses at `from`, moves in steps to `to` and releases there.
async fn drag(context: &ChromiumContext, tab: &TabId, from: [f64; 2], to: [f64; 2]) {
    let down = DriveInput::Down { at: from, count: 1 };
    context.drive(tab, &down).await.unwrap();
    for step in 1..=10 {
        let t = f64::from(step) / 10.0;
        let at = [
            from[0] + (to[0] - from[0]) * t,
            from[1] + (to[1] - from[1]) * t,
        ];
        let moved = DriveInput::Move { at, pressed: true };
        assert_eq!(context.drive(tab, &moved).await.unwrap(), Driven::Done);
    }
    let up = DriveInput::Up { at: to, count: 1 };
    context.drive(tab, &up).await.unwrap();
}

#[tokio::test]
async fn a_press_moves_and_release_drag_a_pointer_captured_knob() {
    let (_chromium, context, tab) = open().await;
    drag(&context, &tab, [40.0, 140.0], [100.0, 150.0]).await;
    assert_eq!(log(&context, &tab).await, "knob 80px,130px");
}

#[tokio::test]
async fn a_press_moves_and_release_drop_an_html5_draggable_on_its_zone() {
    let (_chromium, context, tab) = open().await;
    drag(&context, &tab, [60.0, 40.0], [260.0, 60.0]).await;
    assert_eq!(log(&context, &tab).await, "dragstart | dropped card");
}

#[tokio::test]
async fn a_hover_reports_the_cursor_over_a_link_a_field_text_and_the_pages_own() {
    let (_chromium, context, tab) = open().await;
    let hover = |at: [f64; 2]| {
        let (context, tab) = (&context, &tab);
        async move {
            let moved = DriveInput::Move { at, pressed: false };
            match context.drive(tab, &moved).await.unwrap() {
                Driven::Text(cursor) => cursor,
                other => panic!("a cursor, not {other:?}"),
            }
        }
    };
    assert_eq!(hover([30.0, 212.0]).await, "pointer", "a link");
    assert_eq!(hover([100.0, 252.0]).await, "text", "a field");
    assert_eq!(hover([100.0, 292.0]).await, "default", "an empty box");
    assert_eq!(hover([100.0, 332.0]).await, "crosshair", "the page's own");
    assert_eq!(hover([500.0, 500.0]).await, "default", "the page's blank");
    // #91: the element under the point, not its frame or shadow host.
    assert_eq!(hover([400.0, 263.0]).await, "pointer", "a link in a frame");
    // Over the frame's border and padding, the frame element's own.
    assert_eq!(hover([400.0, 242.0]).await, "crosshair", "a frame's border");
    assert_eq!(
        hover([400.0, 246.5]).await,
        "crosshair",
        "a frame's padding"
    );
    // In a frame shown at 2x, the point maps through the scale.
    assert_eq!(
        hover([550.0, 260.0]).await,
        "pointer",
        "a scaled frame's link"
    );
    assert_eq!(hover([550.0, 300.0]).await, "crosshair", "below it");
    assert_eq!(
        hover([400.0, 315.0]).await,
        "pointer",
        "a link in a shadow root"
    );
    // The hover reached the page too, not only the cursor lookup.
    assert_eq!(log(&context, &tab).await, "hover");
}

/// The stream's next frame at 2x pixels, or a failure after 5 s.
async fn frame_at_2x(stream: &mut clast_browser_engine::FrameStream, css: [f64; 2]) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            stream.changed().await.expect("the stream is open");
            let frame = stream.borrow_and_update().clone().expect("a frame");
            if jpeg_size(&frame.jpeg) == [css[0] * 2.0, css[1] * 2.0] {
                return;
            }
        }
    })
    .await
    .expect("a frame at 2x in time");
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

/// A scaled stream's screenshots, taken right from the start, do not
/// disturb an HTML5 drag: the knob still follows the pointer after it, and
/// the frames are at 2x before the drag and again after the release.
#[tokio::test]
async fn a_drop_then_a_knob_drag_work_at_density_2() {
    let (_chromium, context, tab) = open().await;
    let css = context.viewport(&tab).await.unwrap();
    context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    frame_at_2x(&mut stream, css).await;
    drag(&context, &tab, [60.0, 40.0], [260.0, 60.0]).await;
    drag(&context, &tab, [40.0, 140.0], [100.0, 150.0]).await;
    assert_eq!(
        log(&context, &tab).await,
        "dragstart | dropped card | knob 80px,130px"
    );
    frame_at_2x(&mut stream, css).await;
}

/// Two parts that scroll and a button in the right one. The page counts each
/// input by its kind and place.
const PLACES: &str = "data:text/html,<style>*{margin:0}::-webkit-scrollbar{display:none}\
    div{position:absolute;top:0;width:350px;height:500px;overflow:auto}p{height:90000px}\
    button{position:absolute;top:400px;left:500px;width:200px;height:50px}</style>\
    <div id=left style='left:0'><p></div><div id=right style='left:450px'><p></div>\
    <button>Pay</button><script>const seen = {};\
    for (const kind of ['mousemove', 'click', 'contextmenu', 'wheel'])\
      addEventListener(kind, (event) => {\
        const at = `${kind} ${event.clientX},${event.clientY}`;\
        seen[at] = (seen[at] ?? 0) + 1;\
      }, { passive: true })</script>";

/// [`PLACES`] at density 2 in a stream, which takes screenshots.
async fn watched_places() -> (
    Chromium,
    ChromiumContext,
    TabId,
    clast_browser_engine::FrameStream,
) {
    let (chromium, context, tab) = open().await;
    context.navigate(&tab, PLACES).await.unwrap();
    let css = context.viewport(&tab).await.unwrap();
    context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();
    let mut stream = context.frames(&tab).await.unwrap();
    frame_at_2x(&mut stream, css).await;
    (chromium, context, tab, stream)
}

/// Waits until `script` returns `want`: the page can handle its last input
/// after the answer.
async fn until_told(context: &ChromiumContext, tab: &TabId, script: &str, want: serde_json::Value) {
    use std::time::{Duration, Instant};
    let script = format!("JSON.stringify({script})");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ran = context.run_page_script(tab, &script, Duration::from_secs(5));
        let told: serde_json::Value = match ran.await.unwrap() {
            (_, PageScriptValue::Returned(told)) => {
                serde_json::from_str(told.as_str().unwrap()).unwrap()
            }
            other => panic!("{other:?}"),
        };
        if told == want {
            return;
        }
        assert!(Instant::now() < deadline, "{told}\nnot {want}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// #850: Chromium draws the page at twice the size for a screenshot at density
/// 2, and a click meanwhile landed at half its coordinates.
#[tokio::test]
async fn a_click_during_a_watch_at_density_2_lands_where_it_was_sent() {
    let (_chromium, context, tab, _stream) = watched_places().await;
    let click = DriveInput::Click {
        at: [600.0, 130.0],
        count: 1,
        extend: false,
    };
    for round in 0..200 {
        // At another time of the stream's own pace each round.
        tokio::time::sleep(std::time::Duration::from_millis(round * 7 % 40)).await;
        context.drive(&tab, &click).await.unwrap();
    }
    for round in 0..50 {
        drag(&context, &tab, [500.0, 300.0], [520.0, 310.0]).await;
        tokio::time::sleep(std::time::Duration::from_millis(round * 7 % 100)).await;
        context.drive(&tab, &click).await.unwrap();
    }
    let clicks =
        "Object.fromEntries(Object.entries(seen).filter(([at]) => at.startsWith('click')))";
    let want = serde_json::json!({ "click 600,130": 250, "click 520,310": 50 });
    until_told(&context, &tab, clicks, want).await;
}

/// The same for an agent's click and the person's other input.
#[tokio::test]
async fn other_input_during_a_watch_at_density_2_lands_where_it_was_sent() {
    let (_chromium, context, tab, _stream) = watched_places().await;
    let text = context.snapshot(&tab).await.unwrap().text;
    let button = text.lines().find(|line| line.contains("Pay")).unwrap();
    let button = button.split("[ref=").nth(1).unwrap();
    let button = button.split(']').next().unwrap();
    let pressed = false;
    for round in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(round * 7 % 40)).await;
        for input in [
            DriveInput::Wheel([600.0, 130.0], [0.0, 10.0]),
            DriveInput::RightClick { at: [610.0, 130.0] },
            DriveInput::Move {
                at: [620.0, 130.0],
                pressed,
            },
        ] {
            context.drive(&tab, &input).await.unwrap();
        }
        context.click(&tab, button).await.unwrap();
    }
    let want = serde_json::json!({
        "wheel 600,130": 60,
        "mousemove 610,130": 60, "contextmenu 610,130": 60,
        "mousemove 620,130": 60,
        "mousemove 600,425": 60, "click 600,425": 60,
    });
    // Chromium's own, before the first one of a pointer.
    let seen = "(delete seen['mousemove 0,0'], seen)";
    until_told(&context, &tab, seen, want).await;
    let scrolled = "[left.scrollTop, right.scrollTop]";
    until_told(&context, &tab, scrolled, serde_json::json!([0, 600])).await;
}

/// What a hand back releases the button with: at a point outside the
/// viewport, count 0. The page sees neither a click on the button that was
/// pressed nor a drop on the zone a drag was over.
#[tokio::test]
async fn a_cleanup_release_outside_the_viewport_neither_clicks_nor_drops() {
    let (_chromium, context, tab) = open().await;
    let release = DriveInput::Up {
        at: [-1.0, -1.0],
        count: 0,
    };
    // A press on the button, released as a cleanup does.
    let down = DriveInput::Down {
        at: [240.0, 212.0],
        count: 1,
    };
    context.drive(&tab, &down).await.unwrap();
    context.drive(&tab, &release).await.unwrap();
    // A drag of the card into its zone, released the same way.
    let down = DriveInput::Down {
        at: [60.0, 40.0],
        count: 1,
    };
    context.drive(&tab, &down).await.unwrap();
    for step in 1..=10 {
        let t = f64::from(step) / 10.0;
        let at = [60.0 + 200.0 * t, 40.0 + 20.0 * t];
        context
            .drive(&tab, &DriveInput::Move { at, pressed: true })
            .await
            .unwrap();
    }
    let leave = DriveInput::Move {
        at: [-1.0, -1.0],
        pressed: true,
    };
    context.drive(&tab, &leave).await.unwrap();
    context.drive(&tab, &release).await.unwrap();
    // A later press and release work: nothing is left held.
    drag(&context, &tab, [40.0, 140.0], [100.0, 150.0]).await;
    assert_eq!(log(&context, &tab).await, "dragstart | knob 80px,130px");
}

/// #408: a mouse's history buttons move the tab and stop at either end.
#[tokio::test]
async fn back_and_forward_move_through_the_history() {
    let (_chromium, context, tab) = open().await;
    let first = context.tab_info(&tab).await.unwrap().url;
    context.navigate(&tab, "about:blank").await.unwrap();
    for (input, want) in [
        (DriveInput::Back, first.as_str()),
        (DriveInput::Forward, "about:blank"),
    ] {
        assert_eq!(context.drive(&tab, &input).await.unwrap(), Driven::Done);
        // The input does not wait for the page.
        let arrived = async {
            while context.tab_info(&tab).await.unwrap().url != want {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), arrived)
            .await
            .unwrap_or_else(|_| panic!("{input:?} never reached {want}"));
    }
    let end = context.drive(&tab, &DriveInput::Forward).await;
    assert!(
        matches!(end, Err(EngineError::NavigationFailed(_))),
        "{end:?}"
    );
}

async fn until_opening(context: &ChromiumContext, tab: &TabId, want: bool) {
    let reached = async {
        while context.opening(tab).await.unwrap() != want {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), reached)
        .await
        .unwrap_or_else(|_| panic!("opening never became {want}"));
}

/// #455: an address loads and reloads without holding up the next input, also
/// when the server never answers, and a load that fails at once says so.
#[tokio::test]
async fn an_address_loads_reloads_stops_and_reports_a_quick_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    static PAGES: AtomicUsize = AtomicUsize::new(0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                // The third time the page is asked for, the server hangs.
                if request[..read].starts_with(b"GET /page ") && PAGES.load(Ordering::SeqCst) < 2 {
                    PAGES.fetch_add(1, Ordering::SeqCst);
                    let page = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncache-control: no-store\r\ncontent-length: 2\r\nconnection: close\r\n\r\nhi";
                    let _ = socket.write_all(page.as_bytes()).await;
                } else {
                    // Any other address is accepted and never answered.
                    std::future::pending::<()>().await;
                }
            });
        }
    });
    let until = async |what: &str, done: &dyn Fn() -> bool| {
        let wait = async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| panic!("{what}"));
    };

    let (_chromium, context, tab) = open().await;
    let page = DriveInput::Navigate(format!("{origin}/page"));
    assert_eq!(context.drive(&tab, &page).await.unwrap(), Driven::Done);
    until("the page loads", &|| PAGES.load(Ordering::SeqCst) == 1).await;
    let reload = context.drive(&tab, &DriveInput::Reload).await;
    assert_eq!(reload.unwrap(), Driven::Done);
    until("the page reloads", &|| PAGES.load(Ordering::SeqCst) == 2).await;

    let began = Instant::now();
    let silent = DriveInput::Navigate(format!("{origin}/silent"));
    assert_eq!(context.drive(&tab, &silent).await.unwrap(), Driven::Done);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert!(context.opening(&tab).await.unwrap());
    // Stopped, the page before takes input again.
    context.drive(&tab, &DriveInput::Stop).await.unwrap();
    until_opening(&context, &tab, false).await;
    let moved = DriveInput::Move {
        at: [5.0, 5.0],
        pressed: false,
    };
    context.drive(&tab, &moved).await.unwrap();
    let info = context.tab_info(&tab).await.unwrap();
    assert_eq!(info.url, format!("{origin}/page"));

    // A reload does not wait for the server either, nor does a step back,
    // and both say at once that the page is on its way.
    let began = Instant::now();
    context.drive(&tab, &DriveInput::Reload).await.unwrap();
    assert!(context.opening(&tab).await.unwrap(), "reload");
    context.drive(&tab, &DriveInput::Stop).await.unwrap();
    until_opening(&context, &tab, false).await;
    context.navigate(&tab, "about:blank").await.unwrap();
    context.drive(&tab, &DriveInput::Back).await.unwrap();
    assert!(context.opening(&tab).await.unwrap(), "back");
    context.drive(&tab, &DriveInput::Stop).await.unwrap();
    until_opening(&context, &tab, false).await;
    assert!(began.elapsed() < Duration::from_secs(5));

    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}/", unused.local_addr().unwrap());
    drop(unused);
    let failed = context.drive(&tab, &DriveInput::Navigate(closed)).await;
    assert!(
        matches!(&failed, Err(EngineError::NavigationFailed(m)) if m.ends_with("net::ERR_CONNECTION_REFUSED")),
        "{failed:?}"
    );
}

/// #744: a reload or a stop that comes while a page takes over from one that
/// is slow to leave reaches the new page.
#[tokio::test]
async fn a_reload_and_a_stop_wait_for_a_page_that_takes_over() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const TEN_SECONDS: Duration = Duration::from_secs(10);
    let (asked, left) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let counts = (asked.clone(), left.clone());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (asked, left) = counts.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let page = if request[..read].starts_with(b"GET /slow ") {
                    "<script>onpagehide = () => {
                        navigator.sendBeacon('/left');
                        for (const end = Date.now() + 1500; Date.now() < end;);
                    }</script>"
                } else if request[..read].starts_with(b"GET /next ") {
                    asked.fetch_add(1, Ordering::SeqCst);
                    // Loads until it is stopped.
                    "<img src=/never>"
                } else {
                    if request[..read].starts_with(b"POST /left ") {
                        left.fetch_add(1, Ordering::SeqCst);
                    }
                    return std::future::pending().await;
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    let (_chromium, context, tab) = open().await;
    let until = async |what: &str, done: &dyn Fn() -> bool| {
        let wait = async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(TEN_SECONDS, wait)
            .await
            .unwrap_or_else(|_| panic!("{what}"));
    };
    let next_page_is = async |state: &str| {
        let reached = async {
            loop {
                let ask = context.run_page_script(&tab, "document.readyState", TEN_SECONDS);
                match ask.await {
                    Ok((url, PageScriptValue::Returned(is)))
                        if url.ends_with("/next") && is == state =>
                    {
                        break;
                    }
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        };
        tokio::time::timeout(TEN_SECONDS, reached)
            .await
            .unwrap_or_else(|_| panic!("the next page is never {state}"));
    };
    // Before that, a reload or a stop would end the load of the next page.
    let take_over = async || {
        let before = left.load(Ordering::SeqCst);
        let slow = format!("{origin}/slow");
        context.navigate(&tab, &slow).await.unwrap();
        let next = DriveInput::Navigate(format!("{origin}/next"));
        context.drive(&tab, &next).await.unwrap();
        until("the slow page leaves", &|| {
            left.load(Ordering::SeqCst) > before
        })
        .await;
    };

    take_over().await;
    context.drive(&tab, &DriveInput::Reload).await.unwrap();
    until("the next page reloads", &|| {
        asked.load(Ordering::SeqCst) == 2
    })
    .await;
    next_page_is("interactive").await;
    context.drive(&tab, &DriveInput::Stop).await.unwrap();

    take_over().await;
    context.drive(&tab, &DriveInput::Stop).await.unwrap();
    next_page_is("complete").await;
    assert_eq!(asked.load(Ordering::SeqCst), 3);

    // An agent's stop that waits sends nothing once a person took over.
    take_over().await;
    let taken = std::time::Instant::now() + Duration::from_millis(300);
    let check = move || {
        if std::time::Instant::now() < taken {
            Ok(())
        } else {
            Err(EngineError::Busy("taken over".into()))
        }
    };
    let stop = checking_start(check, context.stop(&tab)).await;
    assert!(matches!(stop, Err(EngineError::Busy(_))), "{stop:?}");
    next_page_is("interactive").await;
}

/// #496: a load the page starts itself, here by a link to a server that
/// never answers, holds no input sent after it, whether it came before or
/// after Chromium reported the load.
#[tokio::test]
async fn input_after_a_link_to_a_silent_server_is_not_held() {
    use std::time::{Duration, Instant};
    let origin = silent_server().await;
    let (_chromium, context, tab) = open().await;
    let page = format!(
        "data:text/html,<a href='{origin}/silent' style='display:block;height:100vh'>go</a>"
    );
    context.navigate(&tab, &page).await.unwrap();
    for wait_for_the_report in [false, true] {
        let click = DriveInput::Click {
            at: [50.0, 50.0],
            count: 1,
            extend: false,
        };
        context.drive(&tab, &click).await.unwrap();
        if wait_for_the_report {
            until_opening(&context, &tab, true).await;
        }
        for (step, input) in [
            DriveInput::Move {
                at: [60.0, 60.0],
                pressed: false,
            },
            DriveInput::Down {
                at: [60.0, 60.0],
                count: 1,
            },
            DriveInput::Up {
                at: [60.0, 60.0],
                count: 1,
            },
            DriveInput::Key("a".parse().unwrap()),
            DriveInput::Text("b".into()),
        ]
        .into_iter()
        .enumerate()
        {
            let began = Instant::now();
            let sent = tokio::time::timeout(Duration::from_secs(5), context.drive(&tab, &input));
            let sent = sent.await;
            assert!(
                matches!(sent, Ok(Ok(_))),
                "{wait_for_the_report} {step}: {sent:?}"
            );
            assert!(
                began.elapsed() < Duration::from_secs(1),
                "{wait_for_the_report} {step}: {:?}",
                began.elapsed()
            );
        }
        assert!(context.opening(&tab).await.unwrap());
        context.drive(&tab, &DriveInput::Stop).await.unwrap();
        until_opening(&context, &tab, false).await;
    }
}

/// #647: Chromium answers a stop before the page hears of it. A page that was
/// busy then took the input first, and the stop ended the load it started.
#[tokio::test]
async fn input_right_after_a_stop_still_opens_its_page() {
    use std::time::Duration;
    let server = gated_server().await;
    let (_chromium, context, tab) = open().await;
    let silent = format!("{}/silent", server.origin);
    for (stop, focus) in [
        // First: a stop left over from another case would hide its own.
        ("load given up", "link"),
        ("person", "link"),
        ("agent", "link"),
        ("person", "field"),
    ] {
        let page = format!("{}/page?{focus}", server.origin);
        context.navigate(&tab, &page).await.unwrap();
        // One event opens the page: the three of a click leave the stop room
        // to come between them.
        let input = |text: &str| match focus {
            "link" => DriveInput::Key("Enter".parse().unwrap()),
            _ => DriveInput::Compose {
                text: text.into(),
                selection: None,
            },
        };
        if stop != "load given up" {
            context.drive(&tab, &input("a")).await.unwrap();
            until_opening(&context, &tab, true).await;
        }
        server.open.send_replace(false);
        let mut held = server.held.subscribe();
        let held = held.wait_for(|held| *held);
        let held = tokio::time::timeout(Duration::from_secs(10), held)
            .await
            .is_ok();
        assert!(held, "{stop} {focus}: the page never asked for the gate");
        // The page is stuck in script from here on, until the gate opens.
        let mut asked = server.silent.subscribe();
        let before = *asked.borrow_and_update();
        match stop {
            "person" => drop(context.drive(&tab, &DriveInput::Stop).await.unwrap()),
            "agent" => context.stop(&tab).await.unwrap(),
            _ => tokio::select! {
                loaded = context.navigate(&tab, &silent) => panic!("{loaded:?}"),
                () = async {
                    asked.wait_for(|n| *n > before).await.unwrap();
                    until_opening(&context, &tab, true).await;
                } => {}
            },
        }
        until_opening(&context, &tab, false).await;
        let before = *asked.borrow_and_update();
        let release = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            server.open.send_replace(true);
        };
        let again = input("ab");
        tokio::join!(context.drive(&tab, &again), release)
            .0
            .unwrap();
        let requested = asked.wait_for(|n| *n > before);
        // Kept, the answer would hold up the server's next request.
        let requested = tokio::time::timeout(Duration::from_secs(5), requested)
            .await
            .is_ok();
        assert!(requested, "{stop} {focus}: never requested");
        // Long enough for a late stop to end the load.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let opening = context.opening(&tab).await.unwrap();
        assert!(opening, "{stop} {focus}: the load ended");
        context.drive(&tab, &DriveInput::Stop).await.unwrap();
        until_opening(&context, &tab, false).await;
    }
}

struct Gated {
    origin: String,
    /// Closed, the next request to `/gate` waits: the page's script with it.
    open: tokio::sync::watch::Sender<bool>,
    /// A request waits at the gate.
    held: tokio::sync::watch::Sender<bool>,
    /// Requests for `/silent`, which gets no answer.
    silent: tokio::sync::watch::Sender<usize>,
}

/// Serves a page whose script asks for the gate over and over, and waits for
/// each answer. Its link, and any text in its field, open `/silent`.
async fn gated_server() -> std::sync::Arc<Gated> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;
    const PAGE: &str = "<!doctype html><a id=link href='/silent'>go</a>\
        <input id=field oninput=\"location = '/silent'\"><script>\
        document.getElementById(location.search.slice(1)).focus();\
        setInterval(() => { const gate = new XMLHttpRequest();\
        gate.open('GET', '/gate', false); gate.send(); }, 50)</script>";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = std::sync::Arc::new(Gated {
        origin: format!("http://{}", listener.local_addr().unwrap()),
        open: watch::channel(true).0,
        held: watch::channel(false).0,
        silent: watch::channel(0).0,
    });
    let served = server.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let served = served.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let request = &request[..read];
                if request.starts_with(b"GET /silent ") {
                    served.silent.send_modify(|n| *n += 1);
                    // Until Chromium hangs up.
                    let _ = socket.read(&mut [0; 1]).await;
                    return;
                }
                if request.starts_with(b"GET /gate ") {
                    let mut open = served.open.subscribe();
                    let waits = !*open.borrow_and_update();
                    if waits {
                        served.held.send_replace(true);
                        let _ = open.wait_for(|open| *open).await;
                        served.held.send_replace(false);
                    }
                }
                let body = if request.starts_with(b"GET /page") {
                    PAGE
                } else {
                    ""
                };
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncache-control: no-store\r\nconnection: close";
                let length = body.len();
                let answer = format!("{head}\r\ncontent-length: {length}\r\n\r\n{body}");
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    server
}

/// #496: an address that answers no page (204) while the page before still
/// streams ends the wait for another page, and the page's own loading
/// shows until its stream ends.
#[tokio::test]
async fn a_no_content_answer_during_a_streaming_page_ends_the_wait() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (end_stream, ended) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut ended = ended.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                if request[..read].starts_with(b"GET /stream ") {
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncache-control: no-store\r\nconnection: close\r\n\r\n<p>streaming</p>";
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&[b' '; 2048]).await;
                    let _ = ended.wait_for(|e| *e).await;
                    let _ = socket.write_all(b"<p>done</p>").await;
                } else {
                    let none =
                        "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    let _ = socket.write_all(none.as_bytes()).await;
                }
            });
        }
    });
    let (_chromium, context, tab) = open().await;
    let stream = DriveInput::Navigate(format!("{origin}/stream"));
    context.drive(&tab, &stream).await.unwrap();
    until_opening(&context, &tab, false).await;
    assert!(context.loading(&tab).await.unwrap(), "the page streams");
    // No page is no failure, as in a browser.
    let none = DriveInput::Navigate(format!("{origin}/none"));
    assert_eq!(context.drive(&tab, &none).await.unwrap(), Driven::Done);
    until_opening(&context, &tab, false).await;
    assert!(
        context.loading(&tab).await.unwrap(),
        "the page still streams"
    );
    end_stream.send_replace(true);
    let finished = async {
        while context.loading(&tab).await.unwrap() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), finished)
        .await
        .expect("the stream ends the loading");
    let info = context.tab_info(&tab).await.unwrap();
    assert_eq!(info.url, format!("{origin}/stream"));
}

/// #408: a capture under way when a history step replaces the page gets no
/// answer from Chromium. It must not hold up the input after it.
#[tokio::test]
async fn a_history_step_during_a_capture_holds_nothing_up() {
    use std::time::{Duration, Instant};
    let (_chromium, context, tab) = open().await;
    for round in 0..60 {
        for title in ["one", "two"] {
            let url = format!("data:text/html,<h1 style='font-size:120px'>{title}</h1>");
            context.navigate(&tab, &url).await.unwrap();
        }
        let began = Instant::now();
        let capture = async {
            tokio::time::sleep(Duration::from_millis(round % 6)).await;
            let _ = context.screenshot(&tab, &Area::Viewport).await;
        };
        let steps = async {
            context.drive(&tab, &DriveInput::Back).await.unwrap();
            context.drive(&tab, &DriveInput::Forward).await
        };
        let (_, forward) = tokio::join!(capture, steps);
        let took = began.elapsed();
        assert!(
            took < Duration::from_secs(5) && forward.is_ok(),
            "round {round}: {took:?}, {forward:?}"
        );
    }
}

/// A server that takes requests and never answers.
async fn silent_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    origin
}

/// Drives `input`, which must be answered within a second.
async fn at_once(context: &ChromiumContext, tab: &TabId, input: DriveInput) -> Driven {
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        context.drive(tab, &input),
    )
    .await
    .unwrap_or_else(|_| panic!("{input:?} was held"))
    .unwrap()
}

async fn until_page_has(context: &ChromiumContext, tab: &TabId, want: &str) {
    let mut text = String::new();
    for _ in 0..200 {
        text = context.snapshot(tab).await.unwrap().text;
        if text.contains(want) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no {want:?} in {text}");
}

/// #496: a chord whose first key leaves for a server that never answers
/// frees the tab, which a hand back needs, and its keys do not stay down.
#[tokio::test]
async fn a_chord_that_leaves_for_a_silent_server_frees_the_tab() {
    let origin = silent_server().await;
    let (_chromium, context, tab) = open().await;
    let page = format!(
        "data:text/html,<p id=p></p><script>let down=new Set;const show=()=>p.textContent='down '+down.size;
        onkeydown=e=>{{down.add(e.code);show();location='{origin}/silent'}};
        onkeyup=e=>{{down.delete(e.code);show()}}</script>"
    );
    context.navigate(&tab, &page).await.unwrap();
    for _ in 0..5 {
        let chord = DriveInput::Key("Control+Alt+Shift+k".parse().unwrap());
        at_once(&context, &tab, chord).await;
        until_opening(&context, &tab, true).await;
        let freed = context.forget_refs(&tab);
        tokio::time::timeout(std::time::Duration::from_secs(1), freed)
            .await
            .expect("the tab is free")
            .unwrap();
        at_once(&context, &tab, DriveInput::Stop).await;
        until_opening(&context, &tab, false).await;
        until_page_has(&context, &tab, "down 0").await;
    }
}

/// #496: the text that commits a composition is dropped while another page
/// is on its way, and the composition does not stay in this one.
#[tokio::test]
async fn a_commit_dropped_during_a_load_leaves_no_composition() {
    let origin = silent_server().await;
    let (_chromium, context, tab) = open().await;
    let page = "data:text/html,<input id=i><p id=p></p><script>
        i.focus();setInterval(()=>p.textContent='value ['+i.value+']',10)</script>";
    context.navigate(&tab, page).await.unwrap();
    let compose = DriveInput::Compose {
        text: "half".into(),
        selection: None,
    };
    at_once(&context, &tab, compose).await;
    until_page_has(&context, &tab, "value [half]").await;
    let silent = DriveInput::Navigate(format!("{origin}/silent"));
    context.drive(&tab, &silent).await.unwrap();
    until_opening(&context, &tab, true).await;
    at_once(&context, &tab, DriveInput::Text("whole".into())).await;
    at_once(&context, &tab, DriveInput::Stop).await;
    until_opening(&context, &tab, false).await;
    until_page_has(&context, &tab, "value []").await;
}

/// #496: a cut whose deletion makes the page leave still gives its text.
#[tokio::test]
async fn a_cut_that_makes_the_page_leave_gives_its_text() {
    let origin = silent_server().await;
    let (_chromium, context, tab) = open().await;
    let page = format!(
        "data:text/html,<input id=i value=precious><script>
        i.focus();i.select();i.oninput=()=>location='{origin}/silent'</script>"
    );
    context.navigate(&tab, &page).await.unwrap();
    let cut = at_once(&context, &tab, DriveInput::Copy { cut: true }).await;
    assert_eq!(cut, Driven::Text("precious".into()));
    until_opening(&context, &tab, true).await;
    at_once(&context, &tab, DriveInput::Stop).await;
}
