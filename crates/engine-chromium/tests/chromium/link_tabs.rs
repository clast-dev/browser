//! #1050: a click with keys held or with the middle button. The page hears of
//! the keys, and a link then opens a tab that names no opener to Chromium.

use std::time::Duration;

use clast_browser_engine::{
    Context, DeviceEmulation, DriveInput, Engine, HeldKey, PageScriptValue, Press, TabEvent,
    TabEventKind, TabId, Touch,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const LINK: [f64; 2] = [40., 20.];
const FRAMED_LINK: [f64; 2] = [40., 210.];
const PLAIN: Press = Press {
    middle: false,
    platform: false,
    shift: false,
    key: false,
};
const PLATFORM: Press = Press {
    platform: true,
    ..PLAIN
};
const SHIFT: Press = Press {
    shift: true,
    ..PLAIN
};
const MIDDLE: Press = Press {
    middle: true,
    ..PLAIN
};

const PAGE: &str = "<body style='margin:0;font:20px monospace'>
    <a id=link href=/next style='position:absolute;top:0;left:0;width:200px;height:40px'>a</a>
    <p style='position:absolute;top:100px;margin:0'>some words to select here</p>
    <iframe src='//localhost:PORT/framed' style='position:absolute;top:200px;left:0;border:0'>
    </iframe>
    <script>
        window.heard = [];
        for (const kind of ['mousedown', 'click', 'auxclick'])
            addEventListener(kind, e => heard.push([
                kind, e.button, e.shiftKey, e.ctrlKey || e.metaKey].join(' ')), true);
        window.press = keys => link.dispatchEvent(new MouseEvent(
            'click', { bubbles: true, cancelable: true, ...keys }));
    </script>";

async fn start() -> (Chromium, ChromiumContext, TabId) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let body = match &request[..read] {
                    asked if asked.starts_with(b"GET / ") => {
                        PAGE.replace("PORT", &port.to_string())
                    }
                    asked if asked.starts_with(b"GET /framed ") => {
                        "<body style=margin:0><a href=/next>in a frame</a><br><br>\
                            <a href=/next onmousedown=\"window.open('/popup')\">both</a>"
                            .to_owned()
                    }
                    _ => "<title>next</title>".to_owned(),
                };
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                let page = format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        adopt_popups: true,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    (chromium, context, tab)
}

fn click(at: [f64; 2]) -> DriveInput {
    DriveInput::Click {
        at,
        count: 1,
        extend: false,
    }
}

async fn read(context: &ChromiumContext, tab: &TabId, script: &str) -> String {
    let within = Duration::from_secs(5);
    match context.run_page_script(tab, script, within).await.unwrap() {
        (_, PageScriptValue::Returned(value)) => value.as_str().unwrap_or_default().to_owned(),
        (_, other) => panic!("{other:?}"),
    }
}

/// The tabs there are once each page that was opened is one or is gone, and
/// at least `count`: a page can come after the input is answered.
async fn tabs(chromium: &Chromium, context: &ChromiumContext, count: usize) -> Vec<TabId> {
    let mut pages = 0;
    for _ in 0..250 {
        context.settle_popups().await.unwrap();
        let listed = context.list_tabs().await.unwrap();
        // The browser starts with a blank page, which is no tab.
        pages = chromium.page_count().await.unwrap() - 1;
        if listed.len() >= count && pages == listed.len() {
            return listed.into_iter().map(|(tab, _)| tab).collect();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no {count} tabs, or a page that is none of the {pages} there are");
}

/// Waits as long as a page that nothing should open would take.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(500)).await;
}

#[tokio::test]
async fn a_link_opens_a_tab_for_a_click_with_keys_or_the_middle_button() {
    let (chromium, context, opener) = start().await;
    let here = context.tab_info(&opener).await.unwrap().url;
    let mut known = 1;
    for (press, at) in [
        (PLATFORM, LINK),
        (SHIFT, LINK),
        (MIDDLE, LINK),
        (PLATFORM, FRAMED_LINK),
        (MIDDLE, FRAMED_LINK),
    ] {
        let clicked = context.drive_press(&opener, &click(at), press, true).await;
        clicked.unwrap();
        known += 1;
        let tabs = tabs(&chromium, &context, known).await;
        assert_eq!(tabs.len(), known, "{press:?} at {at:?}");
        let made = tabs.last().unwrap();
        let info = context.tab_info(made).await.unwrap();
        assert_eq!(info.opener.as_ref(), Some(&opener));
        let behind = context.opened_behind(made).await.unwrap();
        assert_eq!(behind, press != SHIFT, "{press:?}");
        let shown = async {
            while context.tab_info(made).await.unwrap().title != "next" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let shown = tokio::time::timeout(Duration::from_secs(5), shown);
        shown.await.expect("the page of the link");
    }
    assert_eq!(context.tab_info(&opener).await.unwrap().url, here);
}

#[tokio::test]
async fn a_page_hears_of_the_keys_held_with_a_press_and_keeps_none() {
    let (_chromium, context, tab) = start().await;
    let words = |x| [x, 112.];
    let press = async |at, press| {
        for input in [
            DriveInput::Down { at, count: 1 },
            DriveInput::Up { at, count: 1 },
        ] {
            let sent = context.drive_press(&tab, &input, press, true).await;
            sent.unwrap();
        }
    };
    press(words(2.), PLAIN).await;
    press(words(100.), SHIFT).await;
    assert_eq!(
        read(&context, &tab, "String(getSelection())").await,
        "some wor"
    );
    press(words(300.), PLATFORM).await;
    context
        .drive_press(&tab, &click(words(300.)), MIDDLE, true)
        .await
        .unwrap();
    context.drive(&tab, &click(words(300.))).await.unwrap();
    let heard = read(&context, &tab, "heard.join(', ')").await;
    let pressed = |button: &str, keys| format!("mousedown {keys}, {button} {keys}");
    let all = [
        pressed("click", "0 false false"),
        pressed("click", "0 true false"),
        pressed("click", "0 false true"),
        pressed("auxclick", "1 false false"),
        pressed("click", "0 false false"),
    ];
    assert_eq!(heard, all.join(", "));
}

#[tokio::test]
async fn a_script_opens_no_tab_with_a_click_of_its_own() {
    let (chromium, context, opener) = start().await;
    let mut events = context.events().unwrap();
    let mut refused = move || {
        let events = std::iter::from_fn(|| events.try_recv().ok());
        let refused = |event: &TabEvent| event.kind == TabEventKind::PopupRefused;
        events.filter(refused).count()
    };
    let fakes = "for (let i = 0; i < TIMES; i++) press({ ctrlKey: true, metaKey: true }); ''";
    read(&context, &opener, &fakes.replace("TIMES", "1")).await;
    a_moment().await;
    assert_eq!(tabs(&chromium, &context, 1).await.len(), 1);
    assert_eq!(refused(), 1);

    // One press lets it open one tab, as with `window.open`.
    let words = click([40., 112.]);
    context.drive(&opener, &words).await.unwrap();
    read(&context, &opener, &fakes.replace("TIMES", "2")).await;
    a_moment().await;
    assert_eq!(tabs(&chromium, &context, 2).await.len(), 2);
    assert_eq!(refused(), 1, "the second one");
}

/// The popup of the press and the link's own page.
#[tokio::test]
async fn one_click_opens_one_tab_whichever_way_the_page_asks() {
    let (chromium, context, opener) = start().await;
    let presses = [
        "link.addEventListener('mousedown', () => open('/popup'), { once: true }); ''",
        "link.addEventListener('click', () => setTimeout(() => open('/popup'), 50), \
            { once: true }); ''",
    ];
    for (at, script) in presses.into_iter().enumerate() {
        read(&context, &opener, script).await;
        for input in [
            DriveInput::Down { at: LINK, count: 1 },
            DriveInput::Up { at: LINK, count: 1 },
        ] {
            let sent = context.drive_press(&opener, &input, PLATFORM, true).await;
            sent.unwrap();
        }
        a_moment().await;
        let tabs = tabs(&chromium, &context, at + 2).await;
        assert_eq!(tabs.len(), at + 2, "{script}");
        let made = tabs.last().unwrap();
        assert!(context.opened_behind(made).await.unwrap(), "{script}");
    }
}

/// Chromium tells of a link after it answered the input.
#[tokio::test]
async fn links_clicked_at_once_in_two_tabs_or_one_after_the_other_all_open() {
    let (chromium, context, first) = start().await;
    let url = context.tab_info(&first).await.unwrap().url;
    let second = context.open_tab(Some(&url)).await.unwrap();
    let link = click(LINK);
    for round in 0..6 {
        let clicked = tokio::join!(
            context.drive_press(&first, &link, PLATFORM, true),
            context.drive_press(&second, &link, MIDDLE, true)
        );
        clicked.0.unwrap();
        clicked.1.unwrap();
        // The next click does not take the last one's tab to the front.
        let words = click([40., 112.]);
        context.drive(&second, &words).await.unwrap();
        let count = 2 + 2 * (round + 1);
        let listed = tabs(&chromium, &context, count).await;
        assert_eq!(listed.len(), count);
        for (tab, opener) in listed[count - 2..].iter().zip([&first, &second]) {
            assert!(context.opened_behind(tab).await.unwrap());
            let info = context.tab_info(tab).await.unwrap();
            let from = info.opener.unwrap();
            assert!(from == first || from == second, "{opener:?}");
        }
        let openers = async |of: &TabId| {
            let mut opened = 0;
            for tab in &listed[count - 2..] {
                let info = context.tab_info(tab).await.unwrap();
                opened += usize::from(info.opener.as_ref() == Some(of));
            }
            opened
        };
        assert_eq!((openers(&first).await, openers(&second).await), (1, 1));
    }
}

#[tokio::test]
async fn typing_after_a_link_may_open_a_popup_of_its_own() {
    let (chromium, context, opener) = start().await;
    let field = "document.body.insertAdjacentHTML('beforeend', '<input id=field \
        style=\"position:absolute;top:140px\" oninput=\"window.open(`/popup`)\">'); field.focus(); ''";
    read(&context, &opener, field).await;
    let link = click(LINK);
    let clicked = context.drive_press(&opener, &link, PLATFORM, true);
    clicked.await.unwrap();
    assert_eq!(tabs(&chromium, &context, 2).await.len(), 2);
    read(&context, &opener, "field.focus(); ''").await;
    let typed = DriveInput::Text("a".into());
    context.drive(&opener, &typed).await.unwrap();
    assert_eq!(tabs(&chromium, &context, 3).await.len(), 3);
}

/// A frame of another site can have a session of its own, and its popups are
/// no tabs. The link is not lost to one.
#[tokio::test]
async fn a_click_in_a_frame_opens_one_tab_also_after_a_popup() {
    let (chromium, context, opener) = start().await;
    let at = [10., FRAMED_LINK[1] + 30.];
    let link = click(at);
    let clicked = context.drive_press(&opener, &link, PLATFORM, true);
    clicked.await.unwrap();
    a_moment().await;
    assert_eq!(tabs(&chromium, &context, 2).await.len(), 2);
}

/// They share the browser, which tells each of them of every link.
#[tokio::test]
async fn a_link_in_one_context_takes_nothing_from_the_next_one_in_another() {
    let (chromium, first, opener) = start().await;
    let second = chromium.create_context().await.unwrap();
    let url = first.tab_info(&opener).await.unwrap().url;
    let other = second.open_tab(Some(&url)).await.unwrap();
    for count in 2..5 {
        for (context, opener) in [(&first, &opener), (&second, &other)] {
            let link = click(LINK);
            let clicked = context.drive_press(opener, &link, PLATFORM, true);
            clicked.await.unwrap();
        }
        for context in [&first, &second] {
            let listed = async {
                while context.list_tabs().await.unwrap().len() < count {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let listed = tokio::time::timeout(Duration::from_secs(5), listed);
            listed.await.expect("a tab in each context");
        }
    }
}

#[tokio::test]
async fn a_tab_of_ones_own_is_no_links_tab() {
    let (chromium, context, opener) = start().await;
    for _ in 0..5 {
        let link = click(LINK);
        let (own, clicked) = tokio::join!(
            context.open_tab(None),
            context.drive_press(&opener, &link, PLATFORM, true)
        );
        clicked.unwrap();
        let own = own.unwrap();
        let listed = tabs(&chromium, &context, 3).await;
        assert!(listed.contains(&own));
        assert_eq!(context.tab_info(&own).await.unwrap().opener, None);
        let made: Vec<_> = (listed.iter())
            .filter(|tab| **tab != own && **tab != opener)
            .collect();
        assert_eq!(made.len(), 1, "{listed:?}");
        let info = context.tab_info(made[0]).await.unwrap();
        assert_eq!(info.opener.as_ref(), Some(&opener));
        context.close_tab(&own).await.unwrap();
        context.close_tab(made[0]).await.unwrap();
    }
}

#[tokio::test]
async fn an_agents_key_held_with_a_click_opens_a_tab_too() {
    let (chromium, context, opener) = start().await;
    let key = if cfg!(target_os = "macos") {
        "Meta"
    } else {
        "Control"
    };
    let held = HeldKey::parse(key, 0).unwrap();
    context.key_down(&opener, &held).await.unwrap();
    let link = context.locate(&opener, "#link").await.unwrap().unwrap();
    context.click(&opener, &link.r#ref).await.unwrap();
    context.key_up(&opener, &held).await.unwrap();
    assert_eq!(tabs(&chromium, &context, 2).await.len(), 2);
}

#[tokio::test]
async fn an_agents_key_held_with_a_tap_opens_a_tab_too() {
    let (chromium, context, opener) = start().await;
    let touch = DeviceEmulation {
        touch: Some(Touch::On),
        user_agent: None,
    };
    context.emulate_device(&opener, None, touch).await.unwrap();
    let link = context.locate(&opener, "#link").await.unwrap().unwrap();
    let platform = if cfg!(target_os = "macos") {
        "Meta"
    } else {
        "Control"
    };
    for (known, key) in [(2, platform), (3, "Shift")] {
        let held = HeldKey::parse(key, 0).unwrap();
        context.key_down(&opener, &held).await.unwrap();
        context.click(&opener, &link.r#ref).await.unwrap();
        context.key_up(&opener, &held).await.unwrap();
        let tabs = tabs(&chromium, &context, known).await;
        let made = tabs.last().unwrap();
        let info = context.tab_info(made).await.unwrap();
        assert_eq!(info.opener.as_ref(), Some(&opener));
        let behind = context.opened_behind(made).await.unwrap();
        assert_eq!(behind, key == platform, "{key}");
        let touch = read(&context, made, "String(navigator.maxTouchPoints)").await;
        assert_eq!(touch, "0", "a tab the page opens has no overrides");
    }
}
