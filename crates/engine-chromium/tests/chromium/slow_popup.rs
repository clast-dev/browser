//! #801: a page opens a tab whose server is slow to answer.

use std::time::{Duration, Instant};

use clast_browser_engine::{
    Context, DriveInput, Engine, EngineError, TabEvent, TabEventKind, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};

/// Chromium gets this long for the reply to a command.
const DEADLINE: Duration = Duration::from_secs(1);

/// Serves a page that is one link to `/late`, and that once `answer` is true.
/// Chromium asks for one address once at a time, so each click has its own.
async fn serve(answer: watch::Receiver<bool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut answer = answer.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let body = if request[..read].starts_with(b"GET /late?") {
                    let _ = answer.wait_for(|answers| *answers).await;
                    "<title>late</title><input type=password value=hunter2>"
                } else if request[..read].starts_with(b"GET /closes ") {
                    "<script>setTimeout(() => window.close(), 300)</script>"
                } else if request[..read].starts_with(b"GET /opens ") {
                    "<body style='position:fixed;inset:0' onclick=\"window.open('/closes');
                        setTimeout(() => {
                            for (let i = 0; i < 5000; i++) console.log(i) }, 1000)\">"
                } else if request[..read].starts_with(b"GET /noisy ") {
                    // More messages than the events on their way may be.
                    "<a href=/ onclick='this.href=`/late?`; setTimeout(() => {
                        for (let i = 0; i < 5000; i++) console.log(i) }, 40)' target=_blank \
                        style='position:fixed;inset:0'>open</a>"
                } else {
                    "<a href=/ onclick='this.href=`/late?${Math.random()}`' target=_blank \
                        style='position:fixed;inset:0'>open</a>"
                };
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                let page = format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });
    origin
}

async fn start(call_timeout: Duration) -> (Chromium, ChromiumContext, watch::Sender<bool>, String) {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        adopt_popups: true,
        call_timeout,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let (answer, waits) = watch::channel(false);
    (chromium, context, answer, serve(waits).await)
}

/// Clicks the link in `opener`, and answers the tab it opens.
async fn open(
    context: &ChromiumContext,
    opener: &TabId,
    events: &mut broadcast::Receiver<TabEvent>,
) -> TabId {
    let click = DriveInput::Click {
        at: [40., 40.],
        count: 1,
        extend: false,
    };
    context.drive(opener, &click).await.unwrap();
    let opened = async {
        loop {
            let TabEvent { tab, kind } = events.recv().await.unwrap();
            if kind == TabEventKind::Opened {
                return tab;
            }
        }
    };
    let opened = tokio::time::timeout(Duration::from_secs(5), opened);
    opened.await.expect("a tab before the server answers")
}

#[tokio::test]
async fn a_popup_is_a_tab_before_its_server_answers_and_works_after() {
    let (_chromium, context, answer, origin) = start(DEADLINE).await;
    let opener = context.open_tab(Some(&origin)).await.unwrap();
    let mut events = context.events().unwrap();
    let stopped = open(&context, &opener, &mut events).await;
    let late = open(&context, &opener, &mut events).await;
    tokio::time::sleep(DEADLINE * 2).await;
    let listed = context.list_tabs().await.unwrap();
    let listed: Vec<_> = listed.into_iter().map(|(tab, _)| tab).collect();
    assert_eq!(listed, [opener.clone(), stopped.clone(), late.clone()]);
    for tab in [&stopped, &late] {
        assert!(context.loading(tab).await.unwrap());
        let info = context.tab_info(tab).await.unwrap();
        assert_eq!(info.opener.as_ref(), Some(&opener));
    }

    let frozen = context.freeze_idle(Duration::ZERO).await.unwrap();
    assert!(!frozen.contains(&stopped) && !frozen.contains(&late));
    context.stop(&stopped).await.unwrap();
    let ended = async {
        while context.loading(&stopped).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(5), ended);
    ended.await.expect("the stopped tab loads no more");

    answer.send_replace(true);
    let shown = async {
        while context.tab_info(&late).await.unwrap().title != "late" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let shown = tokio::time::timeout(Duration::from_secs(5), shown);
    shown.await.expect("the page shows once it came");
    let text = context.snapshot(&late).await.unwrap().text;
    assert!(
        text.contains("[secret]") && !text.contains("hunter2"),
        "{text}"
    );
}

#[tokio::test]
async fn a_popup_of_a_silent_server_makes_room_and_keeps_its_address() {
    let (_chromium, context, _answer, origin) = start(DEADLINE).await;
    let opener = context.open_tab(Some(&origin)).await.unwrap();
    let mut events = context.events().unwrap();
    let late = open(&context, &opener, &mut events).await;
    context.close_tab(&opener).await.unwrap();
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let began = Instant::now();
    context.open_tab(None).await.unwrap();
    assert!(began.elapsed() < DEADLINE, "the page is asked nothing");
    let info = context.tab_info(&late).await.unwrap();
    assert!(
        info.url.starts_with(&format!("{origin}/late?")),
        "{}",
        info.url
    );
}

#[tokio::test]
async fn a_stopped_first_page_leaves_a_blank_tab_that_unloads_and_returns() {
    let (_chromium, context, _answer, origin) = start(DEADLINE).await;
    let opener = context.open_tab(Some(&origin)).await.unwrap();
    let mut events = context.events().unwrap();
    let late = open(&context, &opener, &mut events).await;
    context.stop(&late).await.unwrap();
    let stopped = async {
        while context.loading(&late).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let stopped = tokio::time::timeout(Duration::from_secs(5), stopped);
    stopped.await.expect("the stopped tab loads no more");
    // What Chromium held back comes with the stop.
    tokio::time::sleep(DEADLINE).await;
    let unloaded = context.unload_idle(Duration::ZERO).await.unwrap();
    assert!(unloaded.contains(&late));
    context.snapshot(&late).await.unwrap();
}

#[tokio::test]
async fn many_silent_popups_wait_together() {
    let (_chromium, context, _answer, origin) = start(DEADLINE).await;
    let opener = context.open_tab(Some(&origin)).await.unwrap();
    let click = DriveInput::Click {
        at: [40., 40.],
        count: 1,
        extend: false,
    };
    for _ in 0..12 {
        context.drive(&opener, &click).await.unwrap();
    }
    let began = Instant::now();
    context.settle_popups().await.unwrap();
    assert_eq!(context.tab_ids().await.len(), 13);
    // One wait each would be three seconds.
    assert!(began.elapsed() < Duration::from_secs(2));
}

/// The blank page under a stopped first one never painted: a picture of it at
/// its new size may never come, and must not keep the tab from another stream.
#[tokio::test]
async fn a_stopped_first_page_can_be_left_and_shown_again() {
    let patient = LaunchOptions::default().call_timeout;
    let (_chromium, context, _answer, origin) = start(patient).await;
    let opener = context.open_tab(Some(&origin)).await.unwrap();
    let mut events = context.events().unwrap();
    let late = open(&context, &opener, &mut events).await;
    let frames = context.frames(&late).await.unwrap();
    // The new size waits for the page, so it comes with the stop.
    let (shown, stopped) = tokio::join!(context.set_view(&late, [700., 500.], 1.), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        context.stop(&late).await
    });
    shown.and(stopped).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(frames);
    let again = async {
        while let Err(error) = context.frames(&late).await {
            assert!(matches!(error, EngineError::Busy(_)), "{error}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    // As long as the window tries.
    let again = tokio::time::timeout(Duration::from_secs(2), again);
    again.await.expect("the stream before has ended");
}

#[tokio::test]
async fn a_noisy_page_keeps_no_new_tab_waiting() {
    let (_chromium, context, _answer, origin) = start(DEADLINE * 5).await;
    let noisy = format!("{origin}/noisy");
    let opener = context.open_tab(Some(&noisy)).await.unwrap();
    let click = DriveInput::Click {
        at: [40., 40.],
        count: 1,
        extend: false,
    };
    context.drive(&opener, &click).await.unwrap();
    // While the popup's setup waits and the messages come.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let tab = context.open_tab(Some(&origin)).await.unwrap();
        context.snapshot(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_tab_that_closes_itself_beside_a_noisy_page_goes() {
    let (_chromium, context, _answer, origin) = start(DEADLINE * 5).await;
    let opens = format!("{origin}/opens");
    let opener = context.open_tab(Some(&opens)).await.unwrap();
    let mut events = context.events().unwrap();
    let closes = open(&context, &opener, &mut events).await;
    let there = format!("{origin}/closes");
    while context.tab_info(&closes).await.unwrap().url != there {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Nobody here hears the close before the messages push it out.
    std::thread::sleep(Duration::from_secs(2));
    let gone = async {
        while context.tab_ids().await.contains(&closes) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(5), gone);
    gone.await.expect("the closed tab is no tab any more");
}
