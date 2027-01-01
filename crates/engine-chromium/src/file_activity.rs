//! Chromium stages downloads by GUID and intercepts file inputs per CDP session.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, Moment,
    TabId,
};
use clast_browser_os::downloads::{self, Saves, Staging};
use clast_browser_os::files::free_space;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, Interval};

use crate::cdp::{Cdp, Event};

const RECENT_DOWNLOADS: usize = 256;
/// How often a download that waits for its answer looks at the disk.
const LOOK_AT_DISK: Duration = Duration::from_millis(100);
/// With less than this free on the disk, such a download has a limit.
const ROOMY: u64 = 2 << 30;
/// What such downloads leave free on the disk.
const RESERVE: u64 = 64 << 20;
/// How long a new tab that shows a page may take to become a tab here.
const ADOPTED_WITHIN: Duration = Duration::from_secs(2);
/// The pauses between the looks for unreported downloads once a document has
/// gone: about 20 minutes, as the server decides when such a download begins.
const LOOKS: [Duration; 7] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(240),
    Duration::from_secs(900),
];

pub(super) fn intercept_picker() -> (&'static str, Value) {
    (
        "Page.setInterceptFileChooserDialog",
        json!({ "enabled": true }),
    )
}

/// How much a download that waits for its answer may take of a disk with this
/// much left. Several share what is above the reserve.
fn most_waiting(free: u64) -> u64 {
    match free < ROOMY {
        true => free.saturating_sub(RESERVE) / 4,
        false => u64::MAX,
    }
}

pub(super) struct Files {
    roots: Arc<Mutex<HashMap<String, Root>>>,
    links: Links,
    apps: Arc<dyn AppRequests>,
    ready: watch::Receiver<bool>,
    open: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    closes: Arc<AtomicBool>,
    most_waiting: Arc<AtomicU64>,
    events: mpsc::WeakSender<Event>,
    // Dropping the context ends the receiver in the actor.
    _lifetime: watch::Sender<()>,
}

/// The targets that a click on a link opened with no opener, each with the
/// number of that click ([`crate::cdp::LINK_OPENS`]).
type Links = Arc<Mutex<HashMap<String, u64>>>;

/// A file input: the session of its frame, and its backend node id.
type InputKey = (String, u64);

/// Our own events, that an agent's files are about to be in an input, and that
/// they are. They go the way of the browser's: only a picker that opened before
/// the first has its answer, and not one that the page opens for the files.
pub(super) const UPLOADING: &str = "Clast.uploading";
pub(super) const UPLOADED: &str = "Clast.uploaded";

/// An open file picker.
struct Picker {
    /// Hears that an agent put files in its input. Closed once the question is
    /// over, when the input can open another.
    uploaded: watch::Sender<bool>,
    /// It was open as an agent's files were about to be in its input.
    uploading: bool,
}

#[derive(Clone)]
struct Root {
    frame: String,
    tab: TabId,
    passwords: crate::evidence::Held,
    opening: bool,
    /// It has shown a page of its own, not only the blank one it began with.
    shown: bool,
}

#[derive(Clone)]
struct Source {
    tab: TabId,
    origin: String,
    passwords: crate::evidence::Held,
}

impl Root {
    fn source(&self) -> Source {
        Source {
            tab: self.tab.clone(),
            origin: "null".into(),
            passwords: self.passwords.clone(),
        }
    }
}

struct Frame {
    source: Source,
    session: String,
    // Its sender is removed on a commit or detach. A picker must never
    // apply a backend node id to a new document.
    document: watch::Receiver<()>,
}

struct Document {
    frame: Frame,
    _alive: watch::Sender<()>,
}

impl Files {
    pub(super) fn start(
        cdp: Arc<Cdp>,
        context: String,
        profile: PathBuf,
        saves: Arc<Saves>,
        apps: Arc<dyn AppRequests>,
    ) -> Self {
        let roots = Arc::default();
        let links = Links::default();
        let open = Arc::new(AtomicBool::new(true));
        let active = Arc::default();
        let closes = Arc::default();
        let most_waiting = Arc::new(AtomicU64::new(u64::MAX));
        let (ready, setup) = watch::channel(false);
        let (lifetime, ending) = watch::channel(());
        let (own, events) = cdp.subscribe_files();
        let actor = Actor {
            cdp,
            context,
            profile,
            saves,
            apps: apps.clone(),
            roots: Arc::clone(&roots),
            documents: HashMap::new(),
            popups: HashMap::new(),
            links: Arc::clone(&links),
            clicked: HashMap::new(),
            seen: VecDeque::new(),
            downloads: HashMap::new(),
            pickers: HashMap::new(),
            staging: None,
            looks: 0,
            next_look: None,
            open: open.clone(),
            active: Arc::clone(&active),
            closes: Arc::clone(&closes),
            most_waiting: Arc::clone(&most_waiting),
            work: JoinSet::new(),
        };
        tokio::spawn(actor.run(events, ending, ready));
        Self {
            roots,
            links,
            apps,
            ready: setup,
            open,
            active,
            closes,
            most_waiting,
            events: own,
            _lifetime: lifetime,
        }
    }

    pub(super) async fn register(
        &self,
        session: &str,
        frame: &str,
        tab: &TabId,
        passwords: crate::evidence::Held,
        shown: bool,
    ) {
        self.ready.clone().wait_for(|ready| *ready).await.ok();
        lock(&self.roots).insert(
            session.to_owned(),
            Root {
                frame: frame.to_owned(),
                tab: tab.clone(),
                passwords,
                opening: false,
                shown,
            },
        );
    }

    /// The click numbered `link` opened `target`. To be called before the page
    /// there may run.
    pub(super) fn linked(&self, target: &str, link: u64) {
        lock(&self.links).insert(target.to_owned(), link);
    }

    pub(super) fn opening(&self, session: &str, opening: bool) {
        if let Some(root) = lock(&self.roots).get_mut(session) {
            root.opening = opening;
        }
    }

    pub(super) fn shown(&self, session: &str) {
        if let Some(root) = lock(&self.roots).get_mut(session) {
            root.shown = true;
        }
    }

    pub(super) fn keep_tab(&self, tab: &TabId) {
        for root in lock(&self.roots).values_mut() {
            root.shown |= &root.tab == tab;
        }
    }

    pub(super) fn closes_download_tabs(&self) -> bool {
        self.closes.load(Ordering::Acquire)
    }

    pub(super) fn close_download_tabs(&self) {
        self.closes.store(true, Ordering::Release);
    }

    pub(super) fn limit_waiting(&self, most: u64) {
        self.most_waiting.store(most, Ordering::Release);
    }

    /// Says [`UPLOADING`] or [`UPLOADED`] of an input.
    pub(super) async fn tell(&self, method: &str, session: &str, node: i64) {
        let event = Event {
            session: Some(session.to_owned()),
            method: method.into(),
            params: json!({ "backendNodeId": node }),
        };
        if let Some(events) = self.events.upgrade() {
            let _ = events.send(event).await;
        }
    }

    pub(super) fn close_tab(&self, tab: &TabId) {
        self.apps.cancel(Some(tab));
    }

    pub(super) fn downloading(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Release);
        self.apps.cancel(None);
    }
}

struct Actor {
    cdp: Arc<Cdp>,
    context: String,
    profile: PathBuf,
    saves: Arc<Saves>,
    apps: Arc<dyn AppRequests>,
    roots: Arc<Mutex<HashMap<String, Root>>>,
    documents: HashMap<String, Document>,
    /// Downloads can leave an opener through a target that never shows a
    /// page. Until it commits, the requester is the opener's frame.
    popups: HashMap<String, Source>,
    /// The same for a target that a link opened: Chromium names no opener.
    links: Links,
    /// The document with the link of each such click, by its number.
    clicked: HashMap<u64, Source>,
    seen: VecDeque<String>,
    downloads: HashMap<String, watch::Sender<Progress>>,
    pickers: HashMap<InputKey, Picker>,
    staging: Option<Arc<Staging>>,
    /// How many of [`LOOKS`] have been set, and when the last of them is due.
    looks: usize,
    next_look: Option<Instant>,
    open: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    /// Whether a tab that only downloads closes.
    closes: Arc<AtomicBool>,
    /// A lower limit than [`most_waiting`], for tests.
    most_waiting: Arc<AtomicU64>,
    work: JoinSet<Job>,
}

enum Job {
    Download(String),
    Picker(InputKey),
    /// Downloads with a file here. Any event about them has arrived.
    Found(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Running,
    Complete,
    Failed,
}

impl Actor {
    async fn run(
        mut self,
        mut events: mpsc::Receiver<Event>,
        mut ending: watch::Receiver<()>,
        ready: watch::Sender<bool>,
    ) {
        let mut attached = self.apps.attached();
        let mut state = *attached.borrow_and_update();
        let mut setting = std::pin::pin!(self.mode(state));
        let mut changing = true;
        let mut allowed = false;
        let mut stale = false;
        loop {
            // Chromium reports a download before it chooses the file's place.
            // If it is told to deny in between, it cancels that download, also
            // an approved one. New ones are refused here until then.
            if stale && (state == AppState::Attached || self.downloads.is_empty()) {
                stale = false;
                changing = true;
                setting.set(self.mode(state));
                // One that was not reported can have begun until now.
                self.look_again();
            }
            tokio::select! {
                biased;
                _ = ending.changed() => break,
                changed = attached.changed() => {
                    if changed.is_err() { break; }
                    state = *attached.borrow_and_update();
                    if state == AppState::Closed { break; }
                    allowed = false;
                    changing = false;
                    stale = true;
                }
                set = &mut setting, if changing => {
                    // Events ahead of the mode reply might have started before
                    // the app attached. Drain them without asking the app.
                    for _ in 0..events.len() {
                        let Ok(event) = events.try_recv() else { break };
                        self.event(event, state == AppState::Attached, false);
                    }
                    changing = false;
                    allowed = set;
                    ready.send_if_modified(|ready| {
                        let was_ready = *ready;
                        *ready = true;
                        !was_ready
                    });
                }
                Some(job) = self.work.join_next(), if !self.work.is_empty() => {
                    match job {
                        Ok(Job::Download(guid)) => self.finished(&guid),
                        Ok(Job::Picker(key)) => {
                            // The input can have opened another by now.
                            self.pickers.retain(|k, open| *k != key || !open.uploaded.is_closed());
                        }
                        Ok(Job::Found(guids)) => {
                            for _ in 0..events.len() {
                                let Ok(event) = events.try_recv() else { break };
                                self.event(event, state == AppState::Attached, allowed);
                            }
                            self.stop_unreported(&guids);
                        }
                        Err(_) => break,
                    }
                }
                // Ahead of the events, as a busy page would put it off.
                () = tokio::time::sleep_until(self.next_look.unwrap_or_else(Instant::now)),
                    if self.next_look.is_some() => self.look(),
                event = events.recv() => match event {
                    Some(event) => self.event(event, state == AppState::Attached, allowed),
                    None => break,
                },
            }
        }
        drop(events);
        self.open.store(false, Ordering::Release);
        self.apps.cancel(None);
        self.cdp.send_and_forget(
            None,
            "Browser.setDownloadBehavior",
            behavior(&self.context, None),
        );
        self.work.shutdown().await;
    }

    fn mode(&mut self, state: AppState) -> impl Future<Output = bool> + use<> {
        if state == AppState::Attached && self.staging.is_none() {
            self.staging = Staging::new(&self.profile).ok().map(Arc::new);
        }
        let staging = self
            .staging
            .as_deref()
            .filter(|_| state == AppState::Attached)
            .and_then(|staging| staging.path().to_str());
        let params = behavior(&self.context, staging);
        let allowing = staging.is_some();
        let (cdp, context) = (self.cdp.clone(), self.context.clone());
        async move {
            let result = cdp.call(None, "Browser.setDownloadBehavior", params).await;
            if result.is_err() && allowing {
                cdp.send_and_forget(
                    None,
                    "Browser.setDownloadBehavior",
                    behavior(&context, None),
                );
            }
            allowing && result.is_ok()
        }
    }

    /// Chromium reports a download on the document that asked for it. If that
    /// is gone by the time the server answers, the download runs unreported.
    fn look_again(&mut self) {
        if self.staging.is_none() {
            return;
        }
        let due = Instant::now() + LOOKS[0];
        self.next_look = Some(self.next_look.map_or(due, |set| set.min(due)));
        self.looks = 1;
    }

    fn look(&mut self) {
        self.next_look = LOOKS.get(self.looks).map(|pause| Instant::now() + *pause);
        self.looks += 1;
        let Some(staging) = &self.staging else { return };
        let mut guids = staging.guids();
        guids.retain(|guid| is_guid(guid) && !self.downloads.contains_key(guid));
        if guids.is_empty() {
            return;
        }
        // While there are any, another look follows, also after the last one.
        let pause = LOOKS[LOOKS.len() - 1];
        self.next_look.get_or_insert_with(|| Instant::now() + pause);
        // Chromium reports a download before it writes the file, so the reply
        // comes after the events of all that are to be reported.
        let cdp = self.cdp.clone();
        self.work.spawn(async move {
            let replied = cdp.call(None, "Browser.getVersion", json!({})).await;
            Job::Found(replied.map(|_| guids).unwrap_or_default())
        });
    }

    /// Of `guids`, the downloads that nobody was asked about.
    fn stop_unreported(&mut self, guids: &[String]) {
        let Some(staging) = &self.staging else { return };
        for guid in guids {
            if self.downloads.contains_key(guid) {
                continue;
            }
            if staging.in_progress(guid) {
                self.cancel(guid);
                // Chromium tries this only once. The next look finds what it
                // puts at the final name meanwhile.
                staging.discard_part(guid);
            } else {
                staging.discard(guid);
            }
        }
    }

    fn cancel(&self, guid: &str) {
        self.cdp.send_and_forget(
            None,
            "Browser.cancelDownload",
            json!({ "browserContextId": self.context, "guid": guid }),
        );
    }

    fn event(&mut self, event: Event, attached: bool, allowed: bool) {
        let p = &event.params;
        if matches!(
            event.method.as_str(),
            "Page.frameNavigated"
                | "Page.frameDetached"
                | "Target.detachedFromTarget"
                | "Target.targetDestroyed"
        ) {
            self.look_again();
        }
        match (event.method.as_str(), event.session.as_deref()) {
            ("Page.frameNavigated", Some(session)) => self.commit(session, &p["frame"]),
            ("Page.documentOpened", Some(session)) => self.rewritten(session, &p["frame"]),
            ("Runtime.executionContextCreated", Some(session)) => {
                let context = &p["context"];
                // Page.enable can attach to an iframe whose document has
                // already committed. Runtime reports the existing world too.
                if context["auxData"]["isDefault"] == true
                    && let Some(frame) = context["auxData"]["frameId"].as_str()
                    && let Some(source) = self.session(session)
                {
                    let origin = security_origin(&context["origin"]);
                    if let Some(doc) = self.documents.get_mut(frame)
                        && doc.frame.session == session
                    {
                        doc.frame.source.origin = origin;
                    } else {
                        self.document(frame, session, Source { origin, ..source });
                    }
                }
            }
            ("Page.frameDetached", _) if p["reason"] != "swap" => {
                if let Some(frame) = p["frameId"].as_str() {
                    self.documents.remove(frame);
                }
            }
            ("Target.attachedToTarget", Some(parent)) if p["targetInfo"]["type"] == "iframe" => {
                if let (Some(frame), Some(session), Some(source)) = (
                    p["targetInfo"]["targetId"].as_str(),
                    p["sessionId"].as_str(),
                    self.session(parent),
                ) {
                    self.document(
                        frame,
                        session,
                        Source {
                            origin: "null".into(),
                            ..source
                        },
                    );
                }
            }
            ("Target.detachedFromTarget", _) => {
                if let Some(session) = p["sessionId"].as_str() {
                    self.detached(session, true);
                }
            }
            ("Inspector.detached" | "Inspector.targetCrashed", Some(session)) => {
                self.detached(session, event.method == "Inspector.detached");
            }
            ("Target.targetCrashed", None) => {
                let session = lock(&self.roots).iter().find_map(|(session, root)| {
                    (p["targetId"] == root.frame.as_str()).then(|| session.clone())
                });
                if let Some(session) = session {
                    self.detached(&session, false);
                }
            }
            ("Target.targetCreated" | "Target.targetInfoChanged", None) => {
                self.popup(&p["targetInfo"])
            }
            ("Target.targetDestroyed", None) => {
                if let Some(target) = p["targetId"].as_str() {
                    self.popups.remove(target);
                    if let Some(link) = lock(&self.links).remove(target) {
                        self.clicked.remove(&link);
                    }
                }
            }
            (crate::cdp::LINK_OPENS, Some(session)) => {
                let frame = p["frameId"].as_str().and_then(|frame| self.frame(frame));
                let from = frame.map(|frame| frame.source.clone());
                let from = from.or_else(|| self.session(session));
                if let (Some(link), Some(from)) = (p["link"].as_u64(), from) {
                    if self.clicked.len() >= RECENT_DOWNLOADS {
                        self.clicked.clear();
                    }
                    self.clicked.insert(link, from);
                }
            }
            ("Page.fileChooserOpened", Some(session)) => self.picker(session, p),
            (UPLOADING | UPLOADED, Some(session)) => {
                let input = p["backendNodeId"]
                    .as_u64()
                    .map(|node| (session.into(), node));
                let picker = input.and_then(|input| self.pickers.get_mut(&input));
                match picker {
                    Some(picker) if event.method == UPLOADING => picker.uploading = true,
                    Some(picker) if picker.uploading => drop(picker.uploaded.send(true)),
                    _ => {}
                }
            }
            ("Page.downloadWillBegin" | "Browser.downloadWillBegin", _) => {
                self.download(event.session.as_deref(), p, attached, allowed);
            }
            ("Browser.downloadProgress", None) => self.progress(p),
            _ => {}
        }
    }

    fn root(&self, session: &str) -> Option<Root> {
        lock(&self.roots).get(session).cloned()
    }

    fn session(&self, session: &str) -> Option<Source> {
        if let Some(root) = self.root(session) {
            return Some(
                self.frame(&root.frame)
                    .filter(|frame| frame.session == session)
                    .map_or_else(|| root.source(), |frame| frame.source.clone()),
            );
        }
        self.documents
            .values()
            .find(|doc| doc.frame.session == session)
            .map(|doc| doc.frame.source.clone())
            .or_else(|| {
                let owner = self.cdp.frame_owner(session)?;
                self.root(&owner).map(|root| root.source())
            })
    }

    fn frame(&self, frame: &str) -> Option<&Frame> {
        self.documents.get(frame).map(|doc| &doc.frame)
    }

    fn frame_root(&self, frame: &str) -> Option<Root> {
        lock(&self.roots)
            .values()
            .find(|root| root.frame == frame)
            .cloned()
    }

    fn document(&mut self, frame: &str, session: &str, source: Source) {
        let (alive, document) = watch::channel(());
        let frame_info = Frame {
            source,
            session: session.to_owned(),
            document,
        };
        self.documents.insert(
            frame.to_owned(),
            Document {
                frame: frame_info,
                _alive: alive,
            },
        );
    }

    fn commit(&mut self, session: &str, frame: &Value) {
        let Some(id) = frame["id"].as_str() else {
            return;
        };
        let Some(source) = self.session(session) else {
            return;
        };
        let main = {
            let mut roots = lock(&self.roots);
            roots.get_mut(session).is_some_and(|root| {
                if root.frame != id {
                    return false;
                }
                if frame["url"] != "about:blank" {
                    root.opening = false;
                    root.shown = true;
                }
                true
            })
        };
        if main {
            if frame["url"] != "about:blank" {
                self.popups.remove(id);
            }
            self.documents
                .retain(|_, doc| doc.frame.source.tab != source.tab);
            self.apps.cancel(Some(&source.tab));
        }
        let origin = security_origin(&frame["securityOrigin"]);
        self.document(id, session, Source { origin, ..source });
    }

    /// A script wrote the frame's page anew. A tab filled by its opener never
    /// navigates, so this shows it. Its frames and prompts stay: the browser
    /// reports the ones that go.
    fn rewritten(&mut self, session: &str, frame: &Value) {
        let (Some(id), Some(source)) = (frame["id"].as_str(), self.session(session)) else {
            return;
        };
        if let Some(root) = lock(&self.roots).get_mut(session)
            && root.frame == id
        {
            root.shown = true;
            self.popups.remove(id);
        }
        let origin = security_origin(&frame["securityOrigin"]);
        match self.documents.get_mut(id) {
            Some(doc) if doc.frame.session == session => doc.frame.source.origin = origin,
            _ => self.document(id, session, Source { origin, ..source }),
        }
    }

    fn detached(&mut self, session: &str, remove: bool) {
        if let Some(root) = self.root(session) {
            self.apps.cancel(Some(&root.tab));
            // Nothing would cancel a request made for this tab from now on.
            self.popups.retain(|_, from| from.tab != root.tab);
            self.clicked.retain(|_, from| from.tab != root.tab);
            self.documents
                .retain(|_, doc| doc.frame.source.tab != root.tab);
            if remove {
                lock(&self.roots).remove(session);
            }
        } else {
            self.documents.retain(|_, doc| doc.frame.session != session);
        }
    }

    fn popup(&mut self, info: &Value) {
        if info["browserContextId"] != self.context.as_str() {
            return;
        }
        let (Some(target), Some(opener)) = (info["targetId"].as_str(), info["openerId"].as_str())
        else {
            return;
        };
        if self.frame_root(target).is_some_and(|root| root.shown) {
            return;
        }
        let from = info["openerFrameId"]
            .as_str()
            .and_then(|frame| self.frame(frame))
            .or_else(|| self.frame(opener))
            .map(|frame| frame.source.clone());
        if let Some(from) = from {
            if self.popups.len() >= RECENT_DOWNLOADS {
                self.popups.clear();
            }
            // The document that opened it, not one the opener shows later.
            self.popups.entry(target.to_owned()).or_insert(from);
        }
    }

    fn picker(&mut self, session: &str, p: &Value) {
        let Some(frame) = p["frameId"].as_str() else {
            return;
        };
        let Some(source) = self.session(session) else {
            return;
        };
        let Some(node) = p["backendNodeId"].as_u64() else {
            // showOpenFilePicker has already rejected; there is no input to fill.
            self.apps.report(
                &source.tab,
                FileActivity::FilePicker,
                FileOutcome::Refused,
                None,
            );
            return;
        };
        let key = (session.to_owned(), node);
        let open = self.pickers.get(&key);
        if open.is_none_or(|open| open.uploaded.is_closed()) {
            let (sender, uploaded) = watch::channel(false);
            let picker = Picker {
                uploaded: sender,
                uploading: false,
            };
            self.pickers.insert(key.clone(), picker);
            if self.frame(frame).is_none_or(|doc| doc.session != session) {
                self.document(frame, session, source);
            }
            let doc = &self.documents[frame].frame;
            let (source, document) = (doc.source.clone(), doc.document.clone());
            let (cdp, apps, frame, multiple) = (
                self.cdp.clone(),
                self.apps.clone(),
                frame.to_owned(),
                p["mode"] == "selectMultiple",
            );
            let moment = apps.moment(&source.tab);
            self.work.spawn(async move {
                choose(
                    cdp, apps, moment, source, document, uploaded, &key, &frame, multiple,
                )
                .await;
                Job::Picker(key)
            });
        }
    }

    fn download(&mut self, session: Option<&str>, p: &Value, attached: bool, allowed: bool) {
        let Some(guid) = guid(p) else { return };
        if self.downloads.contains_key(guid) || self.seen.iter().any(|seen| seen == guid) {
            return;
        }
        let frame = p["frameId"].as_str();
        let root = frame.and_then(|frame| self.frame_root(frame));
        let document = frame.and_then(|frame| self.frame(frame));
        let opener = frame
            .filter(|_| root.as_ref().is_none_or(|root| !root.shown))
            .and_then(|frame| {
                let link = || self.clicked.get(lock(&self.links).get(frame)?);
                self.popups.get(frame).or_else(link)
            });
        let from = if let Some(from) = opener {
            Some(from.clone())
        } else if let Some(root) = &root {
            Some(
                document
                    .filter(|doc| doc.source.tab == root.tab)
                    .map_or_else(|| root.source(), |doc| doc.source.clone()),
            )
        } else {
            document
                .map(|doc| doc.source.clone())
                .or_else(|| session.and_then(|session| self.session(session)))
        };
        let Some(mut from) = from else { return };
        // Empty, or with a page that this has not heard of yet.
        let unknown = opener.is_some() || (root.is_some() && document.is_none());
        let tab =
            (frame.filter(|_| unknown && self.closes.load(Ordering::Acquire))).map(|target| {
                NewTab {
                    cdp: self.cdp.clone(),
                    roots: self.roots.clone(),
                    target: target.to_owned(),
                }
            });
        if self.seen.len() == RECENT_DOWNLOADS {
            self.seen.pop_front();
        }
        self.seen.push_back(guid.to_owned());
        let opening = root.is_some_and(|root| root.opening);
        let asks = attached && allowed && !opening;
        if !asks {
            let outcome = if attached || opening {
                FileOutcome::Refused
            } else {
                FileOutcome::NoApp
            };
            self.apps
                .report(&from.tab, FileActivity::Download, outcome, None);
        }
        let want = AppWant::Download {
            url: p["url"].as_str().unwrap_or_default().into(),
            filename: p["suggestedFilename"].as_str().unwrap_or_default().into(),
        };
        let ask = |apps: &dyn AppRequests, from: &Source, want| {
            let passwords = from.passwords.read().values();
            apps.request(&from.tab, from.origin.clone(), want, &passwords)
        };
        let asked = match &tab {
            None if asks => ask(&*self.apps, &from, want.clone()),
            _ => None,
        };
        let Some(staging) = &self.staging else { return };
        let job = Transfer {
            cdp: self.cdp.clone(),
            context: self.context.clone(),
            staging: staging.clone(),
            saves: self.saves.clone(),
            guid: guid.to_owned(),
            most_waiting: self.most_waiting.load(Ordering::Acquire),
            running: true,
        };
        if asked.is_none() && !(asks && tab.is_some()) {
            // Dropping the job asks Chromium to cancel. Terminal progress
            // removes what is at the final name by then.
            if let Some(tab) = tab {
                tokio::spawn(async move { tab.settle(&mut from).await });
            }
            return;
        }
        let (progress, terminal) = watch::channel(Progress::Running);
        self.downloads.insert(guid.to_owned(), progress);
        let (apps, open, active) = (self.apps.clone(), self.open.clone(), self.active.clone());
        active.fetch_add(1, Ordering::Release);
        let active = Active(active);
        self.work.spawn(async move {
            let _active = active;
            let guid = job.guid.clone();
            let (asked, full) = match tab {
                Some(tab) => {
                    let full = job.room_while(&terminal, tab.settle(&mut from)).await;
                    (ask(&*apps, &from, want), full)
                }
                None => (asked, false),
            };
            if let Some(mut answer) = asked
                && let Some(outcome) = job.finish(&*apps, &mut answer, terminal, full, open).await
            {
                let request = Some(answer.request());
                apps.report(&from.tab, FileActivity::Download, outcome, request);
            }
            Job::Download(guid)
        });
    }

    /// Its job ended, and with it the last use of the file.
    fn finished(&mut self, guid: &str) {
        self.downloads.remove(guid);
        if let Some(staging) = &self.staging {
            staging.discard(guid);
        }
    }

    fn progress(&mut self, p: &Value) {
        let Some(guid) = guid(p) else { return };
        let terminal = match p["state"].as_str() {
            Some("completed") => Progress::Complete,
            Some("canceled") => Progress::Failed,
            _ => Progress::Running,
        };
        if let Some(progress) = self.downloads.get(guid) {
            if terminal != Progress::Running {
                progress.send_replace(terminal);
            }
        } else if let Some(staging) = &self.staging {
            // A transfer without a known source, or already refused, has
            // no permission to remain. This directory belongs to this context.
            if terminal != Progress::Running {
                staging.discard(guid);
            }
            // Chromium keeps the part of an interrupted download to resume it,
            // until it is cancelled.
            if terminal == Progress::Failed || staging.in_progress(guid) {
                self.cancel(guid);
            }
        }
    }
}

/// A new tab that began a download before its page was known.
struct NewTab {
    cdp: Arc<Cdp>,
    roots: Arc<Mutex<HashMap<String, Root>>>,
    target: String,
}

impl NewTab {
    /// Closes it if it is empty. If it came to show a page after all, that
    /// page asks and not the one that opened it: `from` becomes that page.
    async fn settle(self, from: &mut Source) {
        let target = json!({ "targetId": self.target });
        let info = self.cdp.call(None, "Target.getTargetInfo", target.clone());
        let info = info.await.unwrap_or_default();
        match info.pointer("/targetInfo/url").and_then(Value::as_str) {
            None => {}
            Some("" | "about:blank") => {
                let used = |root: &Root| root.frame == self.target && root.shown;
                if !lock(&self.roots).values().any(used) {
                    (self.cdp).send_and_forget(None, "Target.closeTarget", target);
                }
            }
            Some(url) => {
                // The window is adding the tab now, or it closed again.
                let root = tokio::time::timeout(ADOPTED_WITHIN, self.adopted());
                if let Ok(root) = root.await {
                    *from = root.source();
                }
                from.origin = security_origin(&json!(url));
            }
        }
    }

    async fn adopted(&self) -> Root {
        loop {
            let root = |root: &&Root| root.frame == self.target;
            if let Some(root) = lock(&self.roots).values().find(root) {
                return root.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn behavior(context: &str, staging: Option<&str>) -> Value {
    if let Some(path) = staging {
        json!({ "behavior": "allowAndName", "eventsEnabled": true,
            "browserContextId": context, "downloadPath": path })
    } else {
        json!({ "behavior": "deny", "eventsEnabled": true, "browserContextId": context })
    }
}

fn guid(p: &Value) -> Option<&str> {
    p["guid"].as_str().filter(|guid| is_guid(guid))
}

fn is_guid(guid: &str) -> bool {
    guid.len() == 36 && guid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn security_origin(origin: &Value) -> String {
    origin
        .as_str()
        .and_then(|origin| url::Url::parse(origin).ok())
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|| "null".into())
}

struct Active(Arc<AtomicUsize>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct Transfer {
    cdp: Arc<Cdp>,
    context: String,
    staging: Arc<Staging>,
    saves: Arc<Saves>,
    guid: String,
    most_waiting: u64,
    running: bool,
}

impl Transfer {
    /// Returns at a look that finds too little room on the disk for the
    /// download to go on.
    async fn crowds(&self, looks: &mut Interval, progress: &watch::Receiver<Progress>) {
        loop {
            looks.tick().await;
            // A whole file takes no more.
            if *progress.borrow() != Progress::Running {
                continue;
            }
            // A volume that hangs must not hold up the other tabs.
            let (staging, guid) = (self.staging.clone(), self.guid.clone());
            let look = tokio::task::spawn_blocking(move || {
                Some((staging.part_size(&guid)?, free_space(staging.path()).ok()?))
            });
            if let Ok(Some((size, free))) = look.await
                && size > most_waiting(free).min(self.most_waiting)
                // It can be whole since.
                && *progress.borrow() == Progress::Running
            {
                return;
            }
        }
    }

    /// Waits for `settled` and says whether the download had to stop meanwhile.
    async fn room_while(
        &self,
        progress: &watch::Receiver<Progress>,
        settled: impl Future<Output = ()>,
    ) -> bool {
        let mut looks = tokio::time::interval(LOOK_AT_DISK);
        let mut settled = std::pin::pin!(settled);
        tokio::select! {
            biased;
            () = &mut settled => return false,
            () = self.crowds(&mut looks, progress) => self.cancel(),
        }
        settled.await;
        true
    }

    fn cancel(&self) {
        self.cdp.send_and_forget(
            None,
            "Browser.cancelDownload",
            json!({ "browserContextId": self.context, "guid": self.guid }),
        );
    }

    /// `full` says that the download already stopped for want of room.
    async fn finish(
        mut self,
        apps: &dyn AppRequests,
        answer: &mut AppDecision,
        mut progress: watch::Receiver<Progress>,
        mut full: bool,
        open: Arc<AtomicBool>,
    ) -> Option<FileOutcome> {
        let mut looks = tokio::time::interval(LOOK_AT_DISK);
        let mut ending = progress.clone();
        let settled = loop {
            tokio::select! {
                biased;
                () = std::future::ready(()),
                    if std::mem::take(&mut full) && *progress.borrow() != Progress::Complete => {}
                given = answer.wait() => break Some(given),
                _ = ending.wait_for(|p| *p == Progress::Failed) => break None,
                () = self.crowds(&mut looks, &progress) => {}
            }
            if apps.no_space(answer.request()) {
                if answer.withdraw() {
                    return Some(FileOutcome::Failed);
                }
                // It ended just now. A yes counts.
                break Some(answer.wait().await);
            }
        };
        let Some(answer) = settled else {
            // Not if the request just ended another way, as the agent knows
            // of that already.
            let failed =
                answer.withdraw() || matches!(answer.wait().await, Some(AppAnswer::Save { .. }));
            return failed.then_some(FileOutcome::Failed);
        };
        let Some(AppAnswer::Save { path, replace }) = answer else {
            let _ = self
                .cdp
                .call(
                    None,
                    "Browser.cancelDownload",
                    json!({ "browserContextId": self.context, "guid": self.guid }),
                )
                .await;
            self.running = false;
            return None;
        };
        let complete = progress
            .wait_for(|p| *p != Progress::Running)
            .await
            .is_ok_and(|p| *p == Progress::Complete);
        self.running = !complete;
        let saved = complete
            && tokio::task::spawn_blocking(move || {
                downloads::save(
                    &self.staging,
                    &self.guid,
                    Path::new(&path.0),
                    replace,
                    &open,
                    &self.saves,
                )
            })
            .await
            .is_ok_and(|saved| saved.is_ok());
        Some(if saved {
            FileOutcome::Finished
        } else {
            FileOutcome::Failed
        })
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if self.running {
            self.cancel();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn choose(
    cdp: Arc<Cdp>,
    apps: Arc<dyn AppRequests>,
    moment: Moment,
    source: Source,
    mut document: watch::Receiver<()>,
    mut uploaded: watch::Receiver<bool>,
    (session, node): &InputKey,
    frame: &str,
    multiple: bool,
) {
    let mut notified = false;
    let refuse = |request| {
        let refused = FileOutcome::Refused;
        apps.report(&source.tab, FileActivity::FilePicker, refused, request);
    };
    let work = async {
        let Some(input) = Input::resolve(&cdp, session, frame, *node).await else {
            refuse(None);
            return;
        };
        let attrs = cdp
            .call(
                Some(session),
                "DOM.describeNode",
                json!({ "objectId": input.id }),
            )
            .await;
        let supported = attrs.ok().is_some_and(|result| {
            result["node"]["nodeName"] == "INPUT"
                && !result["node"]["attributes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .step_by(2)
                    .any(|name| name == "webkitdirectory")
        });
        notified = true;
        let mut pending = if supported {
            apps.request_since(
                moment,
                &source.tab,
                source.origin,
                AppWant::Files { multiple },
                &source.passwords.read().values(),
            )
        } else {
            refuse(None);
            None
        };
        let answer = match &mut pending {
            Some(pending) => tokio::select! {
                biased;
                answer = pending.wait() => answer,
                true = async { uploaded.wait_for(|uploaded| *uploaded).await.is_ok() } => {
                    apps.uploaded(pending.request());
                    pending.wait().await
                }
            },
            None => None,
        };
        let filled = *uploaded.borrow();
        // The input can open its next picker.
        drop(uploaded);
        if let Some(AppAnswer::Files { paths }) = answer {
            let files: Vec<_> = paths.into_iter().map(|path| path.0).collect();
            if cdp
                .call(
                    Some(session),
                    "DOM.setFileInputFiles",
                    json!({ "objectId": input.id, "files": files }),
                )
                .await
                .is_ok()
            {
                return;
            }
            refuse(pending.as_ref().map(AppDecision::request));
        }
        let uploaded = filled || apps.moment(&source.tab).uploads != moment.uploads;
        input.cancel(uploaded).await;
    };
    let interrupted = tokio::select! {
        biased;
        _ = document.changed() => true,
        () = work => false,
    };
    if interrupted && !notified {
        refuse(None);
    }
}

/// A remote handle roots even a detached input until the answer is applied.
struct Input<'a> {
    cdp: &'a Cdp,
    session: &'a str,
    id: String,
}

impl<'a> Input<'a> {
    async fn resolve(cdp: &'a Arc<Cdp>, session: &'a str, frame: &str, node: u64) -> Option<Self> {
        let world = cdp
            .call(
                Some(session),
                "Page.createIsolatedWorld",
                json!({ "frameId": frame, "worldName": "clast-file-picker" }),
            )
            .await
            .ok()?;
        let late_cdp = Arc::downgrade(cdp);
        let late_session = session.to_owned();
        let element = cdp
            .call_creating(
                Some(session),
                "DOM.resolveNode",
                json!({ "backendNodeId": node, "executionContextId": world["executionContextId"] }),
                Box::new(move |element| {
                    if let (Some(cdp), Some(id)) =
                        (late_cdp.upgrade(), element["object"]["objectId"].as_str())
                    {
                        release_input(&cdp, &late_session, id);
                    }
                }),
            )
            .await
            .ok()?;
        let id = element["object"]["objectId"].as_str()?.to_owned();
        let input = Self { cdp, session, id };
        // Only this isolated world sees the property.
        input
            .run("function () { this.clastFilesBefore = this.files; }")
            .await;
        Some(input)
    }

    async fn run(&self, function: &str) {
        let call = json!({
            "objectId": self.id,
            "functionDeclaration": function,
            "returnByValue": true,
        });
        let _ = (self.cdp)
            .call(Some(self.session), "Runtime.callFunctionOn", call)
            .await;
    }

    async fn cancel(&self, uploaded: bool) {
        // Files that came another way meanwhile, by an agent's upload, are
        // the page's answer: a cancel after them could make it drop them.
        // They can have come before `clastFilesBefore` was taken.
        self.run(&format!(
            "function () {{ \
                if (this.files !== this.clastFilesBefore) return; \
                if ({uploaded} && this.files.length) return; \
                this.dispatchEvent(new Event('cancel', {{ bubbles: true }})); \
            }}",
        ))
        .await;
    }
}

impl Drop for Input<'_> {
    fn drop(&mut self) {
        release_input(self.cdp, self.session, &self.id);
    }
}

fn release_input(cdp: &Cdp, session: &str, id: &str) {
    cdp.send_and_forget(
        Some(session),
        "Runtime.releaseObject",
        json!({ "objectId": id }),
    );
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what the app is asked, as tab and origin.
    struct App(
        Mutex<Vec<(String, String)>>,
        watch::Sender<AppState>,
        AtomicUsize,
    );

    impl AppRequests for App {
        fn attached(&self) -> watch::Receiver<AppState> {
            self.1.subscribe()
        }

        fn request(
            &self,
            tab: &TabId,
            origin: String,
            _: AppWant,
            _: &[String],
        ) -> Option<AppDecision> {
            lock(&self.0).push((tab.0.clone(), origin));
            None
        }

        fn cancel(&self, _: Option<&TabId>) {
            self.2.fetch_add(1, Ordering::Relaxed);
        }

        fn report(&self, _: &TabId, _: FileActivity, _: FileOutcome, _: Option<u64>) {}
    }

    /// Tab `t1` shows a page of `one.test` in target `A` and opened target
    /// `B`, now tab `t2`. `shown`: `B` had its page before it was attached.
    fn opened(shown: bool) -> (Actor, Arc<App>) {
        let (cdp, _sent, _events) =
            crate::cdp::tests::detached_cdp(std::time::Duration::from_secs(1));
        let app = Arc::new(App(
            Mutex::default(),
            watch::channel(AppState::Attached).0,
            AtomicUsize::new(0),
        ));
        let mut actor = Actor {
            cdp: Arc::new(cdp),
            context: "context".into(),
            profile: PathBuf::new(),
            saves: Arc::default(),
            apps: app.clone(),
            roots: Arc::default(),
            documents: HashMap::new(),
            popups: HashMap::new(),
            links: Arc::default(),
            clicked: HashMap::new(),
            seen: VecDeque::new(),
            downloads: HashMap::new(),
            pickers: HashMap::new(),
            staging: None,
            looks: 0,
            next_look: None,
            open: Arc::new(AtomicBool::new(true)),
            active: Arc::default(),
            closes: Arc::default(),
            most_waiting: Arc::new(AtomicU64::new(u64::MAX)),
            work: JoinSet::new(),
        };
        let root = |frame: &str, tab: &str, shown| Root {
            frame: frame.into(),
            tab: TabId(tab.into()),
            passwords: Default::default(),
            opening: false,
            shown,
        };
        lock(&actor.roots).insert("SA".into(), root("A", "t1", true));
        commit(&mut actor, "SA", "A", "https://one.test");
        target(&mut actor, "Target.targetCreated");
        lock(&actor.roots).insert("SB".into(), root("B", "t2", shown));
        (actor, app)
    }

    fn send(actor: &mut Actor, session: Option<&str>, method: &str, params: Value) {
        let event = Event {
            session: session.map(str::to_owned),
            method: method.into(),
            params,
        };
        actor.event(event, true, true);
    }

    fn commit(actor: &mut Actor, session: &str, frame: &str, origin: &str) {
        let frame = json!({ "id": frame, "url": origin, "securityOrigin": origin });
        let params = json!({ "frame": frame });
        send(actor, Some(session), "Page.frameNavigated", params);
    }

    fn target(actor: &mut Actor, method: &str) {
        let info = json!({ "targetId": "B", "openerId": "A", "browserContextId": "context" });
        send(actor, None, method, json!({ "targetInfo": info }));
    }

    #[test]
    fn waiting_downloads_never_fill_the_disk() {
        assert_eq!(most_waiting(ROOMY), u64::MAX);
        assert_eq!(most_waiting(RESERVE), 0);
        assert!(most_waiting(200 << 20) > 100 << 10, "a small file fits");
        let mut free = ROOMY - 1;
        // Each of many takes all it may.
        for _ in 0..100 {
            free -= most_waiting(free);
        }
        assert!(free >= RESERVE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_leaves_room_also_before_its_question() {
        let (cdp, mut sent, _events) = crate::cdp::tests::detached_cdp(Duration::from_secs(1));
        let profile = tempfile::tempdir().unwrap();
        let mut job = Transfer {
            cdp: Arc::new(cdp),
            context: "context".into(),
            staging: Arc::new(Staging::new(profile.path()).unwrap()),
            saves: Arc::default(),
            guid: GUID.into(),
            most_waiting: u64::MAX,
            running: true,
        };
        let part = job.staging.path().join(format!("{GUID}.crdownload"));
        std::fs::write(part, "part").unwrap();
        let (_progress, terminal) = watch::channel(Progress::Running);
        let settled = || tokio::time::sleep(ADOPTED_WITHIN);
        assert!(!job.room_while(&terminal, settled()).await);
        assert!(sent.try_recv().is_err(), "it goes on");

        job.most_waiting = 3;
        let (_whole, complete) = watch::channel(Progress::Complete);
        assert!(!job.room_while(&complete, settled()).await);
        let began = Instant::now();
        assert!(job.room_while(&terminal, settled()).await);
        assert_eq!(began.elapsed(), ADOPTED_WITHIN, "the tab still settles");
        let told = String::from_utf8(sent.try_recv().unwrap()).unwrap();
        assert!(told.contains("Browser.cancelDownload"), "{told}");
    }

    #[tokio::test]
    async fn files_answer_only_a_picker_that_opened_before_them() {
        let (mut actor, _app) = opened(false);
        let chooser = json!({ "frameId": "A", "backendNodeId": 7, "mode": "selectSingle" });
        let input = ("SA".to_owned(), 7);
        let tell = |actor: &mut Actor, method: &str, node: u64| {
            send(actor, Some("SA"), method, json!({ "backendNodeId": node }));
        };
        let open = |actor: &mut Actor| {
            send(actor, Some("SA"), "Page.fileChooserOpened", chooser.clone());
        };
        let answered = |actor: &Actor| *actor.pickers[&input].uploaded.borrow();
        // The page opens it as it gets the files.
        tell(&mut actor, UPLOADING, 7);
        open(&mut actor);
        tell(&mut actor, UPLOADED, 7);
        assert!(!answered(&actor));
        tell(&mut actor, UPLOADING, 8);
        tell(&mut actor, UPLOADED, 8);
        assert!(!answered(&actor));
        tell(&mut actor, UPLOADING, 7);
        tell(&mut actor, UPLOADED, 7);
        assert!(answered(&actor));
        // Its question ends, and the input opens another before its job does.
        actor.work.abort_all();
        while actor.work.join_next().await.is_some() {}
        assert!(actor.pickers[&input].uploaded.is_closed());
        open(&mut actor);
        assert!(!actor.pickers[&input].uploaded.is_closed());
        assert!(!answered(&actor));
    }

    const GUID: &str = "00000000-0000-0000-0000-000000000000";

    fn download(actor: &mut Actor, app: &App) -> Vec<(String, String)> {
        let params = json!({ "frameId": "B", "guid": GUID, "url": "https://one.test/file" });
        send(actor, None, "Browser.downloadWillBegin", params);
        std::mem::take(&mut lock(&app.0))
    }

    fn asked(tab: &str, origin: &str) -> Vec<(String, String)> {
        vec![(tab.into(), origin.into())]
    }

    #[test]
    fn a_new_tab_that_only_downloads_counts_as_the_document_that_opened_it() {
        let (mut actor, app) = opened(false);
        // The opener moves on before the download begins.
        commit(&mut actor, "SA", "A", "https://two.test");
        target(&mut actor, "Target.targetInfoChanged");
        assert_eq!(download(&mut actor, &app), asked("t1", "https://one.test"));
    }

    /// Chromium names no opener for the tab of a Ctrl+click.
    #[test]
    fn a_download_from_a_clicked_link_counts_as_the_document_with_the_link() {
        for gone in [false, true] {
            let (mut actor, app) = opened(false);
            actor.popups.clear();
            let click = |actor: &mut Actor, frame: &str, link: u64| {
                let link = json!({ "frameId": frame, "link": link });
                send(actor, Some("SA"), crate::cdp::LINK_OPENS, link);
            };
            click(&mut actor, "A", 7);
            lock(&actor.links).insert("B".into(), 7);
            // So does a later click, in a frame of another site.
            commit(&mut actor, "SA", "F", "https://three.test");
            click(&mut actor, "F", 8);
            // The page with the link moves on before the download begins.
            commit(&mut actor, "SA", "A", "https://two.test");
            if gone {
                send(&mut actor, Some("SA"), "Inspector.detached", json!({}));
            }
            let (tab, origin) = match gone {
                true => ("t2", "null"),
                false => ("t1", "https://one.test"),
            };
            assert_eq!(download(&mut actor, &app), asked(tab, origin));
        }
    }

    #[test]
    fn a_tab_that_showed_a_page_before_it_was_attached_owns_its_downloads() {
        let (mut actor, app) = opened(true);
        let context = json!({ "origin": "https://one.test",
            "auxData": { "isDefault": true, "frameId": "B" } });
        let params = json!({ "context": context });
        let created = "Runtime.executionContextCreated";
        send(&mut actor, Some("SB"), created, params);
        assert_eq!(download(&mut actor, &app), asked("t2", "https://one.test"));
    }

    #[test]
    fn a_download_is_never_asked_for_an_opener_that_is_gone() {
        for gone in ["Inspector.detached", "Inspector.targetCrashed"] {
            let (mut actor, app) = opened(false);
            send(&mut actor, Some("SA"), gone, json!({}));
            target(&mut actor, "Target.targetInfoChanged");
            assert_eq!(download(&mut actor, &app), asked("t2", "null"), "{gone}");
        }
    }

    #[test]
    fn a_page_that_is_written_anew_keeps_its_prompts_and_owns_its_downloads() {
        let (mut actor, app) = opened(false);
        let cancelled = app.2.load(Ordering::Relaxed);
        for (session, frame) in [("SA", "A"), ("SB", "B")] {
            let frame = json!({ "id": frame, "url": "about:blank",
                "securityOrigin": "https://three.test" });
            let opened = "Page.documentOpened";
            send(&mut actor, Some(session), opened, json!({ "frame": frame }));
        }
        assert_eq!(app.2.load(Ordering::Relaxed), cancelled);
        assert!(actor.documents["A"].frame.document.has_changed().is_ok());
        assert_eq!(
            download(&mut actor, &app),
            asked("t2", "https://three.test")
        );
    }

    /// #935: Chromium renames the part while it is told to cancel. If the part
    /// is gone by then, an empty file stays at the final name.
    #[test]
    fn a_refused_download_leaves_its_part_to_chromium() {
        let (mut actor, app) = opened(false);
        let (cdp, mut sent, _events) = crate::cdp::tests::detached_cdp(Duration::from_secs(1));
        actor.cdp = Arc::new(cdp);
        let profile = tempfile::tempdir().unwrap();
        let staging = Arc::new(Staging::new(profile.path()).unwrap());
        let complete = staging.path().join(GUID);
        let part = staging.path().join(format!("{GUID}.crdownload"));
        actor.staging = Some(staging);
        let mut cancels = || {
            std::iter::from_fn(|| sent.try_recv().ok())
                .filter(|sent| String::from_utf8_lossy(sent).contains("Browser.cancelDownload"))
                .count()
        };
        let progress = |actor: &mut Actor, state: &str| {
            let params = json!({ "guid": GUID, "state": state });
            send(actor, None, "Browser.downloadProgress", params);
        };

        // It completes before Chromium hears of the refusal.
        std::fs::write(&complete, "complete").unwrap();
        progress(&mut actor, "completed");
        assert!(!complete.exists());

        // It completes just as the job that refused it ends.
        let running = watch::channel(Progress::Running).0;
        actor.downloads.insert(GUID.into(), running);
        std::fs::write(&complete, "complete").unwrap();
        progress(&mut actor, "completed");
        assert!(complete.exists());
        actor.finished(GUID);
        assert!(!complete.exists());

        std::fs::write(&part, "part").unwrap();
        assert_eq!(cancels(), 0);
        download(&mut actor, &app);
        assert_eq!(cancels(), 1);
        // Interrupted by a failed move: Chromium keeps the part until it is
        // cancelled, and forgets the empty file.
        std::fs::write(&complete, "").unwrap();
        progress(&mut actor, "canceled");
        assert_eq!(cancels(), 1);
        assert!(part.exists());
        assert!(!complete.exists());
    }

    /// #943
    #[tokio::test(start_paused = true)]
    async fn chromium_is_told_to_deny_only_after_the_approved_downloads() {
        let (mut actor, app) = opened(false);
        let (cdp, mut sent, _cdp) = crate::cdp::tests::detached_cdp(Duration::from_secs(60));
        actor.cdp = Arc::new(cdp);
        let profile = tempfile::tempdir().unwrap();
        actor.profile = profile.path().into();
        let running = watch::channel(Progress::Running).0;
        actor.downloads.insert(GUID.into(), running);
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        actor.work.spawn(async move {
            ended.await.unwrap();
            Job::Download(GUID.into())
        });
        let (_events, events) = mpsc::channel(1);
        let (_lifetime, ending) = watch::channel(());
        tokio::spawn(actor.run(events, ending, watch::channel(false).0));
        let mut told = async || {
            let sent = tokio::time::timeout(Duration::from_secs(1), sent.recv()).await;
            sent.ok()
                .map(|sent| String::from_utf8(sent.unwrap()).unwrap())
        };

        assert!(told().await.unwrap().contains("allowAndName"));
        app.1.send_replace(AppState::Detached);
        assert_eq!(told().await, None);
        let base = std::fs::read_dir(profile.path().join("download-staging"));
        let staging = base.unwrap().next().unwrap().unwrap().path();
        std::fs::write(staging.join("1".repeat(36)), "unreported").unwrap();
        end.send(()).unwrap();
        assert!(told().await.unwrap().contains(r#""behavior":"deny""#));
        // The question ahead of removing what was not reported.
        assert!(told().await.unwrap().contains("Browser.getVersion"));
    }

    /// #941. The third download is reported between the look and the reply.
    #[tokio::test]
    async fn only_files_of_downloads_nobody_was_asked_about_are_removed() {
        let (mut actor, _app) = opened(false);
        let (cdp, mut sent, _events) = crate::cdp::tests::detached_cdp(Duration::from_secs(1));
        actor.cdp = Arc::new(cdp);
        let profile = tempfile::tempdir().unwrap();
        let staging = Arc::new(Staging::new(profile.path()).unwrap());
        actor.staging = Some(staging.clone());
        let [complete, part, asked] = ["1", "2", "3"].map(|digit| digit.repeat(36));
        for name in [&complete, &format!("{part}.crdownload"), &asked] {
            std::fs::write(staging.path().join(name), "bytes").unwrap();
        }

        for method in ["Page.frameDetached", "Target.detachedFromTarget"] {
            actor.next_look = None;
            send(&mut actor, None, method, json!({}));
            assert!(actor.next_look.is_some(), "{method}");
        }
        actor.looks = LOOKS.len();
        actor.look();
        // Also after the last pause, as the reply or a removal can fail.
        assert!(actor.next_look.is_some());
        assert_eq!(actor.work.len(), 1);
        let running = watch::channel(Progress::Running).0;
        actor.downloads.insert(asked.clone(), running);
        while sent.try_recv().is_ok() {}
        actor.stop_unreported(&[complete.clone(), part.clone(), asked.clone()]);

        assert_eq!(staging.guids(), [asked]);
        let cancels: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|sent| String::from_utf8_lossy(&sent).into_owned())
            .collect();
        assert_eq!(cancels.len(), 1, "{cancels:?}");
        assert!(cancels[0].contains("Browser.cancelDownload") && cancels[0].contains(&part));
    }

    #[tokio::test(start_paused = true)]
    async fn looks_end_and_a_busy_page_does_not_put_them_off() {
        let (mut actor, _app) = opened(false);
        actor.look_again();
        assert_eq!(actor.next_look, None);
        let profile = tempfile::tempdir().unwrap();
        actor.staging = Some(Arc::new(Staging::new(profile.path()).unwrap()));
        actor.look_again();
        let first = actor.next_look;
        tokio::time::advance(LOOKS[0] / 2).await;
        actor.look_again();
        assert_eq!(actor.next_look, first);
        let mut looks = 0;
        while let Some(due) = actor.next_look {
            tokio::time::sleep_until(due).await;
            actor.look();
            looks += 1;
        }
        assert_eq!(looks, LOOKS.len());
        actor.look_again();
        assert_eq!(actor.next_look, Some(Instant::now() + LOOKS[0]));
    }
}
