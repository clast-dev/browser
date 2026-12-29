//! #623: a tab goes offline or on a slow connection and back, with its frames
//! and workers and without any other tab.

use std::time::Duration;

use clast_browser_engine::request_rules::RuleChange;
use clast_browser_engine::{
    Context, Engine, EngineError, NetworkConditions, NetworkState, PageScriptValue, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Bytes that `/data` answers with.
const DATA: usize = 50_000;

/// `ask` fetches past any cache and tells whether the browser says it is
/// online, how much came and how many milliseconds that took.
const ASK: &str = "const ask = async (path = '/data', options = {}) => {
        const from = performance.now();
        const got = await fetch(path + '?' + Math.random(), { cache: 'no-store', ...options })
            .then((r) => r.text()).then((t) => t.length, () => 'failed');
        return [navigator.onLine, got, performance.now() - from];
    };";

/// Each part of the page asks when told to, and once as it starts.
const PAGE: &str = "<title>page</title><script>
    const events = [];
    for (const name of ['offline', 'online']) addEventListener(name, () => events.push(name));
    const answer = (target) => new Promise((done) =>
        target.addEventListener('message', (e) => done(e.data), { once: true }));
    const worker = new Worker('/worker.js');
    const first = { worker: answer(worker), frame: answer(window) };
    const all = async () => {
        await Promise.all([first.worker, first.frame]);
        const said = Promise.all([ask(), answer(worker), answer(window)]);
        worker.postMessage(0);
        frames[0].postMessage(0, '*');
        const [page, w, frame] = await said;
        return { page, worker: w, frame };
    };
    const started = async () => ({ worker: await first.worker, frame: await first.frame });
    </script>";

async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut part = [0; 16384];
                let path = loop {
                    let Ok(n @ 1..) = stream.read(&mut part).await else {
                        return;
                    };
                    bytes.extend_from_slice(&part[..n]);
                    let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let mut lines = head.lines();
                    let length = lines.find_map(|l| l.strip_prefix("content-length: "));
                    if body.len() >= length.map_or(0, |l| l.parse().unwrap()) {
                        break head.split([' ', '?']).nth(1).unwrap().to_owned();
                    }
                };
                let (kind, body) = match path.as_str() {
                    "/data" => ("text/plain", "x".repeat(DATA)),
                    "/worker.js" => (
                        "text/javascript",
                        format!("{ASK} onmessage = async () => postMessage(await ask()); onmessage()"),
                    ),
                    // Asks the network itself for `/through`.
                    "/service.js" => (
                        "text/javascript",
                        "onactivate = (e) => e.waitUntil(clients.claim());
                         onfetch = (e) => { if (e.request.url.includes('/through'))
                             e.respondWith(fetch('/data?' + Math.random(), { cache: 'no-store' })
                                 .catch(() => new Response('kept'))) }"
                            .to_owned(),
                    ),
                    "/frame" => (
                        "text/html",
                        format!(
                            "<script>{ASK} onmessage = async () => parent.postMessage(await ask(), '*');
                             onmessage()</script>"
                        ),
                    ),
                    _ => (
                        "text/html",
                        format!(
                            "<script>{ASK}</script>{PAGE}\
                             <iframe src='http://localhost:{port}/frame'></iframe>"
                        ),
                    ),
                };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    port
}

const OFFLINE: NetworkConditions = NetworkConditions {
    state: NetworkState::Offline,
    latency_ms: None,
    download_kbps: None,
    upload_kbps: None,
};
const ONLINE: NetworkConditions = NetworkConditions {
    state: NetworkState::Online,
    ..OFFLINE
};

fn slow(latency_ms: Option<u32>, download: Option<u32>, upload: Option<u32>) -> NetworkConditions {
    NetworkConditions {
        state: NetworkState::Slow,
        latency_ms,
        download_kbps: download,
        upload_kbps: upload,
    }
}

struct Browser {
    chromium: Chromium,
    context: ChromiumContext,
    port: u16,
}

impl Browser {
    /// Frames of another site have a renderer of their own in it.
    async fn start() -> Self {
        let chrome = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()));
        let options = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            isolate_sites: true,
            ..Default::default()
        };
        let chrome = chrome.await.unwrap().unwrap();
        let chromium = Chromium::launch(&chrome, &options).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let port = serve().await;
        Self {
            chromium,
            context,
            port,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    async fn open(&self) -> TabId {
        self.context.open_tab(Some(&self.url())).await.unwrap()
    }

    async fn put(&self, tab: &TabId, conditions: NetworkConditions) {
        self.context.emulate_network(tab, conditions).await.unwrap();
    }

    async fn run(&self, tab: &TabId, source: &str) -> Value {
        let limit = Duration::from_secs(20);
        let ran = self.context.run_page_script(tab, source, limit).await;
        match ran.unwrap().1 {
            PageScriptValue::Returned(value) => value,
            other => panic!("{source}: {other:?}"),
        }
    }

    /// `ask` takes less than `most` milliseconds, which a loaded machine may
    /// need a few tries for. A limit would hold each of them up.
    async fn is_fast(&self, tab: &TabId, ask: &str, most: f64) {
        let mut took = Vec::new();
        for _ in 0..10 {
            took.push(millis(&self.run(tab, ask).await));
            if took.last().is_some_and(|last| *last < most) {
                return;
            }
        }
        panic!("{ask} took {took:?}");
    }

    /// The page, its worker and its frame each get `got`. The first two say
    /// `online`, and the frame of another site always that it is.
    async fn all_say(&self, tab: &TabId, online: bool, got: Value) {
        let said = self.run(tab, "await all()").await;
        for (part, online) in [("page", online), ("worker", online), ("frame", true)] {
            let expected = [json!(online), got.clone()];
            assert_eq!(said[part].as_array().unwrap()[..2], expected, "{said}");
        }
    }
}

fn millis(asked: &Value) -> f64 {
    assert_eq!(asked[1], DATA, "{asked}");
    asked[2].as_f64().unwrap()
}

#[tokio::test]
async fn a_tab_goes_offline_with_its_frames_and_workers_and_comes_back() {
    let browser = Browser::start().await;
    let (tab, other) = (browser.open().await, browser.open().await);
    browser.all_say(&tab, true, json!(DATA)).await;

    browser.put(&tab, OFFLINE).await;
    browser.all_say(&tab, false, json!("failed")).await;
    assert_eq!(browser.run(&tab, "events").await, json!(["offline"]));
    browser.all_say(&other, true, json!(DATA)).await;
    let gone = browser.context.navigate(&tab, &browser.url()).await;
    let Err(EngineError::NavigationFailed(why)) = gone else {
        panic!("{gone:?}");
    };
    assert!(why.contains("ERR_INTERNET_DISCONNECTED"), "{why}");

    browser.put(&tab, ONLINE).await;
    browser
        .context
        .navigate(&tab, &browser.url())
        .await
        .unwrap();
    browser.all_say(&tab, true, json!(DATA)).await;
    // And without a new page in between.
    browser.put(&tab, OFFLINE).await;
    browser.put(&tab, ONLINE).await;
    browser.all_say(&tab, true, json!(DATA)).await;
    let heard = browser.run(&tab, "events").await;
    assert_eq!(heard, json!(["offline", "online"]));

    // A closed tab leaves nothing behind for the next one.
    browser.put(&tab, OFFLINE).await;
    browser.context.close_tab(&tab).await.unwrap();
    let next = browser.open().await;
    browser.all_say(&next, true, json!(DATA)).await;
}

#[tokio::test]
async fn a_slow_tab_waits_and_transfers_at_its_limits_until_reset() {
    let browser = Browser::start().await;
    let (tab, other) = (browser.open().await, browser.open().await);
    let post = "await ask('/data', { method: 'POST', body: 'y'.repeat(50000) })";
    let plain = millis(&browser.run(&tab, "await ask()").await);

    // 50 kB at 400 kbit/s take a second.
    browser.put(&tab, slow(None, Some(400), None)).await;
    let down = millis(&browser.run(&tab, "await ask()").await);
    assert!(down > plain + 700.0, "{down} after {plain}");
    browser.is_fast(&other, "await ask()", 700.0).await;
    // Each call replaces the last one, and `online` all of them.
    browser.put(&tab, slow(None, None, Some(400))).await;
    let up = millis(&browser.run(&tab, post).await);
    assert!(up > 700.0, "{up}");
    browser.is_fast(&tab, "await ask()", 700.0).await;
    browser.put(&tab, ONLINE).await;
    browser.is_fast(&tab, post, 700.0).await;

    // A new page is slow from the first request of each part.
    browser.put(&tab, slow(Some(400), None, None)).await;
    let from = std::time::Instant::now();
    browser
        .context
        .navigate(&tab, &browser.url())
        .await
        .unwrap();
    assert!(from.elapsed() > Duration::from_millis(390));
    let started = browser.run(&tab, "await started()").await;
    for part in ["worker", "frame"] {
        assert!(millis(&started[part]) > 390.0, "{started}");
    }

    browser.put(&tab, ONLINE).await;
    for part in ["page", "worker", "frame"] {
        let ask = format!("(await all()).{part}");
        browser.is_fast(&tab, &ask, 390.0).await;
    }
}

/// Else a page that works offline only because its service worker still has
/// the network would pass.
#[tokio::test]
async fn a_service_worker_is_offline_with_its_page() {
    let browser = Browser::start().await;
    let tab = browser.open().await;
    let install = "navigator.serviceWorker.register('/service.js');
        await navigator.serviceWorker.ready;
        while (!navigator.serviceWorker.controller) await new Promise((r) => setTimeout(r, 20));
        true";
    assert_eq!(browser.run(&tab, install).await, true);
    let through = "(await ask('/through'))[1]";
    assert_eq!(browser.run(&tab, through).await, DATA);
    browser.put(&tab, OFFLINE).await;
    assert_eq!(browser.run(&tab, through).await, "kept".len());
    browser.put(&tab, ONLINE).await;
    assert_eq!(browser.run(&tab, through).await, DATA);
}

/// A page that answers its events with a dialog holds up no change.
#[tokio::test]
async fn a_page_that_asks_as_it_goes_offline_is_offline() {
    let browser = Browser::start().await;
    let tab = browser.open().await;
    let asks = "onoffline = () => alert('off'); 1";
    assert_eq!(browser.run(&tab, asks).await, 1);
    let told = browser.context.emulate_network(&tab, OFFLINE).await;
    assert!(
        matches!(told, Ok(()) | Err(EngineError::DialogOpened(_))),
        "{told:?}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while browser
        .context
        .answer_dialog(&tab, true, None)
        .await
        .is_err()
    {
        assert!(std::time::Instant::now() < deadline, "no dialog");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    browser.all_say(&tab, false, json!("failed")).await;
    browser.put(&tab, ONLINE).await;
    browser.all_say(&tab, true, json!(DATA)).await;
}

/// Both need the browser to report each session's requests.
#[tokio::test]
async fn request_rules_and_conditions_come_and_go_without_each_other() {
    let browser = Browser::start().await;
    let tab = browser.open().await;
    let block = json!({ "url": "*/data?*", "action": "block" });
    let block = || RuleChange::Add(serde_json::from_value(block.clone()).unwrap());
    let rules = async |change| {
        let changed = browser.context.change_request_rules(&tab, change).await;
        changed.unwrap().unwrap();
    };
    browser.put(&tab, OFFLINE).await;
    rules(block()).await;
    rules(RuleChange::Remove(None)).await;
    browser.all_say(&tab, false, json!("failed")).await;
    rules(block()).await;
    browser.put(&tab, ONLINE).await;
    browser.all_say(&tab, true, json!("failed")).await;
    rules(RuleChange::Remove(None)).await;
    browser.all_say(&tab, true, json!(DATA)).await;
}

#[tokio::test]
async fn conditions_survive_unloading_and_context_replacement() {
    let browser = Browser::start().await;
    browser.context.set_max_loaded_tabs(Some(1)).unwrap();
    let tab = browser.open().await;
    browser.put(&tab, slow(Some(400), None, None)).await;
    browser.context.open_tab(None).await.unwrap();
    // The page is gone, and comes back as slow as it was.
    let kept = browser.run(&tab, "await started()").await;
    assert!(millis(&kept["frame"]) > 390.0, "{kept}");

    browser.context.open_tab(None).await.unwrap();
    browser.put(&tab, OFFLINE).await;
    let carried = browser.context.carry().await.unwrap();
    assert_eq!(carried.networks, [(tab.clone(), OFFLINE)]);
    let replacement = browser.chromium.create_context().await.unwrap();
    replacement.adopt_unloaded(carried).await.unwrap();
    let gone = replacement.navigate(&tab, &browser.url()).await;
    let said = format!("{gone:?}");
    assert!(said.contains("ERR_INTERNET_DISCONNECTED"), "{said}");
    replacement.emulate_network(&tab, ONLINE).await.unwrap();
    replacement.navigate(&tab, &browser.url()).await.unwrap();
}
