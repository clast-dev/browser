//! Chromium stages downloads by GUID and intercepts file inputs per CDP session.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, TabId,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;

use crate::cdp::{Cdp, Event};
use crate::download_target::{self, Staging};

const RECENT_DOWNLOADS: usize = 256;

pub(super) fn intercept_picker() -> (&'static str, Value) {
    (
        "Page.setInterceptFileChooserDialog",
        json!({ "enabled": true }),
    )
}

pub(super) struct Files {
    roots: Arc<Mutex<HashMap<String, Root>>>,
    apps: Arc<dyn AppRequests>,
    ready: watch::Receiver<bool>,
    open: Arc<Mutex<bool>>,
    active: Arc<AtomicUsize>,
    // Dropping the context ends the receiver in the actor.
    _lifetime: watch::Sender<()>,
}

#[derive(Clone)]
struct Root {
    frame: String,
    tab: TabId,
}

#[derive(Clone)]
struct Frame {
    tab: TabId,
    session: String,
    origin: String,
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
        apps: Arc<dyn AppRequests>,
    ) -> Self {
        let roots = Arc::default();
        let open = Arc::new(Mutex::new(true));
        let active = Arc::default();
        let (ready, setup) = watch::channel(false);
        let (lifetime, ending) = watch::channel(());
        let events = cdp.subscribe();
        let actor = Actor {
            cdp,
            context,
            profile,
            apps: apps.clone(),
            roots: Arc::clone(&roots),
            documents: HashMap::new(),
            popups: HashMap::new(),
            seen: VecDeque::new(),
            downloads: HashMap::new(),
            pickers: HashSet::new(),
            staging: None,
            open: open.clone(),
            active: Arc::clone(&active),
            work: JoinSet::new(),
        };
        tokio::spawn(actor.run(events, ending, ready));
        Self {
            roots,
            apps,
            ready: setup,
            open,
            active,
            _lifetime: lifetime,
        }
    }

    pub(super) async fn register(&self, session: &str, frame: &str, tab: &TabId) {
        self.ready.clone().wait_for(|ready| *ready).await.ok();
        lock(&self.roots).insert(
            session.to_owned(),
            Root {
                frame: frame.to_owned(),
                tab: tab.clone(),
            },
        );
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
        *lock(&self.open) = false;
        self.apps.cancel(None);
    }
}

struct Actor {
    cdp: Arc<Cdp>,
    context: String,
    profile: PathBuf,
    apps: Arc<dyn AppRequests>,
    roots: Arc<Mutex<HashMap<String, Root>>>,
    documents: HashMap<String, Document>,
    /// Downloads can leave an opener through a target that never shows a
    /// page. Until it commits, the requester is the opener's frame.
    popups: HashMap<String, Frame>,
    seen: VecDeque<String>,
    downloads: HashMap<String, watch::Sender<Progress>>,
    pickers: HashSet<(String, u64)>,
    staging: Option<Arc<Staging>>,
    open: Arc<Mutex<bool>>,
    active: Arc<AtomicUsize>,
    work: JoinSet<Job>,
}

enum Job {
    Download(String),
    Picker((String, u64)),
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
        mut events: broadcast::Receiver<Event>,
        mut ending: watch::Receiver<()>,
        ready: watch::Sender<bool>,
    ) {
        let mut attached = self.apps.attached();
        let mut state = *attached.borrow_and_update();
        let mut allowed = self.mode(state).await;
        ready.send_replace(true);
        loop {
            tokio::select! {
                biased;
                _ = ending.changed() => break,
                changed = attached.changed() => {
                    if changed.is_err() { break; }
                    state = *attached.borrow_and_update();
                    if state == AppState::Closed { break; }
                    allowed = self.mode(state).await;
                    // Events queued across a change of CDP behavior might
                    // have started before this app was attached.
                    for _ in 0..events.len() {
                        match events.try_recv() {
                            Ok(event) => self.event(event, state == AppState::Attached, false),
                            Err(broadcast::error::TryRecvError::Lagged(_)) => self.lagged(),
                            Err(_) => break,
                        }
                    }
                }
                Some(job) = self.work.join_next(), if !self.work.is_empty() => {
                    match job {
                        Ok(Job::Download(guid)) => { self.downloads.remove(&guid); }
                        Ok(Job::Picker(key)) => { self.pickers.remove(&key); }
                        Err(_) => break,
                    }
                }
                event = events.recv() => match event {
                    Ok(event) => self.event(event, state == AppState::Attached, allowed),
                    Err(broadcast::error::RecvError::Lagged(_)) => self.lagged(),
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        *lock(&self.open) = false;
        self.apps.cancel(None);
        self.cdp.send_and_forget(
            None,
            "Browser.setDownloadBehavior",
            behavior(&self.context, None),
        );
        self.work.shutdown().await;
    }

    fn lagged(&mut self) {
        // A lost CDP event could mean a document or a transfer ended.
        self.apps.cancel(None);
        self.documents.clear();
        self.popups.clear();
        for progress in self.downloads.values() {
            progress.send_replace(Progress::Failed);
        }
    }

    async fn mode(&mut self, state: AppState) -> bool {
        if state == AppState::Attached && self.staging.is_none() {
            self.staging = Staging::new(&self.profile).ok().map(Arc::new);
        }
        let staging = self
            .staging
            .as_deref()
            .filter(|_| state == AppState::Attached)
            .and_then(|staging| staging.path().to_str());
        let params = behavior(&self.context, staging);
        let result = self
            .cdp
            .call(None, "Browser.setDownloadBehavior", params)
            .await;
        if result.is_err() && staging.is_some() {
            self.cdp.send_and_forget(
                None,
                "Browser.setDownloadBehavior",
                behavior(&self.context, None),
            );
        }
        staging.is_some() && result.is_ok()
    }

    fn event(&mut self, event: Event, attached: bool, allowed: bool) {
        let p = &event.params;
        match (event.method.as_str(), event.session.as_deref()) {
            ("Page.frameNavigated", Some(session)) => self.commit(session, &p["frame"]),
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
                        doc.frame.origin = origin;
                    } else {
                        self.document(frame, session, source.tab, origin);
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
                    self.document(frame, session, source.tab, "null".into());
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
                }
            }
            ("Page.fileChooserOpened", Some(session)) => self.picker(session, p),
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

    fn session(&self, session: &str) -> Option<Frame> {
        if let Some(root) = self.root(session) {
            return self.frame(&root.frame);
        }
        self.documents
            .values()
            .find(|doc| doc.frame.session == session)
            .map(|doc| doc.frame.clone())
    }

    fn frame(&self, frame: &str) -> Option<Frame> {
        self.documents
            .get(frame)
            .map(|doc| doc.frame.clone())
            .or_else(|| self.popups.get(frame).cloned())
            .or_else(|| {
                let roots = lock(&self.roots);
                let (session, root) = roots.iter().find(|(_, root)| root.frame == frame)?;
                Some(Frame {
                    tab: root.tab.clone(),
                    session: session.clone(),
                    origin: "null".into(),
                    document: watch::channel(()).1,
                })
            })
    }

    fn document(&mut self, frame: &str, session: &str, tab: TabId, origin: String) {
        let (alive, document) = watch::channel(());
        let frame_info = Frame {
            tab,
            session: session.to_owned(),
            origin,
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
        if self.root(session).is_some_and(|root| root.frame == id) {
            self.documents.retain(|_, doc| doc.frame.tab != source.tab);
            self.apps.cancel(Some(&source.tab));
        }
        let origin = security_origin(&frame["securityOrigin"]);
        self.document(id, session, source.tab, origin);
    }

    fn detached(&mut self, session: &str, remove: bool) {
        if let Some(root) = self.root(session) {
            self.apps.cancel(Some(&root.tab));
            self.documents.retain(|_, doc| doc.frame.tab != root.tab);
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
        let from = info["openerFrameId"]
            .as_str()
            .and_then(|frame| self.frame(frame))
            .or_else(|| self.frame(opener));
        if let Some(from) = from {
            if self.popups.len() >= RECENT_DOWNLOADS {
                self.popups.clear();
            }
            self.popups.insert(target.to_owned(), from);
        }
    }

    fn picker(&mut self, session: &str, p: &Value) {
        let Some(frame) = p["frameId"].as_str() else {
            return;
        };
        let Some(source) = self.frame(frame).or_else(|| self.session(session)) else {
            return;
        };
        let Some(node) = p["backendNodeId"].as_u64() else {
            // showOpenFilePicker has already rejected; there is no input to fill.
            self.apps
                .report(&source.tab, FileActivity::FilePicker, FileOutcome::Refused);
            return;
        };
        let key = (session.to_owned(), node);
        if self.pickers.insert(key.clone()) {
            let (cdp, apps, frame, multiple) = (
                self.cdp.clone(),
                self.apps.clone(),
                frame.to_owned(),
                p["mode"] == "selectMultiple",
            );
            self.work.spawn(async move {
                choose(cdp, apps, source, &key.0, &frame, node, multiple).await;
                Job::Picker(key)
            });
        }
    }

    fn download(&mut self, session: Option<&str>, p: &Value, attached: bool, allowed: bool) {
        let Some(guid) = guid(p) else { return };
        if self.downloads.contains_key(guid) || self.seen.iter().any(|seen| seen == guid) {
            return;
        }
        let from = p["frameId"]
            .as_str()
            .and_then(|frame| self.frame(frame))
            .or_else(|| session.and_then(|session| self.session(session)));
        let Some(from) = from else { return };
        if self.seen.len() == RECENT_DOWNLOADS {
            self.seen.pop_front();
        }
        self.seen.push_back(guid.to_owned());
        let answer = match (attached, allowed) {
            (true, true) => self.apps.request(
                &from.tab,
                from.origin,
                AppWant::Download {
                    url: p["url"].as_str().unwrap_or_default().into(),
                    filename: p["suggestedFilename"].as_str().unwrap_or_default().into(),
                    size: None,
                },
            ),
            _ => {
                let outcome = if attached {
                    FileOutcome::Refused
                } else {
                    FileOutcome::NoApp
                };
                self.apps.report(&from.tab, FileActivity::Download, outcome);
                None
            }
        };
        let Some(staging) = &self.staging else { return };
        let job = Transfer {
            cdp: self.cdp.clone(),
            context: self.context.clone(),
            staging: staging.clone(),
            guid: guid.to_owned(),
            running: true,
        };
        let Some(answer) = answer else {
            // Drop asks Chromium to cancel and removes anything already on
            // disk. Terminal progress also cleans up a racing write.
            return;
        };
        let (progress, terminal) = watch::channel(Progress::Running);
        self.downloads.insert(guid.to_owned(), progress);
        let (apps, open, active) = (self.apps.clone(), self.open.clone(), self.active.clone());
        active.fetch_add(1, Ordering::Release);
        let active = Active(active);
        self.work.spawn(async move {
            let _active = active;
            let guid = job.guid.clone();
            if let Some(outcome) = job.finish(answer, terminal, open).await {
                apps.report(&from.tab, FileActivity::Download, outcome);
            }
            Job::Download(guid)
        });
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
            } else if staging.in_progress(guid) {
                self.cdp.send_and_forget(
                    None,
                    "Browser.cancelDownload",
                    json!({ "browserContextId": self.context, "guid": guid }),
                );
            }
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
    let guid = p["guid"].as_str()?;
    (guid.len() == 36 && guid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')).then_some(guid)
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
    guid: String,
    running: bool,
}

impl Transfer {
    async fn finish(
        mut self,
        answer: AppDecision,
        mut progress: watch::Receiver<Progress>,
        open: Arc<Mutex<bool>>,
    ) -> Option<FileOutcome> {
        let answer = tokio::select! {
            biased;
            answer = answer.wait() => answer,
            _ = progress.wait_for(|p| *p == Progress::Failed) => return None,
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
                download_target::save(
                    &self.staging,
                    &self.guid,
                    Path::new(&path.0),
                    replace,
                    &open,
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
            self.cdp.send_and_forget(
                None,
                "Browser.cancelDownload",
                json!({ "browserContextId": self.context, "guid": self.guid }),
            );
        }
        self.staging.discard(&self.guid);
    }
}

async fn choose(
    cdp: Arc<Cdp>,
    apps: Arc<dyn AppRequests>,
    mut source: Frame,
    session: &str,
    frame: &str,
    node: u64,
    multiple: bool,
) {
    let work = async {
        let attrs = cdp
            .call(
                Some(session),
                "DOM.describeNode",
                json!({ "backendNodeId": node }),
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
        let answer = if supported {
            match apps.request(&source.tab, source.origin, AppWant::Files { multiple }) {
                Some(pending) => pending.wait().await,
                None => None,
            }
        } else {
            apps.report(&source.tab, FileActivity::FilePicker, FileOutcome::Refused);
            None
        };
        if let Some(AppAnswer::Files { paths }) = answer {
            let files: Vec<_> = paths.into_iter().map(|path| path.0).collect();
            if cdp
                .call(
                    Some(session),
                    "DOM.setFileInputFiles",
                    json!({ "backendNodeId": node, "files": files }),
                )
                .await
                .is_ok()
            {
                return;
            }
            apps.report(&source.tab, FileActivity::FilePicker, FileOutcome::Refused);
        }
        let _ = cancel_input(&cdp, session, frame, node).await;
    };
    tokio::select! {
        biased;
        _ = source.document.changed() => {}
        () = work => {}
    }
}

async fn cancel_input(
    cdp: &Cdp,
    session: &str,
    frame: &str,
    node: u64,
) -> Result<(), crate::cdp::CdpError> {
    let world = cdp
        .call(
            Some(session),
            "Page.createIsolatedWorld",
            json!({ "frameId": frame, "worldName": "clast-file-picker" }),
        )
        .await?;
    let element = cdp
        .call(
            Some(session),
            "DOM.resolveNode",
            json!({ "backendNodeId": node, "executionContextId": world["executionContextId"],
            "objectGroup": "clast-file-picker" }),
        )
        .await?;
    let dispatched = cdp.call(Some(session), "Runtime.callFunctionOn", json!({
        "objectId": element["object"]["objectId"],
        "functionDeclaration": "function () { this.dispatchEvent(new Event('cancel', { bubbles: true })); }",
        "returnByValue": true,
    })).await;
    cdp.send_and_forget(
        Some(session),
        "Runtime.releaseObject",
        json!({ "objectId": element["object"]["objectId"] }),
    );
    dispatched.map(|_| ())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
