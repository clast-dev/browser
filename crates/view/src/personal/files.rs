//! Asks the window about the downloads and file pickers of the person's own
//! Chromium tabs (#533). The service has no part in it, also for a tab that
//! an agent has: only the person says where a file goes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, TabId,
    download_name,
};
use tokio::sync::{mpsc, oneshot, watch};

/// How many questions of one tab may be open. A download runs while its
/// question waits, so a page could otherwise fill the disk.
const MAX_OPEN: usize = 4;

/// One question of a page, open until [`FileAnswers::answer`] or
/// [`FileEvent::Ended`].
#[derive(Debug, Clone, PartialEq)]
pub struct FileRequest {
    pub id: u64,
    pub tab: TabId,
    /// The origin of the document that asked, `null` for an opaque one.
    pub origin: String,
    pub want: AppWant,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileEvent {
    Asked(FileRequest),
    /// The request is over without an answer: its page, tab or browser went.
    Ended(u64),
    /// The download of this request is where the answer put it, or it failed,
    /// also before an answer.
    Saved(u64, bool),
}

/// The window's end of the open questions.
#[derive(Clone)]
pub struct FileAnswers(pub(super) Arc<Desk>);

impl FileAnswers {
    /// False if the request is over.
    pub fn answer(&self, request: u64, answer: AppAnswer) -> bool {
        self.0.answer(request, answer)
    }
}

pub(super) struct Desk {
    events: mpsc::UnboundedSender<FileEvent>,
    open: Mutex<HashMap<u64, Open>>,
    next: AtomicU64,
}

struct Open {
    tab: TabId,
    /// The browser context, as [`Sink::context`] has it.
    context: u64,
    want: FileActivity,
    /// None once a yes to a download went out, until its file is there.
    answer: Option<oneshot::Sender<AppAnswer>>,
}

impl Desk {
    pub(super) fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<FileEvent>) {
        let (events, received) = mpsc::unbounded_channel();
        let desk = Self {
            events,
            open: Mutex::default(),
            next: AtomicU64::new(1),
        };
        (Arc::new(desk), received)
    }

    fn open(&self) -> MutexGuard<'_, HashMap<u64, Open>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn number(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn tell(&self, event: FileEvent) {
        let _ = self.events.send(event);
    }

    /// What answers the pages of one browser context, and its number here.
    pub(super) fn sink(self: &Arc<Self>) -> (Arc<dyn AppRequests>, u64) {
        let context = self.number();
        let sink = Sink {
            desk: self.clone(),
            context,
            attached: watch::channel(AppState::Attached).0,
        };
        (Arc::new(sink), context)
    }

    fn answer(&self, request: u64, answer: AppAnswer) -> bool {
        let mut open = self.open();
        let Some(asked) = open.get_mut(&request) else {
            return false;
        };
        let Some(sender) = asked.answer.take() else {
            return false;
        };
        if !matches!(answer, AppAnswer::Save { .. }) {
            open.remove(&request);
        }
        sender.send(answer).is_ok()
    }

    /// Ends the open requests that match. A download that runs goes on.
    fn end(&self, matches: impl Fn(&Open) -> bool) {
        let ended = self
            .open()
            .extract_if(|_, asked| asked.answer.is_some() && matches(asked))
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        for id in ended {
            self.tell(FileEvent::Ended(id));
        }
    }

    /// The tab closed.
    pub(super) fn closed(&self, tab: &TabId) {
        self.end(|asked| &asked.tab == tab);
    }

    /// The files of `tab`'s input came another way.
    pub(super) fn uploaded(&self, tab: &TabId) {
        self.end(|asked| &asked.tab == tab && asked.want == FileActivity::FilePicker);
    }

    /// Whether a file of `context` is still on its way to where the person
    /// wants it.
    pub(super) fn saving(&self, context: u64) -> bool {
        let open = self.open();
        open.values()
            .any(|asked| asked.context == context && asked.answer.is_none())
    }

    /// The engine is done with `request`, whatever became of it.
    fn gone(&self, request: u64) -> bool {
        let Some(asked) = self.open().remove(&request) else {
            return false;
        };
        self.tell(match asked.want {
            FileActivity::Download => FileEvent::Saved(request, false),
            _ => FileEvent::Ended(request),
        });
        asked.answer.is_some()
    }
}

struct Sink {
    desk: Arc<Desk>,
    context: u64,
    attached: watch::Sender<AppState>,
}

impl AppRequests for Sink {
    fn attached(&self) -> watch::Receiver<AppState> {
        self.attached.subscribe()
    }

    fn request(
        &self,
        tab: &TabId,
        origin: String,
        mut want: AppWant,
        _: &[String],
    ) -> Option<AppDecision> {
        if let AppWant::Download { filename, .. } = &mut want {
            *filename = download_name(filename);
        }
        let (answer, answered) = oneshot::channel();
        let id = self.desk.number();
        {
            let mut open = self.desk.open();
            let of_tab = |asked: &&Open| &asked.tab == tab && asked.answer.is_some();
            if open.values().filter(of_tab).count() >= MAX_OPEN {
                return None;
            }
            let asked = Open {
                tab: tab.clone(),
                context: self.context,
                want: want.activity(),
                answer: Some(answer),
            };
            open.insert(id, asked);
        }
        self.desk.tell(FileEvent::Asked(FileRequest {
            id,
            tab: tab.clone(),
            origin,
            want,
        }));
        let desk = self.desk.clone();
        Some(AppDecision::new(id, answered, move || desk.gone(id)))
    }

    /// A tab that only left its document keeps its question: a page often
    /// goes on to another one as its download starts. The engine ends a file
    /// picker with its document itself, and [`Desk::closed`] hears of a
    /// closed tab.
    fn cancel(&self, tab: Option<&TabId>) {
        if tab.is_none() {
            self.desk.end(|asked| asked.context == self.context);
        }
    }

    fn report(&self, _: &TabId, want: FileActivity, outcome: FileOutcome, request: Option<u64>) {
        let Some(request) = request.filter(|_| want == FileActivity::Download) else {
            return;
        };
        if self.desk.open().remove(&request).is_some() {
            let saved = outcome == FileOutcome::Finished;
            self.desk.tell(FileEvent::Saved(request, saved));
        }
    }
}

// The native shell runs on macOS. Linux CI may lack Chromium's sandbox.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::personal::{DriveInput, Personal};
    use clast_browser_sdk::SecretValue;
    use std::path::Path;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    const REPORT: &[u8] = &[7; 8192];

    const PAGE: &str = "<a href='/report' style='position:fixed;inset:0 0 50% 0'>Report</a>\
        <input type=file multiple style='position:fixed;inset:50% 0 0 0;width:100%' \
        onchange=\"document.title=[...this.files].map(f=>f.name).join()\" \
        oncancel=\"document.title='cancelled'\">";

    /// `/report` sends its second half once told to.
    async fn site() -> (String, Arc<Notify>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let rest = Arc::new(Notify::new());
        let finish = rest.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let finish = finish.clone();
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    let read = stream.read(&mut request).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&request[..read]).into_owned();
                    if !request.starts_with("GET /report ") {
                        let head =
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                        let page =
                            format!("{head}\r\nContent-Length: {}\r\n\r\n{PAGE}", PAGE.len());
                        let _ = stream.write_all(page.as_bytes()).await;
                        return;
                    }
                    // Chromium announces a download once it has seen some of it.
                    let (start, end) = REPORT.split_at(4096);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                        Content-Disposition: attachment; filename=\"report.bin\"\r\n\
                        Content-Length: {}\r\nConnection: close\r\n\r\n",
                        REPORT.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(start).await;
                    finish.notified().await;
                    let _ = stream.write_all(end).await;
                });
            }
        });
        (origin, rest)
    }

    async fn next(events: &mut mpsc::UnboundedReceiver<FileEvent>) -> FileEvent {
        let next = tokio::time::timeout(Duration::from_secs(10), events.recv());
        next.await.expect("a file event").expect("the desk")
    }

    async fn asked(events: &mut mpsc::UnboundedReceiver<FileEvent>) -> FileRequest {
        match next(events).await {
            FileEvent::Asked(request) => request,
            other => panic!("expected a question, got {other:?}"),
        }
    }

    fn save(path: &Path) -> AppAnswer {
        AppAnswer::Save {
            path: SecretValue(path.to_str().unwrap().into()),
            replace: false,
        }
    }

    /// Clicks the link in the upper half of the page, or the input below it.
    async fn click(browser: &Personal, tab: &TabId, y: f64) {
        let context = browser.context_for(tab).unwrap();
        let at = [200., y];
        for input in [
            DriveInput::Down { at, count: 1 },
            DriveInput::Up { at, count: 1 },
        ] {
            context.drive(tab, &input).await.unwrap();
        }
    }

    async fn title(browser: &Personal, tab: &TabId, wanted: &str) {
        let context = browser.context_for(tab).unwrap();
        for _ in 0..200 {
            if context.tab_info(tab).await.is_ok_and(|i| i.title == wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the page never got {wanted}");
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_download_is_saved_only_after_a_yes() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        context.navigate(&tab, &origin).await.unwrap();
        context.set_view(&tab, [800., 600.], 1.).await.unwrap();

        click(&browser, &tab, 40.).await;
        let refused = asked(&mut events).await;
        assert_eq!((&refused.tab, &refused.origin), (&tab, &origin));
        let named =
            matches!(&refused.want, AppWant::Download { filename, .. } if filename == "report.bin");
        assert!(named, "{:?}", refused.want);
        assert!(answers.answer(refused.id, AppAnswer::Refuse));
        let late = folder.path().join("late.bin");
        assert!(!answers.answer(refused.id, save(&late)), "answered twice");

        // The page goes on to another one while the question waits.
        click(&browser, &tab, 40.).await;
        let request = asked(&mut events).await;
        context
            .navigate(&tab, &format!("{origin}/thanks"))
            .await
            .unwrap();
        rest.notify_waiters();
        rest.notify_one();
        let file = folder.path().join("report.bin");
        assert!(answers.answer(request.id, save(&file)));
        assert_eq!(next(&mut events).await, FileEvent::Saved(request.id, true));
        assert_eq!(std::fs::read(&file).unwrap(), REPORT);
        assert_eq!(files_in(folder.path()), ["report.bin"]);

        click(&browser, &tab, 40.).await;
        let request = asked(&mut events).await;
        rest.notify_one();
        assert!(answers.answer(request.id, save(&file)));
        let taken = FileEvent::Saved(request.id, false);
        assert_eq!(next(&mut events).await, taken, "another file is there");
        assert_eq!(std::fs::read(&file).unwrap(), REPORT);
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn a_wanted_download_outlives_the_last_tab_and_an_open_question_does_not() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        context.navigate(&tab, &origin).await.unwrap();
        context.set_view(&tab, [800., 600.], 1.).await.unwrap();
        click(&browser, &tab, 40.).await;
        let wanted = asked(&mut events).await;
        click(&browser, &tab, 40.).await;
        let open = asked(&mut events).await;
        let file = folder.path().join("report.bin");
        assert!(answers.answer(wanted.id, save(&file)));

        drop(context);
        browser.close(&tab).await.unwrap();
        assert_eq!(next(&mut events).await, FileEvent::Ended(open.id));
        assert!(!answers.answer(open.id, save(&folder.path().join("late.bin"))));
        assert!(browser.running.is_some(), "the download needs the browser");
        rest.notify_one();
        rest.notify_one();
        assert_eq!(next(&mut events).await, FileEvent::Saved(wanted.id, true));
        browser.end_unused().await;
        assert!(browser.running.is_none());
        assert_eq!(files_in(folder.path()), ["report.bin"]);
        assert_eq!(std::fs::read(&file).unwrap(), REPORT);
    }

    #[tokio::test]
    async fn chosen_files_reach_the_page_and_a_no_cancels() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, _rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        context.navigate(&tab, &origin).await.unwrap();
        context.set_view(&tab, [800., 600.], 1.).await.unwrap();

        click(&browser, &tab, 450.).await;
        let request = asked(&mut events).await;
        assert_eq!(request.want, AppWant::Files { multiple: true });
        assert!(answers.answer(request.id, AppAnswer::Refuse));
        title(&browser, &tab, "cancelled").await;

        let paths = ["one.txt", "two.txt"].map(|name| {
            let path = folder.path().join(name);
            std::fs::write(&path, name).unwrap();
            SecretValue(path.to_str().unwrap().into())
        });
        click(&browser, &tab, 450.).await;
        let request = asked(&mut events).await;
        let files = AppAnswer::Files {
            paths: paths.to_vec(),
        };
        assert!(answers.answer(request.id, files));
        title(&browser, &tab, "one.txt,two.txt").await;

        // The next document must not get the files of this one.
        click(&browser, &tab, 450.).await;
        let request = asked(&mut events).await;
        context
            .navigate(&tab, &format!("{origin}/next"))
            .await
            .unwrap();
        assert_eq!(next(&mut events).await, FileEvent::Ended(request.id));
        assert!(!answers.answer(request.id, AppAnswer::Refuse));
        browser.shutdown().await;
    }
}
