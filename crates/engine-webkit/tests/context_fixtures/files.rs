//! Downloads and file pickers, answered by an app (#533).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, Context, DOWNLOAD_STARTED, Engine,
    EngineError, FileActivity, FileOutcome, SecretValue, TabEventKind, TabId, TabInfo, UploadFile,
};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use super::ref_of;

const REPORT: &str = "a,b\n1,2\n";

/// `/report` is text sent as an attachment, `/data` a type WebKit cannot
/// show, and `/cut` ends before its body is whole.
const PAGE: &str = "<title>Files</title>\
    <a href=/report>Report</a> <a href=/data>Data</a> <a href=/cut>Cut</a> \
    <a href=/other download=named.txt>Named</a> \
    <a href=/report target=_blank>Report in a tab</a> \
    <button onclick=\"const a = document.createElement('a'); a.download = 'made.txt'; \
    a.href = window.URL.createObjectURL(new Blob(['made here'])); a.click()\">Made</button> \
    <input type=file aria-label=One onchange=\"told('one', this)\" oncancel=\"told('no one')\">\
    <input type=file aria-label=Many multiple onchange=\"told('many', this)\">\
    <input type=file aria-label=Folder webkitdirectory oncancel=\"told('no folder')\">\
    <div id=host></div><button onclick=\"const page = window.open('').document; \
    page.write(`<title>Written</title><a href='${location.origin}/report'>Written report</a>\
    <a href='${location.origin}/other' download='named.txt'>Written name</a>`); page.close()\">Write</button>\
    <p id=out></p><script>host.attachShadow({mode: 'open'}).innerHTML = \
    '<input type=file aria-label=Shadow>'; const inner = host.shadowRoot.firstChild; \
    document.addEventListener('cancel', () => told('no one'), true); \
    inner.onchange = () => told('shadow', inner); inner.oncancel = () => told('no shadow');async function told(what, input) {\
    const files = [...(input?.files ?? [])].map(async f => f.name + '=' + await f.text());\
    out.textContent = what + ' ' + (await Promise.all(files)).join() }</script>";

/// Two file inputs in frames without a site of their own. The first frame goes
/// with a click on Drop, the second as soon as its input is clicked.
const FRAMED: &str = "<style>body{margin:0}iframe{border:0;width:400px;height:100px;display:block}\
    </style><iframe sandbox=allow-scripts srcdoc=\"<body style=margin:0>\
    <input type=file style='width:400px;height:100px'>\"></iframe>\
    <iframe sandbox=allow-scripts srcdoc=\"<body style=margin:0>\
    <input type=file style='width:400px;height:100px' onclick=parent.postMessage(1,'*')>\"></iframe>\
    <button onclick=\"document.querySelector('iframe').remove()\">Drop</button>\
    <script>onmessage = () => document.querySelectorAll('iframe')[1].remove()</script>";

async fn site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let attached = "Content-Disposition: attachment; filename=\"report.csv\"\r\n";
                let (kind, extra, body) = match request.split(' ').nth(1).unwrap_or("/") {
                    "/report" => ("text/plain", attached, REPORT),
                    "/data" | "/cut" => ("application/octet-stream", "", REPORT),
                    "/framed" => ("text/html", "", FRAMED),
                    "/none" => ("", "", ""),
                    "/other" => ("text/html", "", "<title>Other</title>other"),
                    _ => ("text/html", "", PAGE),
                };
                let length = body.len()
                    + if request.starts_with("GET /cut") {
                        9
                    } else {
                        0
                    };
                let status = match request.starts_with("GET /none") {
                    true => "204 No Content",
                    false => "200 OK",
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{extra}\
                     Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = stream.write_all(head.as_bytes()).await;
            });
        }
    });
    origin
}

#[derive(Debug)]
enum Heard {
    Asked {
        tab: TabId,
        origin: String,
        want: AppWant,
        answer: oneshot::Sender<AppAnswer>,
    },
    /// The page or its download went before an answer.
    Gone,
    Reported(FileActivity, FileOutcome),
}

struct App {
    heard: mpsc::UnboundedSender<Heard>,
    attached: watch::Sender<AppState>,
    next: AtomicU64,
    /// How often a tab left its document.
    left: Arc<AtomicU64>,
}

impl AppRequests for App {
    fn attached(&self) -> watch::Receiver<AppState> {
        self.attached.subscribe()
    }

    fn request(
        &self,
        tab: &TabId,
        origin: String,
        want: AppWant,
        _: &[String],
    ) -> Option<AppDecision> {
        let (answer, answered) = oneshot::channel();
        let asked = Heard::Asked {
            tab: tab.clone(),
            origin,
            want,
            answer,
        };
        self.heard.send(asked).ok()?;
        let heard = self.heard.clone();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        Some(AppDecision::new(id, answered, move || {
            heard.send(Heard::Gone).is_ok()
        }))
    }

    fn cancel(&self, tab: Option<&TabId>) {
        if tab.is_some() {
            self.left.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn report(&self, _: &TabId, what: FileActivity, how: FileOutcome, _: Option<u64>) {
        let _ = self.heard.send(Heard::Reported(what, how));
    }
}

/// Counts how often a tab of `context` leaves its document.
pub(super) fn count_left(context: &WebKitContext) -> Arc<AtomicU64> {
    let left = Arc::<AtomicU64>::default();
    context.set_app_requests(Arc::new(App {
        heard: mpsc::unbounded_channel().0,
        attached: watch::Sender::new(AppState::Attached),
        next: AtomicU64::new(1),
        left: left.clone(),
    }));
    left
}

struct Site {
    context: WebKitContext,
    attached: watch::Sender<AppState>,
    left: Arc<AtomicU64>,
    heard: Mutex<mpsc::UnboundedReceiver<Heard>>,
    origin: String,
}

impl Site {
    async fn new(engine: &WebKitEngine) -> Self {
        let context = engine.create_context().await.unwrap();
        let (sender, heard) = mpsc::unbounded_channel();
        let attached = watch::Sender::new(AppState::Attached);
        let left = Arc::<AtomicU64>::default();
        context.set_app_requests(Arc::new(App {
            heard: sender,
            attached: attached.clone(),
            next: AtomicU64::new(1),
            left: left.clone(),
        }));
        Self {
            context,
            attached,
            left,
            heard: Mutex::new(heard),
            origin: site().await,
        }
    }

    async fn open(&self) -> TabId {
        self.context.open_tab(Some(&self.origin)).await.unwrap()
    }

    async fn click(&self, tab: &TabId, name: &str) {
        let page = self.context.snapshot(tab).await.unwrap().text;
        let name = format!("\"{name}\"");
        let line = page.lines().find(|line| line.contains(&name));
        let line = line.unwrap_or_else(|| panic!("no {name}: {page}"));
        self.context.click(tab, ref_of(line)).await.unwrap();
    }

    async fn heard(&self) -> Heard {
        let mut heard = self.heard.lock().await;
        let next = tokio::time::timeout(Duration::from_secs(10), heard.recv());
        next.await.expect("the app hears of it").unwrap()
    }

    /// The next question, with its answer's sender.
    async fn asked(&self, by: &TabId, wanted: AppWant) -> oneshot::Sender<AppAnswer> {
        match self.heard().await {
            Heard::Asked {
                tab,
                origin,
                want,
                answer,
            } => {
                assert_eq!((&tab, &origin, &want), (by, &self.origin, &wanted));
                answer
            }
            other => panic!("expected {wanted:?}, heard {other:?}"),
        }
    }

    async fn reported(&self, what: FileActivity, how: FileOutcome) {
        let heard = self.heard().await;
        let as_wanted = matches!(&heard, Heard::Reported(w, h) if (*w, *h) == (what, how));
        assert!(as_wanted, "expected {what:?} {how:?}, heard {heard:?}");
    }

    async fn gone(&self) {
        let heard = self.heard().await;
        assert!(matches!(heard, Heard::Gone), "{heard:?}");
    }

    async fn quiet(&self) {
        let heard = self.heard.lock().await.try_recv();
        assert!(heard.is_err(), "{heard:?}");
    }

    fn download(&self, path: &str, name: &str) -> AppWant {
        AppWant::Download {
            url: format!("{}{path}", self.origin),
            filename: name.into(),
        }
    }

    async fn shows(&self, tab: &TabId, wanted: &str) {
        for _ in 0..400 {
            let page = self.context.snapshot(tab).await.unwrap().text;
            if page.contains(wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let page = self.context.snapshot(tab).await.unwrap().text;
        panic!("no {wanted}: {page}");
    }
}

fn save(path: &Path, replace: bool) -> AppAnswer {
    let path = SecretValue(path.to_str().unwrap().into());
    AppAnswer::Save { path, replace }
}

pub(super) async fn exercise_files(engine: &WebKitEngine) {
    a_download_is_saved_after_a_yes_and_a_no_leaves_nothing(engine).await;
    a_tab_opened_for_a_download_closes_and_its_opener_asks(engine).await;
    a_download_goes_on_without_its_tab(engine).await;
    chosen_files_reach_the_page_and_a_no_cancels(engine).await;
    without_an_app_an_attachment_shows_as_before(engine).await;
    an_app_hears_what_was_refused_while_nobody_answered(engine).await;
}

async fn a_download_is_saved_after_a_yes_and_a_no_leaves_nothing(engine: &WebKitEngine) {
    let site = Site::new(engine).await;
    let folder = tempfile::tempdir().unwrap();
    let names = || std::fs::read_dir(folder.path()).unwrap().count();
    let tab = site.open().await;
    let before = site.context.tab_info(&tab).await.unwrap();

    site.click(&tab, "Report").await;
    let answer = site
        .asked(&tab, site.download("/report", "report.csv"))
        .await;
    answer.send(AppAnswer::Refuse).unwrap();
    site.gone().await;
    assert_eq!(names(), 0);

    let file = folder.path().join("report.csv");
    for (link, path, name) in [
        ("Report", "/report", "report.csv"),
        ("Data", "/data", "data"),
    ] {
        site.click(&tab, link).await;
        let answer = site.asked(&tab, site.download(path, name)).await;
        answer.send(save(&file, false)).unwrap();
        // The second finds the first there.
        let saved = match link {
            "Report" => FileOutcome::Finished,
            _ => FileOutcome::Failed,
        };
        site.reported(FileActivity::Download, saved).await;
        site.gone().await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), REPORT);
    }
    std::fs::write(&file, "old").unwrap();
    site.click(&tab, "Report").await;
    let answer = site
        .asked(&tab, site.download("/report", "report.csv"))
        .await;
    answer.send(save(&file, true)).unwrap();
    site.reported(FileActivity::Download, FileOutcome::Finished)
        .await;
    site.gone().await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), REPORT);
    assert_eq!(names(), 1);

    // The page itself makes this one, and names the other.
    site.click(&tab, "Named").await;
    let answer = site.asked(&tab, site.download("/other", "named.txt")).await;
    answer.send(AppAnswer::Refuse).unwrap();
    site.gone().await;
    site.click(&tab, "Made").await;
    let Heard::Asked { want, answer, .. } = site.heard().await else {
        panic!("a blob asks");
    };
    let named = matches!(&want, AppWant::Download { filename, .. } if filename == "made.txt");
    assert!(named, "{want:?}");
    let made = folder.path().join("made.txt");
    answer.send(save(&made, false)).unwrap();
    site.reported(FileActivity::Download, FileOutcome::Finished)
        .await;
    site.gone().await;
    assert_eq!(std::fs::read_to_string(&made).unwrap(), "made here");

    site.click(&tab, "Cut").await;
    let answer = site.asked(&tab, site.download("/cut", "cut")).await;
    answer
        .send(save(&folder.path().join("cut"), false))
        .unwrap();
    site.reported(FileActivity::Download, FileOutcome::Failed)
        .await;
    site.gone().await;
    assert_eq!(names(), 2);

    // The address of a download is no page, and a tab for it does not open.
    let report = format!("{}/report", site.origin);
    let went = site.context.navigate(&tab, &report).await;
    let started =
        matches!(&went, Err(EngineError::NavigationFailed(why)) if why == DOWNLOAD_STARTED);
    assert!(started, "{went:?}");
    let answer = site
        .asked(&tab, site.download("/report", "report.csv"))
        .await;
    drop(answer);
    site.gone().await;
    // A typed address of another site is that site's download.
    let other = self::site().await;
    let went = site
        .context
        .navigate(&tab, &format!("{other}/report"))
        .await;
    assert!(went.is_err(), "{went:?}");
    let Heard::Asked { origin, answer, .. } = site.heard().await else {
        panic!("an address asks");
    };
    assert_eq!(origin, other);
    drop(answer);
    site.gone().await;
    let opened = site.context.open_tab(Some(&report)).await;
    assert!(opened.is_err(), "{opened:?}");
    site.quiet().await;

    let after = site.context.tab_info(&tab).await.unwrap();
    let page = |info: &TabInfo| (info.url.clone(), info.title.clone(), info.revision);
    assert_eq!(page(&after), page(&before), "the page stays");
    println!("a_download_is_saved_after_a_yes_and_a_no_leaves_nothing passed");
}

async fn a_tab_opened_for_a_download_closes_and_its_opener_asks(engine: &WebKitEngine) {
    let site = Site::new(engine).await;
    let mut events = site.context.events().unwrap();
    let tab = site.open().await;
    site.click(&tab, "Report in a tab").await;
    let answer = site
        .asked(&tab, site.download("/report", "report.csv"))
        .await;
    answer.send(AppAnswer::Refuse).unwrap();
    site.gone().await;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.kind == TabEventKind::Closed {
                return event.tab;
            }
        }
    });
    assert_ne!(closed.await.expect("the empty tab closes"), tab);
    assert_eq!(site.context.list_tabs().await.unwrap().len(), 1);

    // One that its opener wrote is a page of the opener's site, and stays.
    site.click(&tab, "Write").await;
    let written = loop {
        let tabs = site.context.list_tabs().await.unwrap();
        if let Some((written, _)) = tabs.into_iter().find(|(id, _)| *id != tab) {
            break written;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    site.shows(&written, "Written name").await;
    for (link, path, name) in [
        ("Written report", "/report", "report.csv"),
        ("Written name", "/other", "named.txt"),
    ] {
        site.click(&written, link).await;
        let answer = site.asked(&written, site.download(path, name)).await;
        drop(answer);
        site.gone().await;
    }
    assert_eq!(site.context.list_tabs().await.unwrap().len(), 2);
    println!("a_tab_opened_for_a_download_closes_and_its_opener_asks passed");
}

async fn a_download_goes_on_without_its_tab(engine: &WebKitEngine) {
    let site = Site::new(engine).await;
    let folder = tempfile::tempdir().unwrap();
    let tab = site.open().await;
    let _other = site.open().await;
    site.click(&tab, "Report").await;
    let answer = site
        .asked(&tab, site.download("/report", "report.csv"))
        .await;
    site.context.close_tab(&tab).await.unwrap();
    let file = folder.path().join("report.csv");
    answer.send(save(&file, false)).unwrap();
    site.reported(FileActivity::Download, FileOutcome::Finished)
        .await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), REPORT);
    println!("a_download_goes_on_without_its_tab passed");
}

async fn chosen_files_reach_the_page_and_a_no_cancels(engine: &WebKitEngine) {
    let site = Site::new(engine).await;
    let folder = tempfile::tempdir().unwrap();
    let paths = ["a.txt", "b.txt"].map(|name| {
        let path = folder.path().join(name);
        std::fs::write(&path, name.to_uppercase()).unwrap();
        SecretValue(path.to_str().unwrap().into())
    });
    let files = |multiple| AppWant::Files { multiple };
    let tab = site.open().await;

    site.click(&tab, "One").await;
    let answer = site.asked(&tab, files(false)).await;
    answer.send(AppAnswer::Refuse).unwrap();
    site.gone().await;
    site.shows(&tab, "no one").await;

    site.click(&tab, "One").await;
    let answer = site.asked(&tab, files(false)).await;
    let paths = paths.to_vec();
    let first = paths[..1].to_vec();
    answer.send(AppAnswer::Files { paths: first }).unwrap();
    site.gone().await;
    site.shows(&tab, "one a.txt=A.TXT").await;

    site.click(&tab, "Many").await;
    let answer = site.asked(&tab, files(true)).await;
    answer.send(AppAnswer::Files { paths }).unwrap();
    site.gone().await;
    site.shows(&tab, "many a.txt=A.TXT,b.txt=B.TXT").await;

    // An agent's files stay, though the panel its click opened then closes.
    // The next cancel is the page's again.
    for (input, what) in [("One", "one"), ("Shadow", "shadow")] {
        site.click(&tab, input).await;
        let answer = site.asked(&tab, files(false)).await;
        let page = site.context.snapshot(&tab).await.unwrap().text;
        let name = format!("\"{input}\"");
        let line = page.lines().find(|line| line.contains(&name)).unwrap();
        let brought = UploadFile {
            name: "c.txt".into(),
            mime: "text/plain".into(),
            bytes: b"C".to_vec().into(),
        };
        let r = ref_of(line);
        site.context.upload(&tab, r, &[brought]).await.unwrap();
        let has = format!("{what} c.txt=C");
        site.shows(&tab, &has).await;
        drop(answer);
        site.gone().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        site.shows(&tab, &has).await;
        site.click(&tab, input).await;
        drop(site.asked(&tab, files(false)).await);
        site.gone().await;
        site.shows(&tab, &format!("no {what}")).await;
    }

    site.click(&tab, "Folder").await;
    site.reported(FileActivity::FilePicker, FileOutcome::Refused)
        .await;
    site.shows(&tab, "no folder").await;

    // A picker goes with its frame, with its page, and with its tab.
    let framed = format!("{}/framed", site.origin);
    site.context.navigate(&tab, &framed).await.unwrap();
    for y in [150., 50.] {
        for press in [Mouse::Down([50., y]), Mouse::Up([50., y])] {
            site.context.mouse(&tab, press).await.unwrap();
        }
        let Heard::Asked { origin, answer, .. } = site.heard().await else {
            panic!("a frame asks");
        };
        assert_eq!(origin, "null");
        if y == 50. {
            // Longer than the frame is looked at again.
            tokio::time::sleep(Duration::from_millis(700)).await;
            site.quiet().await;
            site.click(&tab, "Drop").await;
        }
        site.gone().await;
        drop(answer);
    }
    site.context.navigate(&tab, &site.origin).await.unwrap();
    site.click(&tab, "One").await;
    let _answer = site.asked(&tab, files(false)).await;
    site.context.reload(&tab).await.unwrap();
    site.gone().await;
    site.click(&tab, "One").await;
    let _answer = site.asked(&tab, files(false)).await;
    site.context.close_tab(&tab).await.unwrap();
    site.gone().await;
    site.quiet().await;
    println!("chosen_files_reach_the_page_and_a_no_cancels passed");
}

async fn without_an_app_an_attachment_shows_as_before(engine: &WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let origin = site().await;
    let tab = context.open_tab(Some(&origin)).await.unwrap();
    context
        .navigate(&tab, &format!("{origin}/report"))
        .await
        .unwrap();
    let page = context.snapshot(&tab).await.unwrap().text;
    assert!(page.contains("a,b"), "{page}");
    let data = context.navigate(&tab, &format!("{origin}/data")).await;
    assert!(
        matches!(data, Err(EngineError::NavigationFailed(_))),
        "{data:?}"
    );
    println!("without_an_app_an_attachment_shows_as_before passed");
}

/// As the apps of an agent's workspace come and go (#533).
async fn an_app_hears_what_was_refused_while_nobody_answered(engine: &WebKitEngine) {
    let site = Site::new(engine).await;
    let tab = site.open().await;
    let left = || site.left.load(Ordering::Relaxed);
    let before = left();
    site.context.reload(&tab).await.unwrap();
    assert_eq!(left(), before + 1, "another document ends its questions");
    // An answer without a document is no download.
    let none = format!("{}/none", site.origin);
    let _ = site.context.navigate(&tab, &none).await;
    site.quiet().await;
    site.attached.send_replace(AppState::Detached);
    let _ = site.context.navigate(&tab, &none).await;
    site.quiet().await;
    site.click(&tab, "Data").await;
    site.reported(FileActivity::Download, FileOutcome::NoApp)
        .await;
    site.click(&tab, "Report").await;
    site.shows(&tab, "a,b").await;
    site.quiet().await;
    println!("an_app_hears_what_was_refused_while_nobody_answered passed");
}
