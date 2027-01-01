//! Asks the window about the downloads and file pickers of the person's own
//! tabs (#533). The service has no part in it, also for a tab that an agent
//! has: only the person says where a file goes.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, TabId,
    download_name,
};
use tokio::sync::{mpsc, oneshot, watch};

/// How many questions of one tab may be open. A Chromium download runs while
/// its question waits, also on a nearly full disk while it is small.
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
    /// An agent, not the person, acted in the tab last.
    pub by_agent: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileEvent {
    Asked(FileRequest),
    /// The request is over without an answer: its page, tab or browser went.
    Ended(u64),
    /// The download of this request is where the answer put it, or it failed,
    /// also before an answer.
    Saved(u64, bool),
    /// The download of this request ended before an answer, as it would have
    /// filled the disk.
    NoSpace(u64),
}

/// The window's end of the open questions.
#[derive(Clone)]
pub struct FileAnswers(pub(crate) Arc<Desk>);

impl FileAnswers {
    /// False if the request is over.
    pub fn answer(&self, request: u64, answer: AppAnswer) -> bool {
        self.0.answer(request, answer)
    }

    /// The person wants this download. Its place follows with
    /// [`Self::answer`], and closing the tab no longer ends the request.
    pub fn want(&self, request: u64) {
        if let Some(asked) = self.0.state().open.get_mut(&request) {
            asked.wanted = true;
        }
    }
}

/// Tells the requests of every window's desks apart.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// An id for a [`FileRequest`] that comes from elsewhere, such as an agent's
/// session, which no request of a desk has.
pub fn next_file_request() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) struct Desk {
    events: mpsc::UnboundedSender<FileEvent>,
    state: Mutex<State>,
}

/// Events go out under its lock, so they come in the order things happened.
#[derive(Default)]
struct State {
    open: HashMap<u64, Open>,
    /// A download can still come from a tab that closed.
    closed: HashSet<(u64, TabId)>,
    actors: Actors<(u64, TabId)>,
    /// Nobody hears the questions any more.
    detached: bool,
}

/// Who acted last in each tab.
pub(crate) struct Actors<K> {
    /// The tabs in which an agent did.
    agents: HashSet<K>,
    /// Those in which an agent's action still runs. What a page asks for
    /// meanwhile counts as the agent's, also after a click of the person's.
    acting: HashSet<K>,
}

impl<K> Default for Actors<K> {
    fn default() -> Self {
        Self {
            agents: HashSet::new(),
            acting: HashSet::new(),
        }
    }
}

impl<K: Eq + std::hash::Hash + Clone> Actors<K> {
    pub(crate) fn by_agent(&self, tab: &K) -> bool {
        self.agents.contains(tab)
    }

    pub(crate) fn agent(&mut self, tab: K) {
        self.agents.insert(tab);
    }

    pub(crate) fn person(&mut self, tab: &K) {
        if !self.acting.contains(tab) {
            self.agents.remove(tab);
        }
    }

    /// An agent's action begins, until [`Self::end`].
    #[cfg(target_os = "macos")]
    pub(crate) fn begin(&mut self, tab: K) {
        self.agents.insert(tab.clone());
        self.acting.insert(tab);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn end(&mut self, tab: &K) {
        self.acting.remove(tab);
    }

    pub(crate) fn closed(&mut self, tab: &K) {
        self.agents.remove(tab);
    }

    fn retain(&mut self, keep: impl FnMut(&K) -> bool) {
        self.agents.retain(keep);
    }
}

struct Open {
    tab: TabId,
    /// The browser context, as [`Sink::context`] has it.
    context: u64,
    want: FileActivity,
    by_agent: bool,
    /// The person said yes to the download.
    wanted: bool,
    /// None once a yes to a download went out, until its file is there.
    answer: Option<oneshot::Sender<AppAnswer>>,
}

impl Desk {
    pub(crate) fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<FileEvent>) {
        let (events, received) = mpsc::unbounded_channel();
        let desk = Self {
            events,
            state: Mutex::default(),
        };
        (Arc::new(desk), received)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tell(&self, event: FileEvent) {
        let _ = self.events.send(event);
    }

    /// What answers the pages of one browser context, and its number here.
    pub(crate) fn sink(self: &Arc<Self>) -> (Arc<dyn AppRequests>, u64) {
        let context = NEXT.fetch_add(1, Ordering::Relaxed);
        let sink = Sink {
            desk: self.clone(),
            context,
            attached: watch::channel(AppState::Attached).0,
        };
        (Arc::new(sink), context)
    }

    fn answer(&self, request: u64, answer: AppAnswer) -> bool {
        let mut state = self.state();
        let Some(asked) = state.open.get_mut(&request) else {
            return false;
        };
        let Some(sender) = asked.answer.take() else {
            return false;
        };
        asked.wanted = matches!(answer, AppAnswer::Save { .. });
        if !asked.wanted {
            state.open.remove(&request);
        }
        sender.send(answer).is_ok()
    }

    /// Ends the open requests that match. A download that runs goes on.
    fn end(&self, state: &mut State, matches: impl Fn(&Open) -> bool) {
        let ended = (state.open)
            .extract_if(|_, asked| asked.answer.is_some() && matches(asked))
            .map(|(id, _)| id);
        for id in ended {
            self.tell(FileEvent::Ended(id));
        }
    }

    /// The window stopped listening: what is open ends, and nothing new asks.
    #[cfg(target_os = "macos")]
    pub(crate) fn detach(&self) {
        let mut state = self.state();
        state.detached = true;
        self.end(&mut state, |_| true);
    }

    pub(crate) fn closed(&self, context: u64, tab: &TabId) {
        let mut state = self.state();
        let key = (context, tab.clone());
        state.actors.closed(&key);
        state.closed.insert(key);
        self.end(&mut state, |asked| {
            !asked.wanted && asked.context == context && &asked.tab == tab
        });
    }

    /// An agent put files in an input of `tab`, and the engine does not say in
    /// which, so the question that its click opened is over. One the person
    /// opened stays.
    #[cfg(target_os = "macos")]
    pub(crate) fn uploaded(&self, context: u64, tab: &TabId) {
        self.end(&mut self.state(), |asked| {
            let its = asked.by_agent && asked.want == FileActivity::FilePicker;
            its && asked.context == context && &asked.tab == tab
        });
    }

    /// An agent acts in `tab` until the guard goes, one action at a time.
    #[cfg(target_os = "macos")]
    pub(crate) fn acting(self: &Arc<Self>, context: u64, tab: &TabId) -> Acting {
        let tab = (context, tab.clone());
        let mut state = self.state();
        state.actors.begin(tab.clone());
        drop(state);
        Acting(self.clone(), tab)
    }

    /// Who acts in `tab` now.
    pub(crate) fn acts(&self, context: u64, tab: &TabId, agent: bool) {
        let tab = (context, tab.clone());
        let mut state = self.state();
        match agent {
            true => state.actors.agent(tab),
            false => state.actors.person(&tab),
        }
    }

    /// Whether a file of `context` is still on its way to where the person
    /// wants it.
    pub(crate) fn saving(&self, context: u64) -> bool {
        let state = self.state();
        (state.open.values()).any(|asked| asked.context == context && asked.wanted)
    }

    /// The engine is done with `request`, whatever became of it.
    fn gone(&self, request: u64) -> bool {
        let mut state = self.state();
        let Some(asked) = state.open.remove(&request) else {
            return false;
        };
        self.tell(match asked.want {
            FileActivity::Download => FileEvent::Saved(request, false),
            _ => FileEvent::Ended(request),
        });
        asked.answer.is_some()
    }
}

/// An agent's action in a tab ([`Desk::acting`]).
#[cfg(target_os = "macos")]
pub(crate) struct Acting(Arc<Desk>, (u64, TabId));

#[cfg(target_os = "macos")]
impl Drop for Acting {
    fn drop(&mut self) {
        self.0.state().actors.end(&self.1);
    }
}

struct Sink {
    desk: Arc<Desk>,
    context: u64,
    attached: watch::Sender<AppState>,
}

impl AppRequests for Sink {
    fn attached(&self) -> watch::Receiver<AppState> {
        if self.desk.state().detached {
            return watch::channel(AppState::Detached).1;
        }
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
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut state = self.desk.state();
        let key = (self.context, tab.clone());
        let of_tab =
            |asked: &&Open| (asked.context, &asked.tab) == (key.0, tab) && asked.answer.is_some();
        if state.detached
            || state.closed.contains(&key)
            || state.open.values().filter(of_tab).count() >= MAX_OPEN
        {
            return None;
        }
        let by_agent = state.actors.by_agent(&key);
        let asked = Open {
            tab: tab.clone(),
            context: self.context,
            want: want.activity(),
            by_agent,
            wanted: false,
            answer: Some(answer),
        };
        state.open.insert(id, asked);
        self.desk.tell(FileEvent::Asked(FileRequest {
            id,
            tab: tab.clone(),
            origin,
            want,
            by_agent,
        }));
        let desk = self.desk.clone();
        Some(AppDecision::new(id, answered, move || desk.gone(id)))
    }

    /// A tab that only left its document, or whose page crashed, keeps its
    /// question: the download does not need the page, which often goes on to
    /// another one as it starts. The engine ends a file
    /// picker with its document itself, and [`Desk::closed`] hears of a
    /// closed tab.
    fn cancel(&self, tab: Option<&TabId>) {
        if tab.is_none() {
            let mut state = self.desk.state();
            (self.desk).end(&mut state, |asked| asked.context == self.context);
            state.closed.retain(|(context, _)| *context != self.context);
            state.actors.retain(|(context, _)| *context != self.context);
        }
    }

    fn no_space(&self, request: u64) -> bool {
        let mut state = self.desk.state();
        if state.open.get(&request).is_some_and(|asked| asked.wanted) {
            return false;
        }
        if state.open.remove(&request).is_some() {
            self.desk.tell(FileEvent::NoSpace(request));
        }
        true
    }

    /// The question is over if an agent's click opened it. One the person
    /// opened stays.
    fn uploaded(&self, request: u64) {
        let mut state = self.desk.state();
        let asked = state.open.get(&request);
        if asked.is_some_and(|asked| asked.by_agent && asked.answer.is_some()) {
            state.open.remove(&request);
            self.desk.tell(FileEvent::Ended(request));
        }
    }

    fn person_acts(&self, tab: &TabId) {
        self.desk.acts(self.context, tab, false);
    }

    fn report(&self, _: &TabId, want: FileActivity, outcome: FileOutcome, request: Option<u64>) {
        let Some(request) = request.filter(|_| want == FileActivity::Download) else {
            return;
        };
        let mut state = self.desk.state();
        if state.open.remove(&request).is_some() {
            let saved = outcome == FileOutcome::Finished;
            self.desk.tell(FileEvent::Saved(request, saved));
        }
    }
}

// The native shell runs on macOS. Linux CI may lack Chromium's sandbox.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::personal::{DriveInput, Personal, PersonalContext};
    use clast_browser_engine::Context as _;
    use clast_browser_sdk::SecretValue;
    use std::path::Path;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    const REPORT: &[u8] = &[7; 8192];

    /// Each click on the link goes to an address of its own. Chromium ignores a
    /// second click that soon follows one to the same address (#849).
    const PAGE: &str = "<a href='/report' onclick='this.search+=1' \
        style='position:fixed;inset:0 0 50% 0'>Report</a>\
        <input type=file multiple style='position:fixed;inset:50% 0 0 0;width:100%' \
        onchange=\"document.title=[...this.files].map(f=>f.name).join()\" \
        oncancel=\"document.title='cancelled'\">";

    /// `/report` sends its second half once told to. At `/new` the link opens
    /// a new tab for `/late`, which has to be told to go on after a few bytes.
    /// A click on `/fills` writes the link into a new blank tab, and one on
    /// `/opens` opens a tab that closes itself soon after its link is used.
    /// `/goes?ORIGIN` links to a page there that downloads as soon as it shows.
    /// `/inputs` has three file inputs.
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
                    let late = request.starts_with("GET /late");
                    if !late && !request.starts_with("GET /report") {
                        let head =
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close";
                        let mut body = PAGE.to_owned();
                        let link = "<a href='/report' style='position:fixed;inset:0'>Report</a>";
                        let opens = |script: String| {
                            format!("<div style='position:fixed;inset:0' onclick=\"{script}\">")
                        };
                        if request.starts_with("GET /new ") {
                            let new = "<a target=_blank href='/late'";
                            body = body.replacen("<a href='/report'", new, 1);
                        } else if request.starts_with("GET /fills ") {
                            let link = link.replace('\'', "");
                            body = opens(format!(
                                "window.open('').document.body.innerHTML=`{link}`.replace('/report', location.origin + '/report')"
                            ));
                        } else if let Some(there) = request.strip_prefix("GET /goes?") {
                            let there = there.split(' ').next().unwrap();
                            body = opens(format!("window.open('{there}/auto')"));
                        } else if request.starts_with("GET /inputs ") {
                            body = ["a", "b", "c"].map(|id| format!(
                                "<input type=file id={id} onchange='document.title=this.id+this.files[0].name' oncancel='document.title=this.id+0'>"
                            )).concat();
                        } else if request.starts_with("GET /auto ") {
                            body = "<title>auto</title><script>location='/report'</script>".into();
                        } else if request.starts_with("GET /opens ") {
                            body = opens("window.open('/closes')".into());
                        } else if request.starts_with("GET /closes ") {
                            let soon = "<body onclick='setTimeout(() => window.close(), 500)'>";
                            body = format!("{soon}{link}");
                        }
                        let page =
                            format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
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
                    let _ = stream.write_all(&start[..4]).await;
                    if late {
                        finish.notified().await;
                    }
                    let _ = stream.write_all(&start[4..]).await;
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

    async fn click_as_agent(context: &PersonalContext, tab: &TabId, input: &str) {
        let input = context.0.locate(tab, input).await.unwrap().unwrap();
        context.0.click(tab, &input.r#ref).await.unwrap();
    }

    async fn upload_as_agent(context: &PersonalContext, tab: &TabId, input: &str, name: &str) {
        let input = context.0.locate(tab, input).await.unwrap().unwrap();
        let file = clast_browser_engine::UploadFile {
            name: name.into(),
            mime: "text/plain".into(),
            bytes: b"text".to_vec().into(),
        };
        context.0.upload(tab, &input.r#ref, &[file]).await.unwrap();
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

    #[test]
    fn a_click_during_an_agents_action_leaves_the_question_to_the_agent() {
        let (desk, mut events) = Desk::new();
        let (sink, context) = desk.sink();
        let tab = TabId("t1".into());
        let mut by_agent = || {
            let want = AppWant::Files { multiple: false };
            let asked = sink.request(&tab, "https://a.example".into(), want, &[]);
            drop(asked.expect("the desk takes it"));
            let Ok(FileEvent::Asked(request)) = events.try_recv() else {
                panic!("a question");
            };
            assert_eq!(events.try_recv(), Ok(FileEvent::Ended(request.id)));
            request.by_agent
        };
        assert!(!by_agent());
        let acting = desk.acting(context, &tab);
        sink.person_acts(&tab);
        assert!(by_agent(), "the action still runs");
        drop(acting);
        assert!(by_agent(), "the page may be slow to ask");
        sink.person_acts(&tab);
        assert!(!by_agent());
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
        // The window still looks for a free name when the tab closes.
        answers.want(wanted.id);
        click(&browser, &tab, 40.).await;
        let open = asked(&mut events).await;
        let file = folder.path().join("report.bin");

        drop(context);
        browser.close(&tab).await.unwrap();
        assert_eq!(next(&mut events).await, FileEvent::Ended(open.id));
        assert!(!answers.answer(open.id, save(&folder.path().join("late.bin"))));
        assert!(browser.running.is_some(), "the download needs the browser");
        assert!(answers.answer(wanted.id, save(&file)));
        rest.notify_one();
        rest.notify_one();
        assert_eq!(next(&mut events).await, FileEvent::Saved(wanted.id, true));
        browser.end_unused().await;
        assert!(browser.running.is_none());
        assert_eq!(files_in(folder.path()), ["report.bin"]);
        assert_eq!(std::fs::read(&file).unwrap(), REPORT);
    }

    #[tokio::test]
    async fn an_isolated_tab_asks_too() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open_isolated().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        context.navigate(&tab, &origin).await.unwrap();
        context.set_view(&tab, [800., 600.], 1.).await.unwrap();
        click(&browser, &tab, 450.).await;
        let request = asked(&mut events).await;
        assert!(answers.answer(request.id, AppAnswer::Refuse));
        title(&browser, &tab, "cancelled").await;
        click(&browser, &tab, 40.).await;
        let request = asked(&mut events).await;
        let file = folder.path().join("report.bin");
        assert!(answers.answer(request.id, save(&file)));
        drop(context);
        browser.close(&tab).await.unwrap();
        rest.notify_one();
        assert_eq!(next(&mut events).await, FileEvent::Saved(request.id, true));
        browser.end_unused().await;
        assert!(browser.running.is_none());
    }

    #[test]
    fn a_wanted_download_goes_on_also_on_a_full_disk() {
        let (desk, mut events) = Desk::new();
        let (sink, _) = desk.sink();
        let mut ask = || {
            let (url, filename) = (String::new(), "a.txt".into());
            let want = AppWant::Download { url, filename };
            let asked = sink.request(&TabId("t1".into()), "null".into(), want, &[]);
            assert!(matches!(events.try_recv(), Ok(FileEvent::Asked(_))));
            asked.unwrap()
        };
        let (wanted, mut open) = (ask(), ask());
        // Its name is still to be found.
        FileAnswers(desk.clone()).want(wanted.request());
        assert!(!sink.no_space(wanted.request()));
        assert!(desk.answer(wanted.request(), save(Path::new("/tmp/a.txt"))));
        assert!(!sink.no_space(wanted.request()));
        assert!(sink.no_space(open.request()));
        assert!(!open.withdraw(), "it is over already");
        assert_eq!(events.try_recv(), Ok(FileEvent::NoSpace(open.request())));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn a_page_asks_no_more_than_four_times_and_never_after_its_tab_closed() {
        let (desk, mut events) = Desk::new();
        let (sink, context) = desk.sink();
        let tab = TabId("t1".into());
        let ask = || {
            let (url, filename) = (String::new(), "../a\u{202e}.txt".into());
            let want = AppWant::Download { url, filename };
            sink.request(&tab, "null".into(), want, &[])
        };
        let asked: Vec<_> = (0..MAX_OPEN).map(|_| ask().expect("a question")).collect();
        assert!(ask().is_none(), "one too many");
        desk.closed(context, &tab);
        assert!(ask().is_none(), "the tab is gone");
        let mut told = Vec::new();
        while let Ok(event) = events.try_recv() {
            told.push(event);
        }
        let (first, last) = told.split_at(MAX_OPEN);
        assert!(first.iter().all(|event| matches!(event,
            FileEvent::Asked(FileRequest { want: AppWant::Download { filename, .. }, .. })
                if filename == "..a.txt")));
        assert_eq!(last.len(), MAX_OPEN);
        assert!(
            last.iter()
                .all(|event| matches!(event, FileEvent::Ended(_)))
        );
        drop(asked);
        assert!(events.try_recv().is_err(), "each ends once");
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

        // An agent's upload is an answer too, and no cancel follows it.
        context.acts(&tab, true);
        click_as_agent(&context, &tab, "input").await;
        let request = asked(&mut events).await;
        assert!(request.by_agent);
        upload_as_agent(&context, &tab, "input", "three.txt").await;
        assert_eq!(next(&mut events).await, FileEvent::Ended(request.id));
        tokio::time::sleep(Duration::from_millis(300)).await;
        title(&browser, &tab, "three.txt").await;

        // The next document must not get the files of this one.
        click(&browser, &tab, 450.).await;
        let request = asked(&mut events).await;
        assert!(!request.by_agent, "the person acted last");
        context
            .navigate(&tab, &format!("{origin}/next"))
            .await
            .unwrap();
        assert_eq!(next(&mut events).await, FileEvent::Ended(request.id));
        assert!(!answers.answer(request.id, AppAnswer::Refuse));
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn an_agents_upload_ends_only_the_question_of_its_input() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, _rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        let page = format!("{origin}/inputs");
        context.navigate(&tab, &page).await.unwrap();
        context.acts(&tab, true);
        click_as_agent(&context, &tab, "#a").await;
        let first = asked(&mut events).await;
        click_as_agent(&context, &tab, "#b").await;
        let second = asked(&mut events).await;

        upload_as_agent(&context, &tab, "#c", "c.txt").await;
        title(&browser, &tab, "cc.txt").await;
        upload_as_agent(&context, &tab, "#a", "a.txt").await;
        assert_eq!(next(&mut events).await, FileEvent::Ended(first.id));
        title(&browser, &tab, "aa.txt").await;

        let path = folder.path().join("b.txt");
        std::fs::write(&path, "b").unwrap();
        let paths = vec![SecretValue(path.to_str().unwrap().into())];
        assert!(answers.answer(second.id, AppAnswer::Files { paths }));
        title(&browser, &tab, "bb.txt").await;

        // One the person opened stays, also for an upload to its own input.
        context.acts(&tab, false);
        click_as_agent(&context, &tab, "#a").await;
        let third = asked(&mut events).await;
        assert!(!third.by_agent);
        upload_as_agent(&context, &tab, "#a", "d.txt").await;
        title(&browser, &tab, "ad.txt").await;
        assert!(answers.answer(third.id, AppAnswer::Refuse));
        assert!(events.try_recv().is_err());
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn a_download_without_an_answer_stops_before_it_fills_the_disk() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        context.navigate(&tab, &origin).await.unwrap();
        context.set_view(&tab, [800., 600.], 1.).await.unwrap();
        let staged = || {
            let staging = state.path().join("personal-chromium/download-staging");
            let contexts = files_in(&staging).into_iter();
            contexts
                .flat_map(|context| files_in(&staging.join(context)))
                .collect::<Vec<_>>()
        };

        context.0.limit_waiting_downloads(1024);
        click(&browser, &tab, 40.).await;
        let request = asked(&mut events).await;
        assert_eq!(next(&mut events).await, FileEvent::NoSpace(request.id));
        let file = folder.path().join("report.bin");
        assert!(!answers.answer(request.id, save(&file)), "it is over");
        for _ in 0..200 {
            if staged().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(staged(), [""; 0]);

        // What it has so far fits, and with a yes it goes on past the limit.
        context.0.limit_waiting_downloads(6000);
        click(&browser, &tab, 40.).await;
        let request = asked(&mut events).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(answers.answer(request.id, save(&file)));
        rest.notify_waiters();
        rest.notify_one();
        assert_eq!(next(&mut events).await, FileEvent::Saved(request.id, true));
        assert_eq!(std::fs::read(&file).unwrap(), REPORT);
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn a_tab_that_only_downloads_asks_for_its_opener_and_closes() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (origin, rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        let page = format!("{origin}/new");
        context.navigate(&tab, &page).await.unwrap();
        click(&browser, &tab, 40.).await;
        // The window meets the new tab before Chromium knows it for a
        // download.
        let begin = rest.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            begin.notify_one();
        });
        let request = loop {
            tokio::select! {
                event = next(&mut events) => match event {
                    FileEvent::Asked(request) => break request,
                    other => panic!("expected a question, got {other:?}"),
                },
                () = browser.pages_changed() => drop(browser.sync_pages().await),
            }
        };
        assert_eq!((&request.tab, &request.origin), (&tab, &origin));
        let alone = async {
            loop {
                browser.sync_pages().await;
                if browser.running.as_ref().unwrap().tabs == HashSet::from([tab.clone()]) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        let alone = tokio::time::timeout(Duration::from_secs(5), alone);
        alone.await.expect("the empty tab closes");
        let file = folder.path().join("report.bin");
        assert!(answers.answer(request.id, save(&file)));
        rest.notify_one();
        assert_eq!(next(&mut events).await, FileEvent::Saved(request.id, true));
        assert_eq!(std::fs::read(&file).unwrap(), REPORT);
        browser.shutdown().await;
    }

    /// Clicks in `tab`, and waits for the tab its page opens.
    async fn open_from(browser: &mut Personal, tab: &TabId) -> TabId {
        click(browser, tab, 40.).await;
        let opened = async {
            loop {
                if let Some(new) = browser.sync_pages().await.0.pop() {
                    return new;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        let opened = tokio::time::timeout(Duration::from_secs(5), opened);
        opened.await.expect("a new tab")
    }

    #[tokio::test]
    async fn a_tab_its_opener_filled_asks_itself_and_stays() {
        let state = tempfile::tempdir().unwrap();
        let (origin, _rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (_answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        let page = format!("{origin}/fills");
        context.navigate(&tab, &page).await.unwrap();
        let filled = open_from(&mut browser, &tab).await;
        click(&browser, &filled, 40.).await;
        assert_eq!(asked(&mut events).await.tab, filled);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(browser.sync_pages().await, (vec![], vec![]));
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn the_question_of_an_isolated_tab_ends_when_its_page_closes_it() {
        let state = tempfile::tempdir().unwrap();
        let (origin, _rest) = site().await;
        let mut browser = Personal::new(state.path().into());
        let (_answers, mut events) = browser.answer_files();
        let tab = browser.open_isolated().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        let page = format!("{origin}/opens");
        context.navigate(&tab, &page).await.unwrap();
        let popup = open_from(&mut browser, &tab).await;
        title(&browser, &popup, &format!("{}/closes", &origin[7..])).await;
        click(&browser, &popup, 40.).await;
        let request = asked(&mut events).await;
        assert_eq!(request.tab, popup);
        let ended = loop {
            tokio::select! {
                event = next(&mut events) => break event,
                () = browser.pages_changed() => drop(browser.sync_pages().await),
            }
        };
        assert_eq!(ended, FileEvent::Ended(request.id));
        assert!(browser.context_for(&tab).is_some(), "its opener stays");
        browser.shutdown().await;
    }

    #[tokio::test]
    async fn a_download_names_the_page_that_began_it_and_not_its_opener() {
        let state = tempfile::tempdir().unwrap();
        let ((origin, _rest), (other, _more)) = (site().await, site().await);
        let mut browser = Personal::new(state.path().into());
        let (_answers, mut events) = browser.answer_files();
        let tab = browser.open().await.unwrap();
        let context = browser.context_for(&tab).unwrap().clone();
        let page = format!("{origin}/goes?{other}");
        context.navigate(&tab, &page).await.unwrap();
        let new = open_from(&mut browser, &tab).await;
        let request = asked(&mut events).await;
        assert_eq!((request.tab, request.origin), (new.clone(), other));
        title(&browser, &new, "auto").await;
        browser.shutdown().await;
    }
}
