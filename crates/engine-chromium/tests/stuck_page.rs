//! A tab whose page is stuck in a script (#687, #699).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{
    Area, Context, DriveInput, Engine, EngineError, NetworkConditions, NetworkState, SetupItem,
    SetupScript, TabId, checking_start,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};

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

struct Pages {
    port: u16,
    /// A permit each time the script of `/loop` is about to run for good, or
    /// a page waits for `/held`.
    busy: Arc<Semaphore>,
    /// Takes a permit to answer `/held`.
    answer: Arc<Semaphore>,
}

impl Pages {
    fn at(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Returns once a page is busy.
    async fn is_busy(&self) {
        let busy = timeout(Duration::from_secs(20), self.busy.acquire()).await;
        busy.expect("no page gets busy").unwrap().forget();
    }
}

/// The body of a script that asks for `path` and waits for the answer.
fn ask(path: &str) -> String {
    format!(
        "const request = new XMLHttpRequest();
         request.open('GET', '{path}', false);
         request.send();"
    )
}

/// Serves pages titled by their path. The script of `/loop` never ends, nor
/// can Chromium end that of `/stuck`. `/loading` never finishes loading, and
/// `/empty` is no page.
async fn serve() -> Pages {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pages = Pages {
        port: listener.local_addr().unwrap().port(),
        busy: Arc::new(Semaphore::new(0)),
        answer: Arc::new(Semaphore::new(0)),
    };
    let (busy, answer) = (pages.busy.clone(), pages.answer.clone());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (busy, answer) = (busy.clone(), answer.clone());
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let read = stream.read(&mut head).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..read]).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("/");
                let script = match path {
                    "/loop" => format!("{} for (;;);", ask("/looping")),
                    "/stuck" => format!("{} {STUCK}", ask("/looping")),
                    _ => String::new(),
                };
                let rest = match path {
                    "/loading" => "<img src=/never>",
                    _ => "",
                };
                let body = format!(
                    "<title>{path}</title>{rest}<a href=/popup target=_blank rel=opener>open</a>
                     <script>onload = () => setTimeout(() => {{ {script} }}, 100)</script>"
                );
                let status = match path {
                    "/empty" => "204 No Content",
                    _ => "200 OK",
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html\r\ncache-control: no-store\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                if path == "/never" {
                    return std::future::pending().await;
                }
                if path == "/held" {
                    busy.add_permits(1);
                    answer.acquire().await.unwrap().forget();
                }
                let _ = stream.write_all(reply.as_bytes()).await;
                if path == "/looping" {
                    busy.add_permits(1);
                }
            });
        }
    });
    pages
}

async fn first_ref(context: &ChromiumContext, tab: &TabId) -> String {
    let text = context.snapshot(tab).await.unwrap().text;
    let found = text.split_once("[ref=").unwrap().1;
    found.split_once(']').unwrap().0.to_owned()
}

/// What `call` fails with, within a second. It takes milliseconds, but another
/// program can hold a busy machine up for longer, so it gets five tries.
async fn refused_at_once<T>(
    name: &str,
    call: impl AsyncFn() -> Result<T, EngineError>,
) -> EngineError {
    for _ in 0..5 {
        match timeout(Duration::from_secs(1), call()).await {
            Ok(Ok(_)) => panic!("{name} works"),
            Ok(Err(refused)) => return refused,
            Err(_) => {}
        }
    }
    panic!("{name} waits");
}

/// What calls that need the page of `tab` answer.
async fn refusals(context: &ChromiumContext, tab: &TabId, r: &str) -> [EngineError; 4] {
    let script = SetupScript {
        source: "1".into(),
        origin: None,
    };
    let add = || SetupChange::Add(SetupItem::Script(script.clone()));
    let viewport = Area::Viewport;
    [
        refused_at_once("snapshot", async || context.snapshot(tab).await).await,
        refused_at_once("screenshot", async || {
            context.screenshot(tab, &viewport).await
        })
        .await,
        refused_at_once("click", async || context.click(tab, r).await).await,
        refused_at_once("setup", async || context.change_setup(tab, add()).await).await,
    ]
}

/// Whether `refused` says what became of the page. A page Chromium could crash
/// says so, at once on Linux: elsewhere the system can hold the report up.
fn names_it(refused: &EngineError, crashes: bool) -> bool {
    match refused {
        EngineError::PageCrashed => crashes,
        EngineError::Timeout(why) => {
            why.contains("stuck in a script") && !(crashes && cfg!(target_os = "linux"))
        }
        _ => false,
    }
}

enum Hold {
    Stream,
    Recording,
    Trace,
}

/// Leaves a page that `hold` keeps loaded stuck in `script`.
async fn held_page_says_so_and_unloads_after(hold: Hold, script: &str) {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let url = pages.at("/first");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let link = first_ref(&context, &tab).await;
    let mut stream = None;
    match hold {
        Hold::Stream => stream = Some(context.frames(&tab).await.unwrap()),
        Hold::Recording => context.record_start(&tab, &out).await.unwrap(),
        Hold::Trace => context.trace_start(&tab).await.unwrap(),
    }
    let held = context
        .run_page_script(&tab, script, Duration::from_secs(1))
        .await
        .unwrap_err()
        .to_string();
    assert!(held.contains("end that"), "{held}");
    for refused in refusals(&context, &tab, &link).await {
        assert!(names_it(&refused, script == STUCK), "{refused:?}");
    }
    context.tab_info(&tab).await.unwrap();
    match hold {
        Hold::Stream => drop(stream),
        // What it made of the page is not the matter here.
        Hold::Recording => drop(context.record_stop(&tab).await),
        Hold::Trace => drop(context.trace_stop(&tab, &out).await),
    }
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
}

#[tokio::test]
async fn a_stuck_page_that_a_stream_holds_says_so_and_unloads_after_it() {
    held_page_says_so_and_unloads_after(Hold::Stream, STUCK).await;
}

#[tokio::test]
async fn a_stuck_page_that_was_leaving_says_so_and_unloads_after_a_stream() {
    held_page_says_so_and_unloads_after(Hold::Stream, STUCK_LEAVING).await;
}

#[tokio::test]
async fn a_stuck_page_unloads_after_its_recording() {
    held_page_says_so_and_unloads_after(Hold::Recording, STUCK_LEAVING).await;
}

#[tokio::test]
async fn a_stuck_page_unloads_after_its_trace() {
    held_page_says_so_and_unloads_after(Hold::Trace, STUCK_LEAVING).await;
}

#[tokio::test]
async fn a_stuck_page_unloaded_to_make_room_loads_again() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let url = pages.at("/first");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let stream = context.frames(&tab).await.unwrap();
    context
        .run_page_script(&tab, STUCK_LEAVING, Duration::from_secs(1))
        .await
        .unwrap_err();
    context.set_max_loaded_tabs(Some(1)).unwrap();
    drop(stream);
    let opened = timeout(Duration::from_secs(20), async {
        loop {
            match context.open_tab(None).await {
                Err(EngineError::OverBudget(_)) => sleep(Duration::from_millis(5)).await,
                opened => break opened,
            }
        }
    });
    opened.await.expect("no room").unwrap();
    assert_eq!(context.snapshot(&tab).await.unwrap().url, url);
}

/// #623: a page that takes no network keeps the one it was on once it is back.
#[tokio::test]
async fn a_stuck_page_takes_no_other_network() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let url = pages.at("/first");
    let tab = context.open_tab(Some(&url)).await.unwrap();
    let stream = context.frames(&tab).await.unwrap();
    context
        .run_page_script(&tab, STUCK_LEAVING, Duration::from_secs(1))
        .await
        .unwrap_err();
    let offline = NetworkConditions {
        state: NetworkState::Offline,
        ..Default::default()
    };
    let refused = context.emulate_network(&tab, offline).await;
    assert!(
        matches!(refused, Err(EngineError::Timeout(_))),
        "{refused:?}"
    );
    drop(stream);
    let loaded = timeout(Duration::from_secs(20), async {
        while context.navigate(&tab, &url).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    });
    loaded.await.expect("the tab went offline");
}

/// Opens `/first` and its popup.
async fn open_popup(context: &ChromiumContext, pages: &Pages) -> [TabId; 2] {
    let opener = context.open_tab(Some(&pages.at("/first"))).await.unwrap();
    let link = first_ref(context, &opener).await;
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
    });
    [opener, popup.await.expect("no popup")]
}

#[tokio::test]
async fn a_popup_of_a_stuck_page_says_so_and_loads_a_page() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let url = pages.at("/first");
    for script in [STUCK, STUCK_LEAVING] {
        let [opener, popup] = open_popup(&context, &pages).await;
        let link = first_ref(&context, &popup).await;
        let unloaded = context
            .run_page_script(&opener, script, Duration::from_secs(1))
            .await
            .unwrap_err()
            .to_string();
        assert!(unloaded.contains("loads it again"), "{unloaded}");
        for refused in refusals(&context, &popup, &link).await {
            assert!(names_it(&refused, true), "{refused:?}");
        }
        for tab in [popup, opener] {
            timeout(Duration::from_secs(20), async {
                while let Err(refused) = context.navigate(&tab, &url).await {
                    assert!(names_it(&refused, true), "{refused:?}");
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the tab loads no page");
            assert_eq!(context.snapshot(&tab).await.unwrap().url, url);
            context.close_tab(&tab).await.unwrap();
        }
    }
}

/// Loaded again, a popup has a renderer of its own, and can be busy there.
#[tokio::test]
async fn a_popup_with_its_own_renderer_outlives_the_stuck_page() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let [opener, popup] = open_popup(&context, &pages).await;
    // The opener stays: it got the click.
    let unloaded = context.unload_idle(Duration::ZERO).await.unwrap();
    assert_eq!(unloaded, std::slice::from_ref(&popup));
    let busy = format!("setTimeout(() => {{ {} }})", ask("/held"));
    context
        .run_page_script(&popup, &busy, Duration::from_secs(20))
        .await
        .unwrap();
    pages.is_busy().await;
    let opened_by = context.tab_info(&popup).await.unwrap().opener;
    assert_eq!(opened_by.as_ref(), Some(&opener));
    context
        .run_page_script(&opener, STUCK_LEAVING, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(!context.crashed(&popup).await.unwrap());
    pages.answer.add_permits(1);
    context.snapshot(&popup).await.unwrap();
}

/// Opens `path` and returns once its script never ends.
async fn open_busy(context: &ChromiumContext, pages: &Pages, path: &str) -> TabId {
    let tab = context.open_tab(Some(&pages.at(path))).await.unwrap();
    pages.is_busy().await;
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
    let pages = serve().await;
    for host in ["127.0.0.1", "localhost"] {
        let next = format!("http://{host}:{}/next", pages.port);
        let tab = open_busy(&context, &pages, "/loop").await;
        context.navigate(&tab, &next).await.unwrap();
        assert_eq!(context.tab_info(&tab).await.unwrap().url, next);
        assert_eq!(context.snapshot(&tab).await.unwrap().url, next);

        let tab = open_busy(&context, &pages, "/loop").await;
        let address = DriveInput::Navigate(next);
        context.drive(&tab, &address).await.unwrap();
        until_title(&context, &tab, "/next").await;
        context.snapshot(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_page_stuck_in_its_own_script_loads_again_and_goes_back() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let tab = context.open_tab(Some(&pages.at("/first"))).await.unwrap();
    context.navigate(&tab, &pages.at("/loop")).await.unwrap();
    pages.is_busy().await;
    context.reload(&tab).await.unwrap();
    pages.is_busy().await;
    context.drive(&tab, &DriveInput::Reload).await.unwrap();
    pages.is_busy().await;
    context.back(&tab).await.unwrap();
    until_title(&context, &tab, "/first").await;
    context.forward(&tab).await.unwrap();
    pages.is_busy().await;
    context.drive(&tab, &DriveInput::Back).await.unwrap();
    until_title(&context, &tab, "/first").await;
}

/// The script is not sent while the page is busy, so nothing it does frees it.
#[tokio::test]
async fn a_page_script_that_waits_for_a_stuck_page_holds_no_navigation_up() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let tab = open_busy(&context, &pages, "/loop").await;
    let script = context.run_page_script(&tab, "1", Duration::from_secs(20));
    let load = async {
        sleep(Duration::from_millis(200)).await;
        context.navigate(&tab, &pages.at("/next")).await
    };
    let (_, loaded) = tokio::join!(script, load);
    loaded.unwrap();
    until_title(&context, &tab, "/next").await;
}

/// The address says so if the server answers soon, else the next call.
#[tokio::test]
async fn an_address_on_a_page_nothing_frees_says_why() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    for path in ["/next", "/held"] {
        let tab = open_busy(&context, &pages, "/stuck").await;
        let address = DriveInput::Navigate(pages.at(path));
        let refused = match context.drive(&tab, &address).await {
            Err(refused) => refused,
            Ok(_) => {
                pages.answer.add_permits(usize::from(path == "/held"));
                let next = timeout(Duration::from_secs(20), context.snapshot(&tab)).await;
                next.expect("a call waits").unwrap_err()
            }
        };
        assert!(
            matches!(&refused, EngineError::Timeout(why) if why.contains("close the tab")),
            "{path}: {refused:?}"
        );
        context.tab_info(&tab).await.unwrap();
        context.close_tab(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_stuck_page_that_stays_can_be_used_again() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let tab = open_busy(&context, &pages, "/loop").await;
    let stays = context.navigate(&tab, &pages.at("/empty")).await;
    assert!(
        matches!(stays, Err(EngineError::NavigationFailed(_))),
        "{stays:?}"
    );
    assert_eq!(context.snapshot(&tab).await.unwrap().url, pages.at("/loop"));
}

/// Navigates `tab` as an agent that loses it to a person once `taken` is done.
async fn navigate_until(
    context: &ChromiumContext,
    tab: &TabId,
    url: &str,
    taken: impl Future<Output = ()>,
) -> EngineError {
    let lost = Arc::new(AtomicBool::new(false));
    let seen = lost.clone();
    let check = move || match seen.load(Ordering::Relaxed) {
        false => Ok(()),
        true => Err(EngineError::UnderHumanControl("taken".into())),
    };
    let take = async {
        sleep(Duration::from_millis(200)).await;
        lost.store(true, Ordering::Relaxed);
        taken.await;
    };
    let navigate = checking_start(check, context.navigate(tab, url));
    tokio::join!(navigate, take).0.unwrap_err()
}

/// #772, #811: a load waits for room before an unloaded tab gets its page
/// back, and making that page takes a moment.
#[tokio::test]
async fn a_takeover_before_an_unloaded_tab_has_its_page_keeps_it_unloaded() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = context.open_tab(Some(&pages.at("/first"))).await.unwrap();
    let _other = context.open_tab(None).await.unwrap();
    let next = pages.at("/next");
    // The person takes the tab once the call waits, or while the page is
    // made. A navigation asks before that too, a reload does not.
    for (navigates, passes) in [(true, 1), (true, 2), (false, 0), (false, 1)] {
        let asked = AtomicUsize::new(0);
        let check = move || match asked.fetch_add(1, Ordering::Relaxed) < passes {
            true => Ok(()),
            false => Err(EngineError::UnderHumanControl("taken".into())),
        };
        let change = async {
            match navigates {
                true => context.navigate(&tab, &next).await,
                false => context.reload(&tab).await,
            }
        };
        let refused = checking_start(check, change).await.unwrap_err();
        assert!(
            matches!(refused, EngineError::UnderHumanControl(_)),
            "{refused:?}"
        );
        // A page made for nothing counts until it is closed.
        let unloaded = async {
            while context.usage().await.unwrap().loaded_tabs != 0 {
                sleep(Duration::from_millis(20)).await;
            }
        };
        let unloaded = timeout(Duration::from_secs(10), unloaded).await;
        unloaded.expect("the tab stays unloaded");
        let first = pages.at("/first");
        assert_eq!(context.tab_info(&tab).await.unwrap().url, first);
    }
    let first = context.snapshot(&tab).await.unwrap();
    assert_eq!(first.url, pages.at("/first"));
}

/// The wait for the page can outlast the agent's control of the tab.
#[tokio::test]
async fn a_takeover_while_a_busy_page_is_asked_keeps_it() {
    let (_chromium, context) = context().await;
    let pages = serve().await;
    let next = pages.at("/next");
    // One that never answers: its script is not ended either.
    let tab = open_busy(&context, &pages, "/loop").await;
    let refused = navigate_until(&context, &tab, &next, async {}).await;
    assert!(
        matches!(refused, EngineError::UnderHumanControl(_)),
        "{refused:?}"
    );
    let asked = context
        .run_page_script(&tab, "1", Duration::from_millis(200))
        .await;
    assert!(matches!(asked, Err(EngineError::Timeout(_))), "{asked:?}");
    assert_eq!(context.tab_info(&tab).await.unwrap().url, pages.at("/loop"));

    // One that answers after the person took the tab. What it still loads is
    // not the agent's to stop.
    let loading = pages.at("/loading");
    let tab = context.open_tab(None).await.unwrap();
    let address = DriveInput::Navigate(loading.clone());
    context.drive(&tab, &address).await.unwrap();
    until_title(&context, &tab, "/loading").await;
    let busy = format!("setTimeout(() => {{ {} }})", ask("/held"));
    context
        .run_page_script(&tab, &busy, Duration::from_secs(20))
        .await
        .unwrap();
    pages.is_busy().await;
    let answers = async { pages.answer.add_permits(1) };
    let refused = navigate_until(&context, &tab, &next, answers).await;
    assert!(
        matches!(refused, EngineError::UnderHumanControl(_)),
        "{refused:?}"
    );
    // Answered after a stop, had one been sent.
    assert_eq!(context.snapshot(&tab).await.unwrap().url, loading);
    assert!(context.loading(&tab).await.unwrap(), "its load was stopped");
}
