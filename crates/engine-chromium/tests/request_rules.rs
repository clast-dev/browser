//! #617: a tab's rules answer, stop or change its requests. Each test checks
//! both what the page saw and what the server got.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::request_rules::RuleChange;
use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{Context, Engine, EngineError, RequestRule, RequestRules, TabId};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Every request the server got, as `METHOD path`, then its header lines,
/// then its body.
type Got = Arc<Mutex<Vec<String>>>;

/// Runs the script in its fragment; its title becomes the result.
const RUN: &str = "<!doctype html><title>-</title><body><script>
    const load = (tag, src) => new Promise((done) => {
        const el = document.createElement(tag);
        el.onload = () => done('loaded');
        el.onerror = () => done('failed');
        el.src = src;
        document.body.append(el);
    });
    const get = async (url, options) => {
        try {
            const r = await fetch(url, options);
            return [r.status, await r.text()];
        } catch (e) { return 'failed'; }
    };
    const heard = (target) => new Promise((done) => target.onmessage = (e) => done(e.data));
    const run = async (text) => {
        const [id, code] = text.split(/:(.*)/s);
        const f = eval('(async () => {' + code + '})');
        const said = await f().catch((e) => 'threw ' + e.message);
        document.title = id + ' ' + JSON.stringify(said ?? null);
    };
    onhashchange = () => run(decodeURIComponent(location.hash.slice(1)));
    if (location.hash) onhashchange();
</script>";

const COUNT: &str = "<script>const mocked = new Set();
    onmessage = (e) => document.title = mocked.add(e.data).size;
</script>";

async fn serve() -> (u16, Got) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let got = Got::default();
    let log = got.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut part = [0; 4096];
                let head = loop {
                    let Ok(n @ 1..) = stream.read(&mut part).await else {
                        return;
                    };
                    bytes.extend_from_slice(&part[..n]);
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let head = head.to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "));
                    if body.len() >= length.map_or(0, |l| l.trim().parse().unwrap()) {
                        break text;
                    }
                };
                log.lock().unwrap().push(head.replacen(" HTTP/1.1", "", 1));
                let path = head.split(' ').nth(1).unwrap_or_default();
                let path = path.split('?').next().unwrap_or_default();
                let there = format!("http://localhost:{port}");
                let (status, more, body) = match path {
                    "/run" => ("200 OK", "set-cookie: seen=yes".to_owned(), RUN.to_owned()),
                    "/moved" => (
                        "302 Found",
                        format!("location: {there}/landed"),
                        String::new(),
                    ),
                    "/kept" => ("307 Kept", "location: /landed".to_owned(), String::new()),
                    "/away" => (
                        "307 Kept",
                        format!("location: {there}/landed"),
                        String::new(),
                    ),
                    "/late" => {
                        tokio::time::sleep(Duration::from_millis(700)).await;
                        (
                            "307 Kept",
                            format!("location: {there}/landed"),
                            String::new(),
                        )
                    }
                    "/twice" => ("307 Kept", "location: /away".to_owned(), String::new()),
                    "/frame" => (
                        "200 OK",
                        String::new(),
                        "<script>fetch('/inner').then((r) => r.text(), () => 'failed')\
                         .then((t) => parent.postMessage(t, '*'))</script>"
                            .to_owned(),
                    ),
                    // Asks all the time, and says when. Its top page counts the
                    // documents that got the mocked answer.
                    "/polls" => (
                        "200 OK",
                        String::new(),
                        format!(
                            "{COUNT}<script>const me = Math.random();
                             setInterval(async () => {{
                                 const {{ status }} = await fetch('/poll?' + Date.now());
                                 if (status == 503) top.postMessage(me, '*');
                             }}, 10)</script>"
                        ),
                    ),
                    // Frames that come one after the other.
                    "/grows" => (
                        "200 OK",
                        String::new(),
                        format!(
                            "<body>{COUNT}<script>for (let i = 0; i < 4; i++) setTimeout(() => {{
                                 const el = document.createElement('iframe');
                                 el.src = '{there}/polls';
                                 document.body.append(el);
                             }}, i * 20)</script>"
                        ),
                    ),
                    // Polls next to a frame that never answers once all is loaded.
                    "/stuck" => (
                        "200 OK",
                        String::new(),
                        format!(
                            "<body>{COUNT}<iframe src='{there}/spins'></iframe>
                             <iframe src='/polls'></iframe>
                             <script>onload = () =>
                                 setTimeout(() => frames[0].postMessage(0, '*'), 100)</script>"
                        ),
                    ),
                    "/spins" => (
                        "200 OK",
                        String::new(),
                        "<script>onmessage = () => { for (;;); }</script>".to_owned(),
                    ),
                    // Says goodbye.
                    "/bye" => (
                        "200 OK",
                        String::new(),
                        "<title>Bye</title><script>onpagehide = () => {
                             navigator.sendBeacon('/bye/beacon', 'x');
                             fetch('/bye/fetch', { method: 'POST', keepalive: true });
                         };
                         onbeforeunload = (e) => e.preventDefault();
                         </script><button>Edit</button><button onclick='alert(1)'>Ask</button>"
                            .to_owned(),
                    ),
                    // A frame from another site that comes to this one.
                    "/returns" => (
                        "200 OK",
                        String::new(),
                        format!("<body>{COUNT}<iframe src='{there}/leaves'></iframe>"),
                    ),
                    "/leaves" => (
                        "200 OK",
                        String::new(),
                        format!(
                            "<script>setTimeout(() => location =
                                 'http://127.0.0.1:{port}/polls', 60)</script>"
                        ),
                    ),
                    "/goes" => (
                        "200 OK",
                        String::new(),
                        "<script>setTimeout(() => location = '/polls', 60)</script>".to_owned(),
                    ),
                    "/worker.js" => (
                        "200 OK",
                        "content-type: text/javascript".to_owned(),
                        "const ask = () => fetch('/inner').then((r) => r.text(), () => 'failed')\
                         .then((t) => postMessage(t)); onmessage = ask;\
                         if (location.search == '?nest') {\
                             const inner = new Worker('/worker.js?in');\
                             inner.onmessage = (e) => postMessage(e.data);\
                         } else ask()"
                            .to_owned(),
                    ),
                    "/worklet.js" => (
                        "200 OK",
                        "content-type: text/javascript".to_owned(),
                        "registerProcessor('p', class extends AudioWorkletProcessor {\
                             constructor() { super(); this.port.postMessage('server'); }\
                             process() { return false; } })"
                            .to_owned(),
                    ),
                    "/sw.js" => (
                        "200 OK",
                        "content-type: text/javascript".to_owned(),
                        "onactivate = (e) => e.waitUntil(clients.claim());\
                         onfetch = (e) => { if (e.request.url.endsWith('/inner'))\
                             e.respondWith(new Response('from the service worker'));\
                             if (e.request.url.endsWith('/made.js')) e.respondWith(new Response(\
                                 'postMessage(0)', { headers: { 'content-type': 'text/javascript' } }));\
                             if (e.request.url.endsWith('/unmade.js'))\
                                 e.respondWith(new Response('', { status: 404 })); }"
                            .to_owned(),
                    ),
                    "/never" => {
                        let _ = stream.read(&mut part).await;
                        return;
                    }
                    "/dropped.js" => return,
                    "/cold.js" => ("304 Not Modified", String::new(), String::new()),
                    "/away.js" => (
                        "302 Found",
                        format!("location: {there}/worker.js?away"),
                        String::new(),
                    ),
                    "/old.js" => (
                        "302 Found",
                        "location: /worker.js".to_owned(),
                        String::new(),
                    ),
                    "/missing.js" => ("404 Not Found", String::new(), String::new()),
                    // The browser's cache keeps them.
                    "/kept.js" => (
                        "200 OK",
                        "content-type: text/javascript\r\ncache-control: max-age=600".to_owned(),
                        "postMessage(0)".to_owned(),
                    ),
                    "/lost.js" => (
                        "404 Not Found",
                        "content-type: text/javascript\r\ncache-control: max-age=600".to_owned(),
                        String::new(),
                    ),
                    path => ("200 OK", String::new(), format!("server {path}")),
                };
                let kind = match more.contains("content-type") {
                    true => "",
                    false => "content-type: text/html\r\n",
                };
                let more = if more.is_empty() { more } else { more + "\r\n" };
                let answer = format!(
                    "HTTP/1.1 {status}\r\n{kind}{more}access-control-allow-origin: *\r\n\
                     access-control-allow-headers: *\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (port, got)
}

struct Page {
    chromium: Chromium,
    context: ChromiumContext,
    tab: TabId,
    base: String,
    got: Got,
}

impl Page {
    async fn open(isolate_sites: bool) -> Self {
        let exe = ensure_chrome(&default_cache_dir()).unwrap();
        let options = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            isolate_sites,
            ..Default::default()
        };
        let chromium = Chromium::launch(&exe, &options).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let (port, got) = serve().await;
        let base = format!("http://127.0.0.1:{port}");
        let tab = context
            .open_tab(Some(&format!("{base}/run")))
            .await
            .unwrap();
        Self {
            chromium,
            context,
            tab,
            base,
            got,
        }
    }

    async fn change(&self, change: RuleChange) -> RequestRules {
        let changed = self.context.change_request_rules(&self.tab, change);
        changed.await.unwrap().unwrap()
    }

    async fn add(&self, url: &str, method: Option<&str>, action: Value) -> String {
        let url = url.replace("BASE", &self.base);
        let rule = json!({ "url": url, "method": method, "action": action });
        let rule = serde_json::from_value(rule).unwrap();
        self.change(RuleChange::Add(rule)).await.added.unwrap()
    }

    /// What `code` returns in `tab`'s page, without a navigation.
    async fn run_in(&self, tab: &TabId, code: &str) -> Value {
        // Tells its result from the last one's.
        static RUNS: AtomicU64 = AtomicU64::new(0);
        let run = RUNS.fetch_add(1, Ordering::Relaxed);
        let encoded = format!("{run}:{code}");
        let encoded: String = encoded.bytes().map(|b| format!("%{b:02x}")).collect();
        let url = format!("{}/run#{encoded}", self.base);
        self.context.navigate(tab, &url).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let title = self.context.tab_info(tab).await.unwrap().title;
            if let Some(said) = title.strip_prefix(&format!("{run} ")) {
                return serde_json::from_str(said).unwrap();
            }
            if tokio::time::Instant::now() >= deadline {
                let unanswered = self.unanswered(tab).await;
                panic!("no answer to {code}: {title}, {unanswered:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn run(&self, code: &str) -> Value {
        self.run_in(&self.tab, code).await
    }

    /// Runs `code`, and names the requests that got no answer if it does not
    /// return `expected`.
    async fn expect(&self, code: &str, expected: impl Into<Value>, when: &str) {
        let said = self.run(code).await;
        let unanswered = self.unanswered(&self.tab).await;
        assert_eq!(said, expected.into(), "{when}: {unanswered:?}");
    }

    /// How many `/polls` documents in `tab` got a mocked answer, once it is
    /// `expected` or late.
    async fn mocked(&self, tab: &TabId, expected: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mocked = self.context.tab_info(tab).await.unwrap().title;
            if mocked == expected || tokio::time::Instant::now() > deadline {
                return mocked;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The tab's requests that failed or have no answer, and why, but for
    /// polls. Only soon after they were made: polls push them out of the list.
    async fn unanswered(&self, tab: &TabId) -> Vec<String> {
        // For a test that fails anyway: no panic of its own.
        let requests = match self.context.network(tab).await {
            Ok(network) => network.entries,
            Err(e) => return vec![format!("no list of requests: {e}")],
        };
        let others = requests.iter().filter(|r| !r.url.contains("/poll?"));
        others
            .filter(|r| r.status.is_none() || r.failure.is_some())
            .map(|r| format!("{}: {:?}", r.url, r.failure))
            .collect()
    }

    /// The requests for `path` since the last look, once there are any. To
    /// leave a page can cancel one the server has yet to get.
    async fn sent(&self, path: &str) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let sent = self.requests(path);
            if !sent.is_empty() {
                return sent;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("no {path}: {:?}", self.unanswered(&self.tab).await);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The requests that `/polls` pages sent after `from` and the server got,
    /// however late.
    fn polls_since(&self, from: u128) -> usize {
        let late = |r: &String| {
            let sent = r.split([' ', '\r', '?']).nth(2).unwrap();
            // One may have left the page in the same millisecond.
            sent.parse::<u128>().unwrap() > from + 2
        };
        self.requests("/poll").iter().filter(|r| late(r)).count()
    }

    /// The requests for `path` since the last look.
    fn requests(&self, path: &str) -> Vec<String> {
        let mut got = self.got.lock().unwrap();
        let (these, others) = std::mem::take(&mut *got)
            .into_iter()
            .partition(|r| r.split([' ', '\r', '?']).nth(1) == Some(path));
        *got = others;
        these
    }
}

fn now() -> u128 {
    let now = std::time::SystemTime::now();
    now.duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn mock(status: u16, body: &str) -> Value {
    json!({ "mock": { "status": status, "headers": { "x-mock": "yes" }, "body": body } })
}

#[tokio::test]
async fn a_rule_mocks_blocks_or_changes_a_request() {
    let page = Page::open(false).await;
    page.add("BASE/api", None, mock(503, "down for a test"))
        .await;
    let said = page
        .run("const r = await fetch('/api?x'.slice(0, 4)); return [r.status, r.headers.get('x-mock'), await r.text()]")
        .await;
    assert_eq!(said, json!([503, "yes", "down for a test"]));
    assert!(page.requests("/api").is_empty());

    page.add("*.png", None, json!("block")).await;
    let image = "return await load('img', '/pic.png')";
    assert_eq!(page.run(image).await, "failed");
    assert!(page.requests("/pic.png").is_empty());

    let change = json!({ "modify": {
        "set_headers": { "X-Test": "changed", "x-new": "1" },
        "remove_headers": ["x-gone"],
        "body": "from the rule",
    } });
    page.add("BASE/save", Some("POST"), change).await;
    let post = "const headers = { 'x-test': 'page', 'x-gone': '1', 'x-kept': '1' };
        return await get('/save', { method: 'POST', headers, body: 'page' })";
    assert_eq!(page.run(post).await, json!([200, "server /save"]));
    let sent = page.requests("/save");
    let [sent] = &sent[..] else {
        panic!("one request: {sent:?}");
    };
    let (head, body) = sent.split_once("\r\n\r\n").unwrap();
    let head = head.to_ascii_lowercase();
    assert_eq!(body, "from the rule");
    for line in [
        "x-test: changed",
        "x-new: 1",
        "x-kept: 1",
        "cookie: seen=yes",
        "content-length: 13",
    ] {
        assert!(head.lines().any(|l| l == line), "{line} in {head}");
    }
    assert!(
        !head.contains("x-gone") && !head.contains("x-test: page"),
        "{head}"
    );

    // Cookies and the referrer go out by the browser's rules for them, as
    // without a rule.
    let there = page.base.replace("127.0.0.1", "localhost");
    let asks = format!(
        "const send = (url, o) => get(url, {{ mode: 'no-cors', ...o }});
         await send('/own');
         await send('/own', {{ credentials: 'omit' }});
         await send('/own', {{ referrerPolicy: 'no-referrer' }});
         await send('{there}/own', {{ credentials: 'include' }});
         await send('{there}/own', {{ referrerPolicy: 'unsafe-url' }});"
    );
    let own = || {
        let line = |l: &&str| l.starts_with("cookie:") || l.starts_with("referer:");
        let of = |r: String| {
            let r = r.to_ascii_lowercase();
            r.lines()
                .filter(line)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        page.requests("/own")
            .into_iter()
            .map(of)
            .collect::<Vec<_>>()
    };
    page.run(&asks).await;
    let without = own();
    assert_eq!(without.len(), 5);
    let header = json!({ "modify": { "set_headers": { "x-test": "1" } } });
    page.add("BASE/own", None, header.clone()).await;
    page.add(&format!("{there}/own"), None, header).await;
    page.run(&asks).await;
    assert_eq!(own(), without);

    page.add("BASE/odd", None, mock(599, "odd")).await;
    let odd = page.run("return await get('/odd')").await;
    assert_eq!(odd, json!([599, "odd"]));

    // What no rule matches, and the same requests in another tab.
    let other = page
        .run("return [await get('/api2'), await get('/save')]")
        .await;
    assert_eq!(other, json!([[200, "server /api2"], [200, "server /save"]]));
    let second = page.context.open_tab(None).await.unwrap();
    let there = page.run_in(
        &second,
        "return [await get('/api'), await load('img', '/pic.png')]",
    );
    assert_eq!(there.await, json!([[200, "server /api"], "failed"]));
    assert_eq!(page.requests("/pic.png").len(), 1, "it reached the server");
}

#[tokio::test]
async fn the_newest_rule_wins_until_it_is_removed() {
    let page = Page::open(false).await;
    let api = "return await get('/api')";
    page.add("*/api", None, mock(200, "first")).await;
    let second = page.add("BASE/api", Some("GET"), mock(200, "second")).await;
    assert_eq!(page.run(api).await, json!([200, "second"]));
    let post = "return await get('/api', { method: 'POST' })";
    assert_eq!(page.run(post).await, json!([200, "first"]));
    let left = page.change(RuleChange::Remove(Some(second))).await;
    assert_eq!((left.rules.len(), left.rules[0].matched), (1, 1));
    assert_eq!(page.run(api).await, json!([200, "first"]));
    assert!(page.requests("/api").is_empty());
    page.change(RuleChange::Remove(None)).await;
    assert_eq!(page.run(api).await, json!([200, "server /api"]));
    page.add("*/api", None, json!("block")).await;
    assert_eq!(page.run(api).await, "failed", "rules work again after none");
}

#[tokio::test]
async fn each_request_of_a_redirect_is_matched_on_its_own() {
    let page = Page::open(false).await;
    let secret = json!({ "modify": { "set_headers":
        { "authorization": "Bearer fixture", "x-api-key": "fixture-key" } } });
    page.add("BASE/moved", None, secret).await;
    assert_eq!(
        page.run("return await get('/moved')").await,
        json!([200, "server /landed"])
    );
    let has = |requests: Vec<String>| {
        assert_eq!(requests.len(), 1, "{requests:?}");
        let request = requests[0].to_ascii_lowercase();
        ["bearer fixture", "fixture-key"].map(|value| request.contains(value))
    };
    assert_eq!(has(page.requests("/moved")), [true, true]);
    let there = has(page.requests("/landed"));
    assert_eq!(there, [false, false], "another origin gets no header");

    // A changed body goes where the server sends it, as the page's would.
    let body = json!({ "modify": { "body": "changed" } });
    page.add("BASE/kept", Some("POST"), body).await;
    let post = "return await get('/kept', { method: 'POST', body: 'page' })";
    assert_eq!(page.run(post).await, json!([200, "server /landed"]));
    let landed = page.requests("/landed");
    assert!(landed[0].ends_with("\r\n\r\nchanged"), "{landed:?}");

    // A body a rule replaced is for the rule's origin only, however far on.
    for start in ["/away", "/twice"] {
        let body = json!({ "modify": { "body": "changed" } });
        page.add(&format!("BASE{start}"), Some("POST"), body).await;
        let post = format!("return await get('{start}', {{ method: 'POST', body: 'page' }})");
        assert_eq!(page.run(&post).await, "failed", "{start}");
        assert_eq!(page.requests("/away").len(), 1, "{start}");
        assert!(page.requests("/landed").is_empty(), "{start}");
    }
    // Also when the rule goes while the server has yet to answer.
    let body = json!({ "modify": { "body": "changed" } });
    page.add("BASE/late", Some("POST"), body).await;
    page.run("globalThis.late = get('/late', { method: 'POST', body: 'page' })")
        .await;
    page.sent("/late").await;
    page.change(RuleChange::Remove(None)).await;
    assert_eq!(page.run("return await late").await, "failed");
    assert!(page.requests("/landed").is_empty());

    let post = "return await get('/away', { method: 'POST', body: 'page' })";
    let there = json!([200, "server /landed"]);
    assert_eq!(page.run(post).await, there, "the page's own body goes on");
    page.requests("/landed");

    // A rule changes the request a redirect leads to.
    let change = json!({ "modify": { "set_headers": { "x-hop": "2" }, "body": "second" } });
    page.add("BASE/landed", Some("POST"), change).await;
    let post = "return await get('/kept', { method: 'POST', body: 'page' })";
    assert_eq!(page.run(post).await, there);
    let landed = page.requests("/landed");
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].ends_with("\r\n\r\nsecond"), "{landed:?}");
    assert!(
        landed[0].to_ascii_lowercase().contains("x-hop: 2"),
        "{landed:?}"
    );

    page.add("*/landed", None, json!("block")).await;
    assert_eq!(page.run("return await get('/moved')").await, "failed");
    assert_eq!(page.requests("/moved").len(), 1);
    assert!(page.requests("/landed").is_empty());

    let to = json!({ "mock": { "status": 302, "headers": { "location": "/end" } } });
    page.add("BASE/mocked", None, to).await;
    assert_eq!(
        page.run("return await get('/mocked')").await,
        json!([200, "server /end"])
    );
}

/// With `isolate_sites` a frame of another site has a renderer, and so a
/// session, of its own.
#[tokio::test]
async fn frames_and_workers_follow_the_tabs_rules() {
    for isolated in [false, true] {
        let when = format!("isolated: {isolated}");
        let page = Page::open(isolated).await;
        let there = page.base.replace("127.0.0.1", "localhost");
        // The worker and the frame are there before the first rule.
        let start = format!(
            "globalThis.worker = new Worker('/worker.js');
             const first = await heard(worker);
             const frame = heard(globalThis);
             globalThis.old = document.createElement('iframe');
             old.src = '{there}/frame';
             document.body.append(old);
             return [first, await frame]"
        );
        let real = json!(["server /inner", "server /inner"]);
        page.expect(&start, real.clone(), &when).await;
        page.requests("/inner");

        page.add("*/inner", None, mock(200, "mocked")).await;
        let old = "worker.postMessage(1); return await heard(worker)";
        page.expect(old, "mocked", &when).await;
        let again = "old.src = old.src; return await heard(globalThis)";
        page.expect(again, "mocked", &when).await;
        let new = format!(
            "const frame = heard(globalThis);
             const el = document.createElement('iframe');
             el.src = '{there}/frame?new';
             document.body.append(el);
             const workers = ['?new', '?nest'].map((q) => heard(new Worker('/worker.js' + q)));
             return [await frame, ...await Promise.all(workers)]"
        );
        page.expect(&new, json!(["mocked", "mocked", "mocked"]), &when)
            .await;
        assert!(page.requests("/inner").is_empty(), "isolated: {isolated}");

        page.change(RuleChange::Remove(None)).await;
        page.expect(old, "server /inner", &when).await;
        page.expect(again, "server /inner", &when).await;
        page.expect(&start, real, &when).await;
    }
}

/// #704: the answer to a worker's script reaches the page's session only as
/// headers on the wire, and a rule's answer only the worker's session.
#[tokio::test]
async fn a_workers_script_is_listed_with_its_answer() {
    let page = Page::open(false).await;
    let script = json!({ "mock": { "status": 200, "body": "postMessage(0)",
        "headers": { "content-type": "text/javascript" } } });
    for stage in ["before", "with", "after"] {
        let mut expected = vec![
            ("worker.js", Some(200), false),
            ("missing.js", Some(404), false),
            ("dropped.js", None, true),
            ("cold.js", Some(304), false),
            ("old.js", Some(302), false),
            ("away.js", Some(302), true),
        ];
        match stage {
            "with" => {
                page.add("*/mocked.js?*", None, script.clone()).await;
                expected.push(("mocked.js", Some(200), false));
            }
            "after" => _ = page.change(RuleChange::Remove(None)).await,
            _ => {}
        }
        for (file, status, failed) in expected {
            let code = format!(
                "const worker = new Worker('/{file}?{stage}');
                 return await Promise.race([heard(worker).then(() => 'ran'),
                     new Promise((done) => worker.onerror = () => done('failed'))])"
            );
            let ran = if matches!(status, Some(200 | 302)) && !failed {
                "ran"
            } else {
                "failed"
            };
            assert_eq!(page.run(&code).await, ran, "{file} {stage}");
            let url = format!("{}/{file}?{stage}", page.base);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let requests = page.context.network(&page.tab).await.unwrap().entries;
                let listed: Vec<_> = requests.iter().filter(|r| r.url == url).collect();
                if listed.len() == 1
                    && listed[0].status == status
                    && listed[0].failure.is_some() == failed
                {
                    break;
                }
                let late = tokio::time::Instant::now() >= deadline;
                assert!(!late, "{file} {stage}: {listed:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    let requests = page.context.network(&page.tab).await.unwrap().entries;
    let away = requests.iter().find(|r| r.url.ends_with("worker.js?away"));
    assert!(away.is_none(), "never sent: {away:?}");
}

/// #739: Chromium tells the page's session nothing about the answer when no
/// server gave it.
#[tokio::test]
async fn a_workers_script_from_no_server_is_listed_by_what_its_worker_did() {
    let page = Page::open(false).await;
    let blob = "URL.createObjectURL(new Blob(['postMessage(0)']))";
    let revoked = format!("(() => {{ const u = {blob}; URL.revokeObjectURL(u); return u; }})()");
    let install = "const ready = new Promise((done) =>
            navigator.serviceWorker.oncontrollerchange = () => done());
        await navigator.serviceWorker.register('/sw.js');
        await ready; return 'ready'";
    for stage in ["before", "with", "after", "service worker"] {
        // `None` for one that fails without a status.
        let ran = [Some(200), Some(200)];
        // While the tab has rules, the worker's session tells of the answer.
        let cached = (stage == "with").then_some(404);
        let mut scripts = vec![
            (format!("'/kept.js?{stage}'"), ran),
            (format!("'/lost.js?{stage}'"), [Some(404), cached]),
            (blob.to_owned(), ran),
            ("'data:text/javascript,postMessage(0)'".to_owned(), ran),
            ("'data:text/javascript,const x = ;'".to_owned(), ran),
            (revoked.clone(), [None, None]),
        ];
        match stage {
            "with" => _ = page.add("*.png", None, json!("block")).await,
            "after" => _ = page.change(RuleChange::Remove(None)).await,
            "service worker" => {
                assert_eq!(page.run(install).await, "ready");
                scripts = vec![
                    ("'/made.js'".to_owned(), ran),
                    ("'/unmade.js'".to_owned(), [None, None]),
                ];
            }
            _ => {}
        }
        for (url, statuses) in scripts {
            // The first fills the cache.
            for (time, status) in ["first", "again"].into_iter().zip(statuses) {
                let when = format!("{url} {stage} {time}");
                let listed = async || page.context.network(&page.tab).await.unwrap().entries;
                let before = listed().await.len();
                let code = format!(
                    "const worker = new Worker({url});
                     return await Promise.race([heard(worker).then(() => 'ran'),
                         new Promise((done) => worker.onerror = () => done('failed'))])"
                );
                let runs = status == Some(200) && !url.contains("x = ;");
                let ran = if runs { "ran" } else { "failed" };
                assert_eq!(page.run(&code).await, ran, "{when}");
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let new = listed().await.split_off(before);
                    if let [r] = &new[..]
                        && (r.status.is_some() || r.failure.is_some())
                    {
                        let got = (r.status, r.failure.is_none());
                        assert_eq!(got, (status, status.is_some()), "{when}: {r:?}");
                        break;
                    }
                    let late = tokio::time::Instant::now() >= deadline;
                    assert!(!late, "{when}: {new:?}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    // One that ends in its first moments has run all the same. Chromium may
    // not attach to it any more and report nothing: it then stays pending
    // (#788), and never reads failed.
    let before = page.context.network(&page.tab).await.unwrap().entries.len();
    let short = "const url = URL.createObjectURL(new Blob(['postMessage(0)']));
        for (let i = 0; i < 100; i++) {
            const worker = new Worker(url);
            await heard(worker);
            worker.terminate();
        }
        return 'all ran'";
    assert_eq!(page.run(short).await, "all ran");
    let requests = page.context.network(&page.tab).await.unwrap().entries;
    assert_eq!(requests.len(), before + 100);
    let new = &requests[before..];
    let wrong = new
        .iter()
        .find(|r| r.failure.is_some() || !matches!(r.status, None | Some(200)));
    assert!(wrong.is_none(), "{wrong:?}");
    let pending = new.iter().filter(|r| r.status.is_none()).count();
    assert!(pending < 50, "{pending} stay pending");

    let asked = |path| page.requests(path).len();
    let asked = ["/kept.js", "/lost.js", "/made.js", "/unmade.js"].map(asked);
    assert_eq!(asked, [3, 3, 0, 0], "once a stage, then from the cache");
}

/// Chromium often never attaches to a worker whose script fails in the cache.
#[tokio::test]
async fn a_failed_worker_script_from_the_cache_never_stays_pending() {
    let page = Page::open(false).await;
    let start = |workers: u32| {
        format!(
            "const failed = () => new Promise((done) =>
                 new Worker('/lost.js').onerror = () => done());
             await Promise.all(Array.from({{ length: {workers} }}, failed));
             return 'all failed'"
        )
    };
    // The first fills the cache.
    for workers in [1].into_iter().chain([30; 10]) {
        assert_eq!(page.run(&start(workers)).await, "all failed");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let requests = page.context.network(&page.tab).await.unwrap().entries;
        let lost = requests.iter().filter(|r| r.url.ends_with("/lost.js"));
        let (answered, open): (Vec<_>, Vec<_>) =
            lost.partition(|r| r.status.is_some() || r.failure.is_some());
        if open.is_empty() {
            assert_eq!(answered.len(), 301);
            let ran = answered.iter().find(|r| r.status == Some(200));
            assert!(ran.is_none(), "{ran:?}");
            break;
        }
        let late = tokio::time::Instant::now() >= deadline;
        assert!(!late, "{} of 301 stay pending", open.len());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(page.requests("/lost.js").len(), 1, "then from the cache");
}

/// The page stops new workers a moment longer than the browser says it does.
#[tokio::test]
async fn a_worker_started_while_the_rules_go_runs() {
    let page = Page::open(false).await;
    page.run(
        "globalThis.over = false;
         const file = new Blob(['postMessage(1)'], { type: 'text/javascript' });
         const url = URL.createObjectURL(file);
         const start = async () => {
             while (!over) {
                 const worker = new Worker(url);
                 await heard(worker);
                 worker.terminate();
             }
         };
         globalThis.all = Promise.all(Array.from({ length: 6 }, start));",
    )
    .await;
    for pause in 0..80 {
        page.add("*.png", None, json!("block")).await;
        tokio::time::sleep(Duration::from_millis(pause % 7)).await;
        page.change(RuleChange::Remove(None)).await;
    }
    let end = "over = true;
        const late = new Promise((done) => setTimeout(() => done('one hangs'), 5000));
        return await Promise.race([all.then(() => 'all ran'), late])";
    assert_eq!(page.run(end).await, "all ran");
}

/// Chromium stops a new worklet too while a tab's workers wait for the hold.
#[tokio::test]
async fn worklets_run_on_a_tab_with_rules() {
    let page = Page::open(false).await;
    let start = "const late = new Promise((done) => setTimeout(() => done('hangs'), 5000));
        globalThis.audio ??= new AudioContext();
        const said = (async () => {
            await audio.audioWorklet.addModule('/worklet.js?' + Math.random());
            return await heard(new AudioWorkletNode(audio, 'p').port);
        })();
        return await Promise.race([said, late])";
    page.expect(start, "server", "before any rule").await;
    let fresh = start.replace("??=", "=");
    page.add("*.png", None, json!("block")).await;
    page.expect(&fresh, "server", "no rule is about it").await;
    let paint = "const late = new Promise((done) => setTimeout(() => done('hangs'), 5000));
        const said = CSS.paintWorklet.addModule('/worklet.js').then(() => 'loaded');
        return await Promise.race([said, late])";
    page.expect(paint, "loaded", "paint").await;
    let module = "registerProcessor('p', class extends AudioWorkletProcessor {
        constructor() { super(); this.port.postMessage('mocked'); }
        process() { return false; } })";
    let mocked = json!({ "mock": { "status": 200, "body": module,
        "headers": { "content-type": "text/javascript" } } });
    page.add("*/worklet.js?*", None, mocked).await;
    page.expect(&fresh, "mocked", "with its rule").await;
    page.change(RuleChange::Remove(None)).await;
    page.expect(&fresh, "server", "after the rules").await;
}

#[tokio::test]
async fn a_service_worker_answers_only_while_there_are_no_rules() {
    let page = Page::open(false).await;
    let install = "const ready = new Promise((done) =>
            navigator.serviceWorker.oncontrollerchange = () => done());
        await navigator.serviceWorker.register('/sw.js');
        await ready;
        return await get('/inner')";
    let by_worker = json!([200, "from the service worker"]);
    assert_eq!(page.run(install).await, by_worker);
    let start = "window.old = new Worker('/worker.js'); return await heard(old)";
    assert_eq!(page.run(start).await, "from the service worker");
    let ask = "return await get('/inner')";
    page.add("*/inner", None, mock(503, "mocked")).await;
    assert_eq!(page.run(ask).await, json!([503, "mocked"]));
    let in_worker = "return await heard(new Worker('/worker.js'))";
    assert_eq!(page.run(in_worker).await, "mocked");
    let again = "const said = heard(old); old.postMessage(0); return await said";
    assert_eq!(page.run(again).await, "mocked", "a worker from before");
    page.change(RuleChange::Remove(None)).await;
    assert_eq!(page.run(ask).await, by_worker);
    assert_eq!(page.run(again).await, "from the service worker");

    // One started between two rules tells of those it starts under the second.
    let between = "const text = (code) => URL.createObjectURL(new Blob([code]));
        const inner = text(`fetch('${location.origin}/inner').then((r) => r.text())
            .then((t) => postMessage(t))`);
        window.outer = new Worker(text(`postMessage('up'); onmessage = () => {
            new Worker('${inner}').onmessage = (e) => postMessage(e.data); }`));
        return await heard(outer)";
    assert_eq!(page.run(between).await, "up");
    let nest = "const said = heard(outer); outer.postMessage(0); return await said";
    assert_eq!(page.run(nest).await, "from the service worker");
    page.add("*/inner", None, mock(503, "mocked")).await;
    for _ in 0..5 {
        assert_eq!(page.run(nest).await, "mocked");
    }
    page.change(RuleChange::Remove(None)).await;

    // An add stopped after its setup has not kept a request from the worker.
    let checks = AtomicU64::new(0);
    let stopped = move || match checks.fetch_add(1, Ordering::Relaxed) {
        0 => Ok(()),
        _ => Err(EngineError::UnderHumanControl("t1".into())),
    };
    let rule = json!({ "url": "*/other", "action": "block" });
    let add = RuleChange::Add(serde_json::from_value(rule).unwrap());
    let add = page.context.change_request_rules(&page.tab, add);
    let stopped = clast_browser_engine::checking_start(stopped, add).await;
    assert!(matches!(stopped, Err(EngineError::UnderHumanControl(_))));
    assert_eq!(page.run(ask).await, by_worker);
    assert!(page.requests("/inner").is_empty());
}

#[tokio::test]
async fn nothing_stays_held_after_a_navigation_a_failure_or_the_end_of_a_tab() {
    let page = Page::open(false).await;
    page.add("*/page", None, mock(200, "<title>Mocked page</title>"))
        .await;
    page.context
        .navigate(&page.tab, &format!("{}/page", page.base))
        .await
        .unwrap();
    assert_eq!(
        page.context.tab_info(&page.tab).await.unwrap().title,
        "Mocked page"
    );
    page.add("*/page", None, json!("block")).await;
    let url = format!("{}/page", page.base);
    let blocked = page.context.navigate(&page.tab, &url);
    let blocked = tokio::time::timeout(Duration::from_secs(5), blocked).await;
    let why = blocked.expect("answered at once").unwrap_err().to_string();
    assert!(why.contains("ERR_BLOCKED_BY_CLIENT"), "{why}");
    assert!(page.requests("/page").is_empty());

    // Requests under way while the page leaves, the rules go or the tab closes.
    // Another host for the ones never answered: a page has few connections to one.
    let there = page.base.replace("127.0.0.1", "localhost");
    let flood =
        format!("for (let i = 0; i < 40; i++) {{ get('{there}/never?' + i); get('/api?' + i) }}");
    page.run(&flood).await;
    assert_eq!(
        page.run("return await get('/api')").await,
        json!([200, "server /api"])
    );
    page.run(&flood).await;
    page.change(RuleChange::Remove(None)).await;
    let all = "return await Promise.all(Array.from({ length: 5 }, (_, i) => get('/api?' + i)))";
    assert_eq!(page.run(all).await[4], json!([200, "server /api"]));
    page.add("*/api*", None, json!("block")).await;
    page.run(&flood).await;
    page.context.close_tab(&page.tab).await.unwrap();
    let next = page.context.open_tab(None).await.unwrap();
    assert_eq!(
        page.run_in(&next, all).await[4],
        json!([200, "server /api"])
    );
}

#[tokio::test]
async fn rules_outlive_an_unloaded_tab_and_a_new_browser() {
    let page = Page::open(false).await;
    let api = "return await get('/api')";
    let id = page.add("*/api", None, mock(200, "mocked")).await;
    assert_eq!(page.run(api).await, json!([200, "mocked"]));
    page.context.set_max_loaded_tabs(Some(1)).unwrap();
    let other = page.context.open_tab(None).await.unwrap();
    let listed = page.change(RuleChange::List).await;
    assert_eq!((&*listed.rules[0].id, listed.rules[0].matched), (&*id, 1));
    page.context.close_tab(&other).await.unwrap();
    assert_eq!(page.run(api).await, json!([200, "mocked"]));

    let carried = page.context.carry().await.unwrap();
    let context = page.chromium.create_context().await.unwrap();
    context.adopt_unloaded(carried).await.unwrap();
    let page = Page { context, ..page };
    assert_eq!(page.run(api).await, json!([200, "mocked"]));
    assert_eq!(page.change(RuleChange::List).await.rules[0].matched, 3);
    assert!(page.requests("/api").is_empty());
}

/// A change that fails or is refused has touched no request.
#[tokio::test]
async fn a_rule_that_cannot_be_added_applies_to_nothing() {
    let page = Page::open(true).await;
    // The dialog can open before or after the navigation has ended.
    let url = format!("{}/run#dialog:alert('wait')", page.base);
    let _ = page.context.navigate(&page.tab, &url).await;
    let mut dialog = page.context.dialog(&page.tab).await;
    while !matches!(dialog, Ok(Some(_))) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        dialog = page.context.dialog(&page.tab).await;
    }
    let rule = json!({ "url": "*/api", "action": "block" });
    let rule: RequestRule = serde_json::from_value(rule).unwrap();
    let add = || {
        page.context
            .change_request_rules(&page.tab, RuleChange::Add(rule.clone()))
    };
    assert!(matches!(add().await, Err(EngineError::DialogOpen(_))));
    let listed = page.change(RuleChange::List).await;
    assert!(listed.rules.is_empty(), "{listed:?}");
    page.context
        .answer_dialog(&page.tab, true, None)
        .await
        .unwrap();
    let api = "return await get('/api')";
    assert_eq!(page.run(api).await, json!([200, "server /api"]));

    // Nor does one a person's takeover stops.
    let stopped = || Err(EngineError::UnderHumanControl("t1".into()));
    let stopped = clast_browser_engine::checking_start(stopped, add()).await;
    assert!(matches!(stopped, Err(EngineError::UnderHumanControl(_))));
    assert_eq!(page.run(api).await, json!([200, "server /api"]));
    assert_eq!(add().await.unwrap().unwrap().rules.len(), 1);
    assert_eq!(page.run(api).await, "failed");
}

/// A page loaded only to change its rules would send its requests under the
/// old ones.
#[tokio::test]
async fn a_change_to_an_unloaded_tab_does_not_load_it() {
    let page = Page::open(false).await;
    page.add("*/api", None, mock(200, "mocked")).await;
    page.context.set_max_loaded_tabs(Some(1)).unwrap();
    let other = page.context.open_tab(None).await.unwrap();
    page.requests("/run");
    assert!(page.change(RuleChange::Remove(None)).await.rules.is_empty());
    let unknown = RuleChange::Remove(Some("r1".into()));
    let unknown = page.context.change_request_rules(&page.tab, unknown).await;
    assert!(unknown.unwrap().is_err());
    assert_eq!(page.context.usage().await.unwrap().loaded_tabs, 1);
    assert!(page.requests("/run").is_empty());
    page.context.close_tab(&other).await.unwrap();

    // An id is not used again, whatever the tab went through without rules.
    let api = "return await get('/api')";
    assert_eq!(page.run(api).await, json!([200, "server /api"]));
    assert_eq!(page.add("*/api", None, mock(200, "again")).await, "r2");
    assert_eq!(page.run(api).await, json!([200, "again"]));
}

/// Adds the first rule at several times while frames, or the next page, come,
/// and expects no request after that to reach the server.
async fn first_rules_while_documents_come(isolate_sites: bool) {
    let page = Page::open(isolate_sites).await;
    let frames = (0..80).step_by(8).map(|wait| ("grows", wait, "4"));
    let next = (30..80).step_by(5).map(|wait| ("goes", wait, "1"));
    for (path, wait, documents) in frames.chain(next) {
        let tab = page.context.open_tab(None).await.unwrap();
        let url = format!("{}/{path}", page.base);
        if let Err(e) = page.context.navigate(&tab, &url).await {
            panic!("{e}: {:?}", page.unanswered(&tab).await);
        }
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let rule = json!({ "url": "*/poll?*", "action": mock(503, "") });
        let add = RuleChange::Add(serde_json::from_value(rule).unwrap());
        let added = page.context.change_request_rules(&tab, add).await;
        assert!(added.unwrap().is_ok());
        let from = now();
        // Time for more of each document's requests.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mocked = async {
            let mocked = page.mocked(&tab, documents);
            let Ok(all) = tokio::time::timeout(Duration::from_secs(1), mocked).await else {
                let unanswered = page.unanswered(&tab).await;
                return (page.mocked(&tab, documents).await, unanswered);
            };
            (all, Vec::new())
        };
        let (mocked, unanswered) = mocked.await;
        assert_eq!(page.polls_since(from), 0, "/{path} after {wait} ms");
        assert_eq!(mocked, documents, "/{path} after {wait} ms: {unanswered:?}");
        page.context.close_tab(&tab).await.unwrap();
    }
}

/// The browser gives a document its way to the network just before it shows
/// it. One on its way there when the first rule comes must not keep the way
/// without rules.
#[tokio::test]
async fn the_first_rule_reaches_a_document_on_its_way() {
    first_rules_while_documents_come(false).await;
}

#[tokio::test]
async fn the_first_rule_reaches_a_frame_with_its_own_renderer_on_its_way() {
    first_rules_while_documents_come(true).await;
}

/// Chromium holds nothing of a frame that comes from a renderer of its own to
/// its page's until it is told to again.
#[tokio::test]
async fn rules_reach_a_frame_that_comes_back_to_its_pages_site() {
    let page = Page::open(true).await;
    for before in [true, true, true, false, false, false] {
        let tab = page.context.open_tab(None).await.unwrap();
        let returns = format!("{}/returns", page.base);
        let rule = json!({ "url": "*/poll?*", "action": mock(503, "") });
        let add = RuleChange::Add(serde_json::from_value(rule).unwrap());
        if !before {
            page.context.navigate(&tab, &returns).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let added = page.context.change_request_rules(&tab, add).await;
        assert!(added.unwrap().is_ok());
        if before {
            page.context.navigate(&tab, &returns).await.unwrap();
        }
        let mocked = page.mocked(&tab, "1").await;
        assert_eq!(mocked, "1", "rule first: {before}");
        // Those it sent before are out of reach.
        let from = now();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(page.polls_since(from), 0, "rule first: {before}");
        page.context.close_tab(&tab).await.unwrap();
    }
}

#[tokio::test]
async fn a_frame_that_hangs_does_not_keep_a_first_rule_away() {
    let page = Page::open(true).await;
    let stuck = format!("{}/stuck", page.base);
    page.context.navigate(&page.tab, &stuck).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    page.add("*/poll?*", None, mock(503, "")).await;
    let from = now();
    assert_eq!(page.mocked(&page.tab, "1").await, "1");
    assert_eq!(page.polls_since(from), 0);
}

/// Chromium holds nothing more of a page once it closes its tab, and lets what
/// it sends then go.
#[tokio::test]
async fn a_pages_last_requests_meet_the_rules() {
    let page = Page::open(true).await;
    let url = format!("{}/bye", page.base);
    let last = || page.requests("/bye/beacon").len() + page.requests("/bye/fetch").len();
    let close = async |tab: &TabId| {
        let closed = page.context.close_tab(tab);
        let closed = tokio::time::timeout(Duration::from_secs(5), closed).await;
        closed.expect("closed at once").unwrap();
    };
    let open = async |button: Option<&str>| {
        let tab = page.context.open_tab(None).await.unwrap();
        let rule = json!({ "url": "*/bye/*", "action": "block" });
        let add = RuleChange::Add(serde_json::from_value(rule).unwrap());
        let added = page.context.change_request_rules(&tab, add).await;
        assert!(added.unwrap().is_ok());
        page.context.navigate(&tab, &url).await.unwrap();
        if let Some(button) = button {
            let text = page.context.snapshot(&tab).await.unwrap().text;
            let (_, found) = text.split_once(&format!("\"{button}\" [ref=")).unwrap();
            // The one that asks answers the click with its dialog.
            let _ = page
                .context
                .click(&tab, found.split(']').next().unwrap())
                .await;
        }
        tab
    };
    let tab = page.context.open_tab(Some(&url)).await.unwrap();
    close(&tab).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut goodbyes = 0;
    while goodbyes < 2 {
        let late = tokio::time::Instant::now() > deadline;
        assert!(!late, "the page says goodbye: {goodbyes}");
        tokio::time::sleep(Duration::from_millis(20)).await;
        goodbyes += last();
    }

    // Once someone used it, the page asks whether to leave.
    for button in [None, Some("Edit"), Some("Ask")] {
        let tab = open(button).await;
        let mut events = page.context.events().unwrap();
        close(&tab).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(last(), 0, "closed, {button:?}");
        let heard: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        let heard = heard.iter().map(|e| format!("{:?}", e.kind));
        let heard: Vec<_> = heard.collect();
        assert!(heard.last().unwrap().contains("Closed"), "{heard:?}");
        assert!(!heard.concat().contains("about:blank"), "{heard:?}");
    }

    // A close goes on without its caller.
    let tab = open(None).await;
    let dropped = page.context.close_tab(&tab);
    let _ = tokio::time::timeout(Duration::from_millis(1), dropped).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while page.context.tab_info(&tab).await.is_ok() {
        let late = tokio::time::Instant::now() > deadline;
        assert!(!late, "the tab stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(last(), 0, "closed without its caller");

    for freeze in [false, true] {
        let tab = open(None).await;
        if freeze {
            let frozen = page.context.freeze_idle(Duration::ZERO).await.unwrap();
            assert!(frozen.contains(&tab));
        }
        let unloaded = page.context.unload_idle(Duration::ZERO).await.unwrap();
        assert!(unloaded.contains(&tab));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(last(), 0, "unloaded, frozen: {freeze}");
        let info = page.context.tab_info(&tab).await.unwrap();
        assert_eq!((info.url, info.title.as_str()), (url.clone(), "Bye"));
        let list = page.context.change_request_rules(&tab, RuleChange::List);
        let rules = list.await.unwrap().unwrap().rules;
        assert_eq!(rules[0].matched, 2, "unloaded, frozen: {freeze}");
        let network = format!("{:?}", page.context.network(&tab).await.unwrap());
        let console = format!("{:?}", page.context.console(&tab).await.unwrap());
        assert!(!(network + &console).contains(".invalid"), "{console}");
    }
}

/// The blank page a tab with rules is left for is no page of its own.
#[tokio::test]
async fn a_page_that_is_left_gives_its_setup_to_no_blank_page() {
    let page = Page::open(true).await;
    let rule = json!({ "url": "*/never", "action": "block" });
    page.change(RuleChange::Add(serde_json::from_value(rule).unwrap()))
        .await;
    let source = format!("fetch('{}/setup'); if (!location.host) throw 1", page.base);
    let script = serde_json::from_value(json!({ "script": { "source": source } })).unwrap();
    let added = page
        .context
        .change_setup(&page.tab, SetupChange::Add(script));
    added.await.unwrap().unwrap();
    let url = format!("{}/bye", page.base);
    page.context.navigate(&page.tab, &url).await.unwrap();
    assert_eq!(page.sent("/setup").await.len(), 1);
    let unloaded = page.context.unload_idle(Duration::ZERO).await.unwrap();
    assert!(unloaded.contains(&page.tab));
    let list = page.context.change_setup(&page.tab, SetupChange::List);
    let list = format!("{:?}", list.await.unwrap().unwrap());
    assert!(list.contains("error: None"), "{list}");
    // Loads it again, with the script.
    page.context.snapshot(&page.tab).await.unwrap();
    assert_eq!(page.sent("/setup").await.len(), 1);
    page.context.close_tab(&page.tab).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(page.requests("/setup").is_empty(), "once for each load");
}
