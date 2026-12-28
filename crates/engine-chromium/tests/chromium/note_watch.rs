//! #1058: a tab says when its note markers have to be set again, as a noted
//! element left the page or a missing one may be back, and says nothing while
//! nothing changed.

use std::time::Duration;

use clast_browser_engine::{
    Context, Engine, MarkerPlacement, MarkerTarget, PageScriptValue, TabEvent, TabEventKind, TabId,
};
use clast_browser_engine_chromium::{
    Chromium, ChromiumContext, LaunchOptions, default_cache_dir, ensure_chrome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast::Receiver;

/// Longer than a tab waits between two requests for its markers.
const QUIET: Duration = Duration::from_secs(2);

struct Page {
    _chromium: Chromium,
    context: ChromiumContext,
    events: Receiver<TabEvent>,
    tab: TabId,
}

async fn open(url: &str, site_per_process: bool) -> Page {
    let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
        .await
        .unwrap()
        .unwrap();
    let opts = LaunchOptions {
        no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
        isolate_sites: site_per_process,
        ..LaunchOptions::default()
    };
    let chromium = Chromium::launch(&exe, &opts).await.unwrap();
    let context = chromium.create_context().await.unwrap();
    let tab = context.open_tab(Some(url)).await.unwrap();
    let events = context.events().unwrap();
    Page {
        _chromium: chromium,
        context,
        events,
        tab,
    }
}

impl Page {
    /// Marks the elements with these labels. One the page does not have is a
    /// note without an element.
    async fn mark(&self, labels: &[&str]) -> MarkerPlacement {
        let page = self.context.snapshot(&self.tab).await.unwrap();
        let markers: Vec<_> = labels
            .iter()
            .filter_map(|label| {
                let after = page.text.split(&format!("{label:?} ")).nth(1)?;
                let r#ref = after.split_once("[ref=")?.1.split(']').next()?.to_owned();
                Some(MarkerTarget {
                    note: (*label).to_owned(),
                    r#ref,
                    ..MarkerTarget::default()
                })
            })
            .collect();
        let missing = markers.len() < labels.len();
        let revision = Some(page.revision);
        self.context
            .set_note_markers(&self.tab, revision, &markers, missing)
            .await
            .unwrap()
    }

    async fn run(&self, script: &str) {
        let ran = self
            .context
            .run_page_script(&self.tab, script, Duration::from_secs(5));
        let ran = ran.await.unwrap().1;
        let threw = matches!(ran, PageScriptValue::Threw(_));
        assert!(!threw, "{ran:?}");
    }

    /// Whether the tab asks for its markers within `wait`.
    async fn asks(&mut self, wait: Duration) -> bool {
        let asked = async {
            while self.events.recv().await.unwrap().kind != TabEventKind::NoteAnchorLost {}
        };
        tokio::time::timeout(wait, asked).await.is_ok()
    }

    async fn asks_soon(&mut self, why: &str) {
        assert!(self.asks(Duration::from_secs(5)).await, "{why}");
    }

    async fn rests(&mut self, why: &str) {
        assert!(!self.asks(QUIET).await, "{why}");
    }

    /// Sets the markers until the tab no longer asks for them, as a client
    /// does. It asks once more for what may have come before it watched.
    async fn settle(&mut self, labels: &[&str]) {
        for _ in 0..4 {
            self.mark(labels).await;
            if !self.asks(QUIET).await {
                return;
            }
        }
        panic!("the tab asks for its markers over and over");
    }
}

#[tokio::test]
async fn a_tab_asks_for_its_markers_when_a_noted_element_goes_and_comes_back() {
    let mut page = open(
        "data:text/html,<button>Save</button><button>Keep</button><p>Text</p>",
        false,
    )
    .await;
    assert_eq!(page.mark(&["Save", "Keep"]).await.drawn, ["Save", "Keep"]);
    page.run("document.querySelector('p').textContent = 'Else'; document.body.append('more')")
        .await;
    page.rests("both elements are there").await;

    // Moved, it is still there.
    page.run("saved = document.querySelector('button'); document.body.append(saved)")
        .await;
    page.rests("the element only moved").await;

    page.run("saved.remove()").await;
    page.asks_soon("the element left").await;
    page.settle(&["Save", "Keep"]).await;
    page.run("document.body.append(saved)").await;
    page.asks_soon("the element is back").await;
    assert_eq!(page.mark(&["Save", "Keep"]).await.drawn, ["Save", "Keep"]);
    page.rests("nothing is missing").await;

    page.settle(&["Save", "Never there"]).await;
    page.context
        .set_note_markers(&page.tab, None, &[], false)
        .await
        .unwrap();
    page.run("document.body.innerHTML = ''").await;
    page.rests("the tab has no markers").await;
}

/// The page never had the element in this document.
#[tokio::test]
async fn a_tab_asks_for_its_markers_when_another_element_does_the_same_job() {
    let mut page = open("data:text/html,<main></main>", false).await;
    page.settle(&["Save"]).await;
    page.run("document.querySelector('main').attachShadow({mode: 'open'}).innerHTML = '<p>.</p>'")
        .await;
    page.asks_soon("the page got a shadow tree").await;
    page.settle(&["Save"]).await;
    page.run(
        "document.querySelector('main').shadowRoot.querySelector('p').innerHTML = \
         '<button>Save</button>'",
    )
    .await;
    page.asks_soon("the element came in the shadow tree").await;
    assert_eq!(page.mark(&["Save"]).await.drawn, ["Save"]);
    page.run("document.querySelector('main').shadowRoot.querySelector('button').remove()")
        .await;
    page.asks_soon("it left the shadow tree").await;

    // Hidden, an element has no place in a snapshot: showing it brings it.
    page.run("document.body.innerHTML = '<button style=\"display: none\">Save</button>'")
        .await;
    page.settle(&["Save"]).await;
    page.run("document.querySelector('button').style.display = 'block'")
        .await;
    page.asks_soon("the element shows").await;
}

#[tokio::test]
async fn a_tab_asks_for_its_markers_about_closed_trees_and_forms() {
    // The closed tree stays when its element goes.
    let mut page = open("data:text/html,<body>", false).await;
    page.run(
        "document.body.innerHTML = '<div></div>'; \
         root = document.querySelector('div').attachShadow({mode: 'closed'}); \
         root.innerHTML = '<button>Save</button>'; saved = root.firstChild",
    )
    .await;
    page.settle(&["Save"]).await;
    page.run("saved.replaceWith('-')").await;
    page.asks_soon("the element left the closed tree").await;
    page.settle(&["Save"]).await;
    page.run("root.firstChild.replaceWith(saved)").await;
    page.asks_soon("the element is back in the closed tree")
        .await;

    // A form names its controls as if they were its own properties.
    page.run(
        "document.body.innerHTML = \
         '<form aria-label=Pay><input name=isConnected><input name=localName></form>'; \
         form = document.querySelector('form')",
    )
    .await;
    page.settle(&["Pay"]).await;
    page.run("form.remove()").await;
    page.asks_soon("the form left").await;
    page.settle(&["Pay"]).await;
}

/// Nothing in the document says that an element got a shadow tree.
#[tokio::test]
async fn a_tab_asks_for_its_markers_when_a_shadow_tree_brings_the_element() {
    let define = |mode: &str| {
        format!(
            "customElements.define('x-app', class extends HTMLElement {{ constructor() {{ \
                 super(); this.attachShadow({{mode: '{mode}'}}).innerHTML = \
                     '<button>Save</button>'; }} }})"
        )
    };
    for (host, attach) in [
        ("<x-app>Wait</x-app>", define("open")),
        ("<x-app></x-app>", define("closed")),
        (
            "<p><span></span></p>",
            "document.querySelector('span').attachShadow({mode: 'open'}).innerHTML = \
             '<button>Save</button>'"
                .into(),
        ),
    ] {
        let url = format!("data:text/html,<!doctype html><body>{host}");
        let mut page = open(&url, false).await;
        page.settle(&["Save"]).await;
        page.rests("nothing changed").await;
        page.run(&attach).await;
        page.asks_soon(&format!("{host} got its tree")).await;
        assert_eq!(page.mark(&["Save"]).await.drawn, ["Save"], "{host}");
        page.rests("nothing is missing").await;
    }
    // Here no size tells: the host is inline, and the body as high as the view.
    let url = format!("http://127.0.0.1:{}/app", frames().await);
    let mut page = open(&url, false).await;
    page.settle(&["Save"]).await;
    page.run("import('/app.js').then(() => null)").await;
    page.asks_soon("a script loaded").await;
    assert_eq!(page.mark(&["Save"]).await.drawn, ["Save"]);
}

/// A page that never rests costs a snapshot a second, and only while a note
/// has no element.
#[tokio::test]
async fn a_busy_page_asks_for_missing_notes_at_most_once_a_second() {
    let mut page = open(
        "data:text/html,<button>Save</button><i></i><script>\
         setInterval(() => document.querySelector('i').textContent = performance.now(), 10)\
         </script>",
        false,
    )
    .await;
    page.mark(&["Save"]).await;
    page.rests("its element is there").await;
    page.mark(&["Save", "Never there"]).await;
    let mut asked = 0;
    let end = tokio::time::Instant::now() + Duration::from_secs(4);
    while let Some(left) = end.checked_duration_since(tokio::time::Instant::now()) {
        if page.asks(left).await {
            asked += 1;
            page.mark(&["Save", "Never there"]).await;
        }
    }
    assert!((2..=5).contains(&asked), "asked {asked} times in 4 s");
}

/// `localhost` and `127.0.0.1` are different sites.
async fn frames() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let listens = "<script>onmessage = (e) => eval(e.data)</script>";
                let path = request.split(' ').nth(1);
                let kind = match path {
                    Some("/app.js") => "text/javascript",
                    _ => "text/html",
                };
                let body = match path {
                    Some("/app") => "<x-app>Wait</x-app>".to_owned(),
                    Some("/app.js") => "customElements.define('x-app', class extends HTMLElement {
                        constructor() {
                            super();
                            this.attachShadow({mode: 'open'}).innerHTML = '<button>Save</button>';
                        } })"
                        .to_owned(),
                    Some("/frame") => format!("<button>Save</button>{listens}"),
                    Some("/empty") => format!("<main></main>{listens}"),
                    _ => format!("<iframe src='http://localhost:{port}/frame'></iframe>"),
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

/// The page's records leave out what happens in a frame, and the frame's what
/// happens in a shadow tree.
#[tokio::test]
async fn a_tab_asks_for_its_markers_when_a_noted_element_leaves_a_shadow_tree_in_a_frame() {
    let mut page = open(
        "data:text/html,<iframe srcdoc=\"<div></div><script>\
         const root = document.querySelector('div').attachShadow({mode: 'open'});\
         root.innerHTML = '<button>Save</button>';\
         onmessage = () => root.firstChild.remove()</script>\"></iframe>",
        false,
    )
    .await;
    assert_eq!(page.mark(&["Save"]).await.hidden, ["Save"]);
    page.rests("its element is there").await;
    page.run("document.querySelector('iframe').contentWindow.postMessage('', '*')")
        .await;
    page.asks_soon("the element left the tree").await;
}

async fn a_note_in_a_frame(site_per_process: bool) {
    let port = frames().await;
    let mut page = open(&format!("http://127.0.0.1:{port}/"), site_per_process).await;
    let tell = |script: &str| {
        format!("document.querySelector('iframe').contentWindow.postMessage({script:?}, '*')")
    };
    assert_eq!(page.mark(&["Save"]).await.hidden, ["Save"]);
    page.rests("its element is there").await;
    page.run(&tell("document.querySelector('button').remove()"))
        .await;
    page.asks_soon("the element left the frame").await;
    page.settle(&["Save"]).await;
    page.run(&tell("document.body.innerHTML = '<button>Save</button>'"))
        .await;
    page.asks_soon("the element is back in the frame").await;
    assert_eq!(page.mark(&["Save"]).await.hidden, ["Save"]);
    page.settle(&["Save"]).await;

    page.run(&format!(
        "document.querySelector('iframe').src = 'http://localhost:{port}/empty'"
    ))
    .await;
    page.asks_soon("the frame shows another page").await;
    page.settle(&["Save"]).await;
    page.run(&format!(
        "document.querySelector('iframe').src = 'http://localhost:{port}/frame'"
    ))
    .await;
    page.asks_soon("the frame shows its page again").await;
    assert_eq!(page.mark(&["Save"]).await.hidden, ["Save"]);
    page.settle(&["Save"]).await;
    page.run("document.querySelector('iframe').remove()").await;
    page.asks_soon("the frame left the page").await;
}

#[tokio::test]
async fn a_tab_asks_for_its_markers_when_a_noted_element_leaves_its_frame() {
    tokio::join!(a_note_in_a_frame(false), a_note_in_a_frame(true));
}
