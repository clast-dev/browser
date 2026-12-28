//! A person's popups in a page's frames, the same for each engine a person
//! drives: a menu and a color picker in a frame of the page's origin, in one
//! of another site, and in a frame of that one.

use std::time::Duration;

use clast_browser_engine::{Context, DriveInput, Driven, Popup, TabId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves `/form`, and pages that hold it: `/same`, `/other` and `/nested`.
/// Answers the port.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                // `localhost` and `127.0.0.1` are different sites.
                let frame = |src: &str| {
                    format!(
                        "<body style='margin:0'><p style='margin:0;height:50px'>Top</p>\
                         <iframe src='{src}' style='display:block;margin-left:70px;border:5px solid;\
                         padding:3px;width:500px;height:300px'></iframe>"
                    )
                };
                let scaled = |src: &str| {
                    let style =
                        "<style>iframe {transform: scale(0.5); transform-origin: 0 0}</style>";
                    format!("{style}{}", frame(src))
                };
                let body = match request.split(' ').nth(1) {
                    Some("/form") => "<body style='margin:0'>\
                         <select style='display:block;width:200px;height:40px'>\
                         <option>Small<option>Medium<option>Large</select>\
                         <input type=color value='#336699' style='display:block;width:200px;height:40px'>\
                         <script>onchange = (e) => top.postMessage(e.target.value, '*')</script>"
                        .to_owned(),
                    Some("/same") => frame("/form"),
                    Some("/same-scaled") => scaled("/form"),
                    Some("/other-scaled") => scaled(&format!("http://localhost:{port}/form")),
                    Some("/other") => frame(&format!("http://localhost:{port}/form")),
                    // Its script holds the frame for three seconds after a
                    // press, longer than an engine waits for a frame.
                    Some("/busy") => frame(&format!("http://localhost:{port}/busy-form")),
                    Some("/busy-form") => "<body style='margin:0'>\
                         <input type=color style='display:block;width:200px;height:40px'>\
                         <button style='display:block;width:200px;height:40px'>Hold</button>\
                         <select style='display:block;margin-top:40px;width:200px;height:40px'>\
                         <option>Small<option>Large</select><script>\
                         const say = (text) => top.postMessage(text, '*');\
                         let kept;\
                         onmousedown = (e) => setTimeout(() => kept = e.defaultPrevented);\
                         onclick = (e) => setTimeout(() => {\
                             if (e.target.localName === 'select') return say(kept ? 'menu kept' : 'menu free');\
                             if (e.target.localName === 'input') return say(e.defaultPrevented ? 'kept' : 'free');\
                             if (e.target.localName !== 'button') return say('beside');\
                             say('holds');\
                             setTimeout(() => {\
                                 for (const end = performance.now() + 3000; performance.now() < end;);\
                                 say('done');\
                             }, 20);\
                         })</script>"
                        .to_owned(),
                    Some("/nested") => frame(&format!("http://localhost:{port}/other-back")),
                    Some("/other-back") => frame(&format!("http://127.0.0.1:{port}/form")),
                    _ => String::new(),
                };
                let listen = "<output>none</output><script>onmessage = (e) => \
                              {document.title = e.data; document.querySelector('output').textContent = 'Got ' + e.data}</script>";
                let body = format!("{body}{listen}");
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// Presses and lets go at `at`; the popup that opened.
async fn click<C: Context>(context: &C, tab: &TabId, at: [f64; 2]) -> Option<Popup> {
    let mut opened = None;
    for input in [
        DriveInput::Down { at, count: 1 },
        DriveInput::Up { at, count: 1 },
    ] {
        if let Driven::Popup(popup) = context.drive_popups(tab, &input).await.unwrap() {
            opened = Some(popup);
        }
    }
    opened
}

async fn got<C: Context>(context: &C, tab: &TabId, wanted: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let page = context.snapshot(tab).await.map(|page| page.text);
        if page.as_ref().is_ok_and(|text| text.contains(wanted)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no {wanted:?} in {page:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub async fn popups_in_frames_are_the_windows_to_show<C: Context>(context: &C) {
    let port = serve().await;
    for (page, frames, scale) in [
        ("same", 1.0, 1.0),
        ("other", 1.0, 1.0),
        ("nested", 2.0, 1.0),
        ("same-scaled", 1.0, 0.5),
        ("other-scaled", 1.0, 0.5),
    ] {
        let url = format!("http://127.0.0.1:{port}/{page}");
        let tab = context.open_tab(Some(&url)).await.unwrap();
        // Each frame's content starts after its margin, border and padding.
        let [x, y] = [(70.0 + 8.0 * scale) * frames, (50.0 + 8.0 * scale) * frames];
        let within = |dx: f64, dy: f64| [x + dx * scale, y + dy * scale];

        // Firefox sends no press into a frame it has not painted yet, for
        // some milliseconds after the page has loaded.
        let mut menu = None;
        for _ in 0..20 {
            menu = click(context, &tab, within(50.0, 20.0)).await;
            if menu.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let Some(Popup::Select {
            id,
            bounds,
            options,
            selected,
        }) = menu
        else {
            panic!("{page}: no menu: {menu:?}");
        };
        let place = [bounds.x, bounds.y, bounds.width, bounds.height];
        assert_eq!(place, [x, y, 200.0 * scale, 40.0 * scale], "{page}");
        assert_eq!((options.len(), selected), (3, Some(0)), "{page}");
        let choose = DriveInput::Choose {
            popup: id,
            index: 2,
        };
        context.drive_popups(&tab, &choose).await.unwrap();
        got(context, &tab, "Got Large").await;

        // The press gave the menu the focus, which an arrow opens it with.
        let arrow = DriveInput::Key("ArrowDown".parse().unwrap());
        let menu = context.drive_popups(&tab, &arrow).await.unwrap();
        let Driven::Popup(Popup::Select {
            bounds, selected, ..
        }) = menu
        else {
            panic!("{page}: no menu on the arrow: {menu:?}");
        };
        assert_eq!((bounds.x, bounds.y, selected), (x, y, Some(2)), "{page}");

        let picker = click(context, &tab, within(50.0, 60.0)).await;
        let Some(Popup::Color { id, bounds, value }) = picker else {
            panic!("{page}: no color picker: {picker:?}");
        };
        assert_eq!((bounds.x, bounds.y), (x, y + 40.0 * scale), "{page}");
        assert_eq!(value, "#336699");
        let color = DriveInput::Color {
            popup: id,
            value: "#ff8800".into(),
        };
        context.drive_popups(&tab, &color).await.unwrap();
        got(context, &tab, "Got #ff8800").await;
        // A press beside them opens none.
        assert_eq!(click(context, &tab, [20.0, 20.0]).await, None, "{page}");
        context.close_tab(&tab).await.unwrap();
    }
}

/// A frame that answers only after an input was given up keeps none of its
/// popups closed for the next one, which may be an agent's.
pub async fn a_busy_frame_is_not_left_armed<C: Context>(context: &C) {
    let port = serve().await;
    let url = format!("http://127.0.0.1:{port}/busy");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let press = |y| DriveInput::Click {
        at: [128.0, 58.0 + y],
        count: 1,
        extend: false,
    };
    let title = || async { context.tab_info(&tab).await.unwrap().title };
    // A press the frame answers in time, once it is painted, so that the next
    // one finds it known.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while title().await != "beside" {
        context.drive_popups(&tab, &press(100.0)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(std::time::Instant::now() < deadline, "no press arrived");
    }
    context.drive(&tab, &press(60.0)).await.unwrap();
    // Not a snapshot, which waits for the frame.
    while title().await != "holds" {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            std::time::Instant::now() < deadline,
            "the frame is not busy"
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The frame has the focus and cannot be armed before this key's caller
    // gives up, as a host does at its call's deadline.
    let arrow = DriveInput::Key("ArrowDown".parse().unwrap());
    let arrow = context.drive_popups(&tab, &arrow);
    let _ = tokio::time::timeout(Duration::from_millis(500), arrow).await;
    while title().await != "done" {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(std::time::Instant::now() < deadline, "the frame stays busy");
    }
    context.drive(&tab, &press(20.0)).await.unwrap();
    got(context, &tab, "Got free").await;
}

/// A press on a menu in a frame too busy to be armed opens no menu of the
/// browser's own, which nobody sees and which takes every later press. Answers
/// that press's popup: an engine may answer the menu once the frame is free, or
/// give up on it.
pub async fn a_menu_pressed_in_a_busy_frame_opens_later<C: Context>(context: &C) -> Option<Popup> {
    let port = serve().await;
    let url = format!("http://127.0.0.1:{port}/busy");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let title = || async { context.tab_info(&tab).await.unwrap().title };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while title().await != "beside" {
        click(context, &tab, [128.0, 258.0]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(std::time::Instant::now() < deadline, "no press arrived");
    }
    let hold = DriveInput::Click {
        at: [128.0, 118.0],
        count: 1,
        extend: false,
    };
    context.drive(&tab, &hold).await.unwrap();
    while title().await != "holds" {
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            std::time::Instant::now() < deadline,
            "the frame is not busy"
        );
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let menu = [128.0, 198.0];
    let first = click(context, &tab, menu).await;
    got(context, &tab, "Got menu kept").await;
    let opened = click(context, &tab, menu).await;
    assert!(matches!(opened, Some(Popup::Select { .. })), "{opened:?}");
    first
}
