//! A tab whose page is stuck in a script (#687, #699).

use std::time::Duration;

use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{
    Area, Context, DriveInput, Engine, EngineError, SetupItem, SetupScript, TabId, checking_start,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{Instant, sleep, timeout};

/// Chromium cannot end this one: it formats the thrown error.
const STUCK: &str = "throw Object.defineProperty(new Error(), 'name', {get() { for (;;) {} }})";
/// As [`STUCK`], once the page's next document waits to take its place.
/// Chromium then holds back the command that crashes the page.
const STUCK_LEAVING: &str = "await new Promise((done) => setTimeout(done, 10));
     location.href = '/next';
     throw Object.defineProperty(new Error(), 'name', {get() { for (;;) {} }})";

async fn context() -> (Chromium, ChromiumContext) {
    let chrome = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        adopt_popups: true,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&chrome, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    (chromium, context)
}

/// Serves pages titled by their path. `/loop` tells `/looping` that its script
/// is about to run for good, which `looping` counts, and `/empty` is no page.
async fn serve() -> (u16, std::sync::Arc<tokio::sync::Semaphore>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let looping = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let loops = looping.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let loops = loops.clone();
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let read = stream.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..read]).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("/");
                let body = match path {
                    "/loop" => "<title>/loop</title><script>onload = () => setTimeout(() => {
                         const request = new XMLHttpRequest();
                         request.open('GET', '/looping', false);
                         request.send();
                         for (;;);
                     }, 100)</script>"
                        .to_owned(),
                    _ => format!(
                        "<title>{path}</title><a href=/popup target=_blank rel=opener>open</a>"
                    ),
                };
                let status = match path {
                    "/empty" => "204 No Content",
                    _ => "200 OK",
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html\r\ncache-control: no-store\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                if path == "/looping" {
                    loops.add_permits(1);
                }
            });
        }
    });
    (port, looping)
}

async fn first_ref(context: &ChromiumContext, tab: &TabId) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    let found = text.split_once("[ref=").unwrap().1;
    found.split_once(']').unwrap().0.to_owned()
}

/// What calls that need the page of `tab` answer. Each takes milliseconds,
/// and without an answer for the page it would wait 30 s.
async fn refusals(context: &ChromiumContext, tab: &TabId, r: &str) -> Vec<EngineError> {
    let script = SetupScript {
        source: "1".into(),
        origin: None,
    };
    let add = SetupChange::Add(SetupItem::Script(script));
    let limit = Duration::from_secs(10);
    let snapshot = async { context.snapshot(tab).await.map(drop) };
    let screenshot = async { context.screenshot(tab, &Area::Viewport).await.map(drop) };
    let setup = async { context.change_setup(tab, add).await.map(drop) };
    let refused = [
        ("snapshot", timeout(limit, snapshot).await),
        ("screenshot", timeout(limit, screenshot).await),
        ("click", timeout(limit, context.click(tab, r)).await),
        ("setup", timeout(limit, setup).await),
    ];
    refused
        .into_iter()
        .map(|(call, reply)| match reply {
            Ok(reply) => reply.expect_err(call),
            Err(_) => panic!("{call} waits"),
        })
        .collect()
}

#[tokio::test]
async fn a_stuck_page_that_a_stream_holds_says_so_and_unloads_after_it() {
    let (_chromium, context) = context().await;
    let (port, _) = serve().await;
    let url = format!("http://127.0.0.1:{port}/first");
    for script in [STUCK, STUCK_LEAVING] {
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let link = first_ref(&context, &tab).await;
        let stream = context.frames(&tab).await.unwrap();
        let held = context
            .run_page_script(&tab, script, Duration::from_secs(1))
            .await
            .unwrap_err()
            .to_string();
        assert!(held.contains("end that"), "{held}");
        for refused in refusals(&context, &tab, &link).await {
            let named = match &refused {
                EngineError::PageCrashed => script == STUCK,
                EngineError::Timeout(why) => {
                    script == STUCK_LEAVING && why.contains("stuck in a script")
                }
                _ => false,
            };
            assert!(named, "{refused:?}");
        }
        context.tab_info(&tab).await.unwrap();
        drop(stream);
        // Without another script call or a navigation.
        let shown = timeout(Duration::from_secs(20), async {
            loop {
                match context.snapshot(&tab).await {
                    Ok(snapshot) => break snapshot,
                    Err(EngineError::PageCrashed | EngineError::Timeout(_)) => {
                        sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .expect("the page stays stuck");
        assert_eq!(shown.url, url);
        context.close_tab(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_popup_of_a_stuck_page_says_so_and_loads_a_page() {
    let (_chromium, context) = context().await;
    let (port, _) = serve().await;
    let url = format!("http://127.0.0.1:{port}/first");
    for script in [STUCK, STUCK_LEAVING] {
        let opener = context.open_tab(Some(&url)).await.unwrap();
        let link = first_ref(&context, &opener).await;
        context.click(&opener, &link).await.unwrap();
        let popup = timeout(Duration::from_secs(20), async {
            loop {
                let tabs = context.list_tabs().await.unwrap();
                let popup = tabs.into_iter().find(|(_, info)| info.title == "/popup");
                if let Some((tab, _)) = popup
                    && !context.loading(&tab).await.unwrap()
                {
                    break tab;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("no popup");
        let link = first_ref(&context, &popup).await;
        let unloaded = context
            .run_page_script(&opener, script, Duration::from_secs(1))
            .await
            .unwrap_err()
            .to_string();
        assert!(unloaded.contains("loads it again"), "{unloaded}");
        for refused in refusals(&context, &popup, &link).await {
            assert!(matches!(refused, EngineError::PageCrashed), "{refused:?}");
        }
        for tab in [popup, opener] {
            context.navigate(&tab, &url).await.unwrap();
            assert_eq!(context.snapshot(&tab).await.unwrap().url, url);
            context.close_tab(&tab).await.unwrap();
        }
    }
}

/// Opens `/loop` and returns once its script never ends.
async fn open_loop(
    context: &ChromiumContext,
    port: u16,
    looping: &tokio::sync::Semaphore,
) -> TabId {
    let url = format!("http://127.0.0.1:{port}/loop");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    timeout(Duration::from_secs(20), looping.acquire())
        .await
        .expect("the page's script runs")
        .unwrap()
        .forget();
    tab
}

async fn until_title(context: &ChromiumContext, tab: &TabId, expected: &str) {
    timeout(Duration::from_secs(20), async {
        while context.tab_info(tab).await.unwrap().title != expected {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{expected} does not show"));
}

/// Another site has its own renderer. The same one gets that of the page.
#[tokio::test]
async fn a_page_stuck_in_its_own_script_gives_way_to_another() {
    let (_chromium, context) = context().await;
    let (port, looping) = serve().await;
    for host in ["127.0.0.1", "localhost"] {
        let next = format!("http://{host}:{port}/next");
        let tab = open_loop(&context, port, &looping).await;
        context.navigate(&tab, &next).await.unwrap();
        assert_eq!(context.tab_info(&tab).await.unwrap().url, next);
        assert_eq!(context.snapshot(&tab).await.unwrap().url, next);

        let tab = open_loop(&context, port, &looping).await;
        let address = DriveInput::Navigate(next);
        context.drive(&tab, &address).await.unwrap();
        until_title(&context, &tab, "/next").await;
        context.snapshot(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_page_stuck_in_its_own_script_loads_again_and_goes_back() {
    let (_chromium, context) = context().await;
    let (port, looping) = serve().await;
    let first = format!("http://127.0.0.1:{port}/first");
    let stuck = format!("http://127.0.0.1:{port}/loop");
    let runs = async || {
        let run = timeout(Duration::from_secs(20), looping.acquire()).await;
        run.expect("the page's script runs").unwrap().forget();
    };
    let tab = context.open_tab(Some(&first)).await.unwrap();
    context.navigate(&tab, &stuck).await.unwrap();
    runs().await;
    context.reload(&tab).await.unwrap();
    runs().await;
    context.drive(&tab, &DriveInput::Reload).await.unwrap();
    runs().await;
    context.back(&tab).await.unwrap();
    until_title(&context, &tab, "/first").await;
    context.forward(&tab).await.unwrap();
    runs().await;
    context.drive(&tab, &DriveInput::Back).await.unwrap();
    until_title(&context, &tab, "/first").await;
}

#[tokio::test]
async fn a_stuck_page_that_stays_can_be_used_again() {
    let (_chromium, context) = context().await;
    let (port, looping) = serve().await;
    let tab = open_loop(&context, port, &looping).await;
    let empty = format!("http://127.0.0.1:{port}/empty");
    let stays = context.navigate(&tab, &empty).await;
    assert!(
        matches!(stays, Err(EngineError::NavigationFailed(_))),
        "{stays:?}"
    );
    let shown = context.snapshot(&tab).await.unwrap().url;
    assert!(shown.ends_with("/loop"), "{shown}");
}

/// The wait for the page can outlast the agent's control of the tab.
#[tokio::test]
async fn a_takeover_while_a_stuck_page_is_asked_keeps_it() {
    let (_chromium, context) = context().await;
    let (port, looping) = serve().await;
    let tab = open_loop(&context, port, &looping).await;
    let taken = Instant::now() + Duration::from_millis(300);
    let check = move || match Instant::now() < taken {
        true => Ok(()),
        false => Err(EngineError::UnderHumanControl("taken".into())),
    };
    let next = format!("http://127.0.0.1:{port}/next");
    let refused = checking_start(check, context.navigate(&tab, &next)).await;
    assert!(
        matches!(refused, Err(EngineError::UnderHumanControl(_))),
        "{refused:?}"
    );
    let asked = context
        .run_page_script(&tab, "1", Duration::from_millis(200))
        .await;
    // Its script was not ended either.
    assert!(matches!(asked, Err(EngineError::Timeout(_))), "{asked:?}");
    assert!(context.tab_info(&tab).await.unwrap().url.ends_with("/loop"));
}
