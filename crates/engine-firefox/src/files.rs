//! Downloads and file pickers, which the context's app answers
//! ([`AppRequests`]). Firefox writes a download into the profile while the
//! question is open, and a yes moves the whole file to its place. BiDi has no
//! command that ends a download, so an add-on does ([`Downloads::stop`]).
//! Firefox dismisses every file picker at once and tells the page of a cancel,
//! which [`HUSH`] keeps from it until the app answered.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clast_browser_engine::passwords;
use clast_browser_engine::{
    AppAnswer, AppDecision, AppRequests, AppState, AppWant, EngineError, FileActivity, FileOutcome,
    Moment, Result, TabId, from_page_json,
};
use clast_browser_os::downloads::{self, Saves, Staging};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::bidi::Bidi;
use crate::{CALL, Opened, SANDBOX, SCRIPT_FAILED, Tabs, adopt, dom_function, lock, run_script};

/// How long the documents of a tab get to say what their password fields hold.
const TELLS_WITHIN: Duration = Duration::from_millis(500);
/// How long Firefox gets to end a download.
const STOPS_WITHIN: Duration = Duration::from_secs(5);
/// How long after a failure Firefox is told again whether to take downloads.
const AGAIN: Duration = Duration::from_secs(1);
const MAX_LOADS: usize = 1024;

/// Run in the page's own world as a document starts, where alone it reaches an
/// input that is in no document: its events pass no window.
const HUSH: &str = "() => {
    const { apply } = Reflect;
    const { addEventListener: listen } = EventTarget.prototype;
    const { stopImmediatePropagation: stop, composedPath: path } = Event.prototype;
    const { get: type } = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'type');
    const target = (event) => apply(path, event, [])[0];
    const picks = (node) => {
        try {
            return apply(type, node, []) === 'file';
        } catch {
            return false;
        }
    };
    // Only this keeps an input that the page dropped until its answer.
    const asking = new Set();
    const { add, delete: remove } = Set.prototype;
    const hush = (event) => {
        const node = target(event);
        if (event.isTrusted && picks(node)) {
            apply(stop, event, []);
            apply(add, asking, [node]);
        } else {
            apply(remove, asking, [node]);
        }
    };
    const answered = (event) => apply(remove, asking, [target(event)]);
    const quiet = (node) => {
        if (!picks(node)) return;
        apply(listen, node, ['cancel', hush, true]);
        apply(listen, node, ['change', answered, true]);
    };
    apply(listen, window, ['cancel', hush, true]);
    apply(listen, window, ['change', answered, true]);
    apply(listen, window, ['click', (event) => quiet(target(event)), true]);
    for (const [of, name] of [[HTMLElement, 'click'], [HTMLInputElement, 'showPicker']]) {
        const own = Object.getOwnPropertyDescriptor(of.prototype, name);
        own.value = new Proxy(own.value, {
            apply(method, node, given) {
                quiet(node);
                return apply(method, node, given);
            },
        });
        Object.defineProperty(of.prototype, name, own);
    }
}";

const CANCEL: &str = "(input) => { input.dispatchEvent(new Event('cancel', { bubbles: true })); }";
/// Firefox keeps the files of an input, and tells its page of a cancel, when the
/// chosen ones have the same names, sizes and types: it does not compare what is
/// in them. An empty input takes every choice. Only this sandbox sees the
/// property.
const EMPTY: &str = "(input) => {
    input.clastFiles = new DataTransfer();
    for (const file of input.files) input.clastFiles.items.add(file);
    input.value = '';
}";
const PUT_BACK: &str = "(input) => { input.files = input.clastFiles.files; }";

/// What Firefox reports of files, in its order.
#[derive(Clone)]
pub(crate) enum FileEvent {
    Begins {
        download: Running,
        url: String,
        /// `None` once the tab is gone.
        user_context: Option<String>,
        /// `None` once the page that began it is gone.
        asker: Option<Asker>,
    },
    Ends {
        id: String,
        complete: bool,
    },
    Picker {
        input: String,
        multiple: bool,
        folders: bool,
        asker: Asker,
    },
    /// The document of a browsing context went.
    Left {
        context: String,
    },
}

/// The document that asks.
#[derive(Clone)]
pub(crate) struct Asker {
    context: String,
    url: String,
    /// The tab's top-level context, and its document.
    top: String,
    revision: u64,
}

/// The latest requests for a document. The download of a link with `download`
/// can begin after its page went, and Firefox then names the page that came
/// after.
#[derive(Default)]
pub(crate) struct Loads(VecDeque<Load>);

struct Load {
    context: String,
    request: String,
    navigation: String,
    /// The address that answered.
    answered: Option<String>,
    /// Another document came while it had no answer.
    left: bool,
}

impl Loads {
    pub(crate) fn note(&mut self, method: &str, p: &Value) {
        let Some(context) = p["context"].as_str() else {
            return;
        };
        let request = p["request"]["request"].as_str().unwrap_or_default();
        let known = self.0.iter_mut().find(|load| load.request == request);
        match (method, p["navigation"].as_str(), known) {
            ("network.beforeRequestSent", Some(navigation), None) => {
                if self.0.len() == MAX_LOADS {
                    self.0.pop_front();
                }
                self.0.push_back(Load {
                    context: context.to_owned(),
                    request: request.to_owned(),
                    navigation: navigation.to_owned(),
                    answered: None,
                    left: false,
                });
            }
            ("network.responseStarted", _, Some(load)) => {
                // One in the address itself answers at once, and can be long.
                let url = p["request"]["url"].as_str();
                let url = url.filter(|url| !url.starts_with("data:"));
                load.answered = url.map(|url| without_fragment(url).to_owned());
            }
            ("browsingContext.navigationCommitted", navigation, _) => {
                self.0.retain(|load| Some(&*load.navigation) != navigation);
                for load in self.0.iter_mut().filter(|load| load.context == context) {
                    load.left = true;
                }
            }
            _ => {}
        }
    }

    /// Whether the page that began the download of `url` in `context` went.
    fn left(&self, context: &str, url: &str) -> bool {
        let mut loads = self.0.iter().rev();
        let load = loads.find(|load| {
            load.context == context && load.answered.as_deref() == Some(without_fragment(url))
        });
        load.is_some_and(|load| load.left)
    }
}

fn without_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

impl FileEvent {
    /// What `method` says, with the tabs as they were before it.
    pub(crate) fn of(tabs: &Tabs, loads: &Loads, method: &str, p: &Value) -> Option<Self> {
        let context = p["context"].as_str()?;
        let asker = || {
            let top = tabs.top(context)?;
            let page = tabs.0.get(&top)?;
            let frame = tabs.1.get(context).map(|frame| &frame.url);
            Some(Asker {
                context: context.to_owned(),
                url: frame.unwrap_or(&page.url).clone(),
                revision: page.revision,
                top,
            })
        };
        let id = || Some(p["download"].as_str()?.to_owned());
        Some(match method {
            "browsingContext.downloadWillBegin" => Self::Begins {
                download: Running {
                    id: id()?,
                    name: p["suggestedFilename"].as_str()?.to_owned(),
                    began: p["timestamp"].as_u64()?,
                    progress: watch::Sender::new(Progress::Running),
                },
                url: p["url"].as_str().unwrap_or_default().to_owned(),
                user_context: p["userContext"].as_str().map(str::to_owned),
                asker: (!loads.left(context, p["url"].as_str().unwrap_or_default()))
                    .then(asker)
                    .flatten(),
            },
            "browsingContext.downloadEnd" => Self::Ends {
                id: id()?,
                complete: p["status"] == "complete",
            },
            "input.fileDialogOpened" => Self::Picker {
                input: p["element"]["sharedId"].as_str()?.to_owned(),
                multiple: p["multiple"] == true,
                folders: p["element"]["value"]["attributes"]["webkitdirectory"].is_string(),
                asker: asker()?,
            },
            "browsingContext.navigationCommitted" | "browsingContext.contextDestroyed" => {
                Self::Left {
                    context: context.to_owned(),
                }
            }
            _ => return None,
        })
    }
}

/// The downloads of one Firefox: each in the staging directory until it is
/// whole, also one that nobody was asked about.
pub(crate) struct Downloads {
    pub(crate) saves: Saves,
    staging: Staging,
    addon: PathBuf,
    /// The downloads to end next.
    unwanted: Mutex<Vec<Running>>,
    /// Held while the add-on is installed.
    stopping: tokio::sync::Mutex<()>,
}

impl Downloads {
    pub(crate) fn new(profile: &Path) -> std::io::Result<Self> {
        Ok(Self {
            saves: Saves::default(),
            staging: Staging::new(profile)?,
            addon: profile.join("clast-stop-downloads"),
            unwanted: Mutex::default(),
            stopping: tokio::sync::Mutex::default(),
        })
    }

    /// Where Firefox puts downloads, whether or not somebody decides on them.
    pub(crate) fn preferences(&self) -> String {
        let folder = json!(self.staging.path().to_string_lossy());
        format!(
            "user_pref(\"browser.download.folderList\", 2);\n\
             user_pref(\"browser.download.dir\", {folder});\n"
        )
    }

    /// Gives the file of a download that is complete a name that no other one
    /// gets, as Firefox can use its own again once the file moves.
    fn keep(&self, download: &Running) -> std::io::Result<()> {
        std::fs::rename(self.path(&download.name), self.path(&download.id))
    }

    /// Ends a download that nobody wants. Returns once it is over.
    async fn end(self: &Arc<Self>, bidi: &Arc<Bidi>, download: &Running) {
        let mut progress = download.progress.subscribe();
        let mut pause = Duration::from_secs(1);
        while download.runs() && !bidi.closed() {
            self.stop(bidi, download.clone()).await;
            let ended = progress.wait_for(|progress| *progress != Progress::Running);
            let _ = tokio::time::timeout(pause, ended).await;
            pause = (pause * 2).min(CALL);
        }
        self.staging.discard(&download.id);
    }

    /// Has Firefox end a download and remove its files. The add-on does its work
    /// as it is installed, and goes again.
    async fn stop(self: &Arc<Self>, bidi: &Arc<Bidi>, download: Running) {
        lock(&self.unwanted).push(download);
        let (this, bidi) = (self.clone(), bidi.clone());
        // In a task, which removes the add-on also when this call is dropped.
        let stopping = tokio::spawn(async move {
            let _turn = this.stopping.lock().await;
            let mut downloads = std::mem::take(&mut *lock(&this.unwanted));
            downloads.retain(Running::runs);
            // The turn before took this one too, or it is over.
            if downloads.is_empty() || bidi.closed() {
                return;
            }
            let addon = json!({ "extensionData": { "type": "path", "path": this.addon } });
            let written = this.write_addon(&downloads);
            let installed = match written {
                Ok(()) => bidi.call("webExtension.install", addon, CALL).await,
                Err(e) => Err(EngineError::Engine(e.to_string())),
            };
            if let Err(e) = &installed
                && !bidi.closed()
            {
                eprintln!("firefox: could not end a refused download: {e}");
            }
            if let Ok(installed) = installed {
                let until = Instant::now() + STOPS_WITHIN;
                let goes_on =
                    |download: &Running| download.runs() && this.path(&download.name).exists();
                while downloads.iter().any(goes_on) && Instant::now() < until {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let installed = json!({ "extension": installed["extension"] });
                let _ = bidi.call("webExtension.uninstall", installed, CALL).await;
            }
            let _ = std::fs::remove_dir_all(&this.addon);
        });
        let _ = stopping.await;
    }

    fn path(&self, name: &str) -> PathBuf {
        self.staging.path().join(name)
    }

    fn write_addon(&self, downloads: &[Running]) -> std::io::Result<()> {
        // Another one can have the name by the time it runs.
        let unwanted = downloads.iter().map(|d| (self.path(&d.name), d.began));
        let unwanted: Vec<_> = unwanted.collect();
        let manifest = json!({
            "manifest_version": 2,
            "name": "Stop downloads",
            "version": "1.0",
            "browser_specific_settings": { "gecko": { "id": "stop-downloads@clast.invalid" } },
            "permissions": ["downloads"],
            "background": { "scripts": ["stop.js"] },
        });
        let stop = format!(
            "browser.downloads.search({{ state: 'in_progress' }}).then((all) => {{
                for (const [path, began] of {}) {{
                    const is = (d) => d.filename === path && Date.parse(d.startTime) === began;
                    for (const {{ id }} of all.filter(is)) browser.downloads.cancel(id);
                }}
            }});",
            json!(unwanted)
        );
        // Not the profile, which can be gone.
        std::fs::create_dir(&self.addon)?;
        std::fs::write(self.addon.join("manifest.json"), manifest.to_string())?;
        std::fs::write(self.addon.join("stop.js"), stop)
    }
}

/// Who gets [`FileEvent`]s: one for each context with an app to ask.
pub(crate) type Feeds = Arc<Mutex<Vec<mpsc::UnboundedSender<FileEvent>>>>;

/// What a context's requests need of it.
#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) bidi: Arc<Bidi>,
    pub(crate) tabs: Arc<Mutex<Tabs>>,
    pub(crate) opened: Arc<Mutex<Opened>>,
    pub(crate) user_context: String,
    pub(crate) downloads: Arc<Downloads>,
}

/// A context's requests. Dropping it ends them.
pub(crate) struct Files {
    apps: Arc<dyn AppRequests>,
    _lifetime: oneshot::Sender<()>,
}

impl Files {
    /// Call it inside the runtime, before the context opens a tab.
    pub(crate) fn start(source: Source, feeds: &Feeds, apps: Arc<dyn AppRequests>) -> Self {
        let (feed, events) = mpsc::unbounded_channel();
        lock(feeds).push(feed);
        let hush = json!({
            "functionDeclaration": HUSH,
            "userContexts": [source.user_context],
        });
        source.bidi.tell("script.addPreloadScript", hush);
        let watch = json!({
            "functionDeclaration": format!("({}) => {{ {}; }}", passwords::BINDING, passwords::WATCH),
            "arguments": [{ "type": "channel", "value": { "channel": passwords::BINDING } }],
            "userContexts": [source.user_context],
            "sandbox": SANDBOX,
        });
        source.bidi.tell("script.addPreloadScript", watch);
        source
            .bidi
            .tell("browser.setDownloadBehavior", source.behavior(false));
        let (lifetime, ending) = oneshot::channel();
        let actor = Actor {
            ask: Ask {
                source,
                apps: apps.clone(),
                open: Arc::new(AtomicBool::new(true)),
            },
            downloads: HashMap::new(),
            pickers: HashMap::new(),
            work: JoinSet::new(),
        };
        tokio::spawn(actor.run(events, ending));
        Self {
            apps,
            _lifetime: lifetime,
        }
    }

    pub(crate) fn close_tab(&self, tab: &TabId) {
        self.apps.cancel(Some(tab));
    }
}

impl Source {
    fn behavior(&self, allowed: bool) -> Value {
        let behavior = match allowed {
            true => json!({
                "type": "allowed",
                "destinationFolder": self.downloads.staging.path().to_string_lossy(),
            }),
            false => json!({ "type": "denied" }),
        };
        json!({ "downloadBehavior": behavior, "userContexts": [self.user_context] })
    }

    /// Tells Firefox whether to load downloads, until it knows. Returns `allowed`.
    async fn allow(self, allowed: bool) -> bool {
        let (method, behavior) = ("browser.setDownloadBehavior", self.behavior(allowed));
        while (self.bidi.call(method, behavior.clone(), CALL).await).is_err() {
            tokio::time::sleep(AGAIN).await;
        }
        allowed
    }

    fn tab(&self, top: &str) -> Option<TabId> {
        adopt(&self.tabs, &self.opened, &self.user_context);
        let opened = lock(&self.opened);
        let mut tabs = opened.0.iter();
        tabs.find(|(_, context)| context == top)
            .map(|(tab, _)| tab.clone())
    }

    /// Whether the tab still shows the page `asker` is in.
    fn shows(&self, asker: &Asker) -> bool {
        let tabs = lock(&self.tabs);
        let page = tabs.0.get(&asker.top);
        page.is_some_and(|page| page.revision == asker.revision)
    }

    /// What the documents of the asker's tab say.
    async fn told(&self, asker: &Asker) -> Told {
        #[derive(Deserialize)]
        struct Document {
            url: String,
            origin: String,
            held: Vec<String>,
        }
        let mut contexts = vec![asker.top.clone()];
        {
            let tabs = lock(&self.tabs);
            let frames = tabs.1.iter().filter(|(_, frame)| frame.top == asker.top);
            contexts.extend(frames.map(|(context, _)| context.clone()));
        }
        let script = format!(
            "JSON.stringify({{ url: location.href, origin: self.origin, held: ({})('held') }})",
            dom_function()
        );
        let read = contexts.iter().map(|context| {
            tokio::time::timeout(
                TELLS_WITHIN,
                run_script(&self.bidi, context, script.clone(), false),
            )
        });
        let mut told = Told {
            origin: "null".into(),
            held: Vec::new(),
            all: true,
        };
        for (context, read) in contexts.iter().zip(join_all(read).await) {
            let document = match read {
                Ok(Ok(document)) => from_page_json::<Document>(&document).ok(),
                // A frame that went, or a page of Firefox's own, holds nothing.
                Ok(Err(EngineError::Engine(e))) if !e.starts_with(SCRIPT_FAILED) => continue,
                _ => None,
            };
            let Some(document) = document else {
                told.all = false;
                continue;
            };
            // Another document can be there by now. A page can also give itself
            // another address, of the same site.
            let same = || origin_of(&document.url) == origin_of(&asker.url);
            if *context == asker.context && same() {
                told.origin = document.origin;
            }
            told.held.extend(document.held);
        }
        // Taken last: a report of an edit comes before the answers. What they
        // name stays known after its field is empty.
        if let Some(page) = lock(&self.tabs).0.get_mut(&asker.top) {
            page.passwords.seen(told.held.clone());
            // It forgets the oldest of many.
            told.held.extend(page.passwords.values());
        }
        told
    }

    async fn on_input(&self, context: &str, input: &str, function: &str) -> Result<Value> {
        let call = json!({
            "functionDeclaration": function,
            "arguments": [{ "sharedId": input }],
            "target": { "context": context, "sandbox": SANDBOX },
            "awaitPromise": false,
        });
        self.bidi.call("script.callFunction", call, CALL).await
    }

    async fn choose(&self, context: &str, input: &str, paths: Vec<String>) -> Result<()> {
        self.on_input(context, input, EMPTY).await?;
        let files = json!({
            "context": context,
            "element": { "sharedId": input },
            "files": paths,
        });
        let chosen = self.bidi.call("input.setFiles", files, CALL).await;
        if chosen.is_err() {
            let _ = self.on_input(context, input, PUT_BACK).await;
        }
        chosen.map(drop)
    }
}

struct Told {
    /// The origin of the document that asks, `null` when it did not say: a frame
    /// in a sandbox has an address of an origin that is not its own.
    origin: String,
    /// What the tab's password fields hold and held, as far as it is known.
    held: Vec<String>,
    /// Every document said what its fields hold now.
    all: bool,
}

fn origin_of(url: &str) -> String {
    let url = url::Url::parse(url);
    url.map_or_else(
        |_| "null".to_owned(),
        |url| url.origin().ascii_serialization(),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Running,
    Complete,
    Failed,
}

#[derive(Clone)]
pub(crate) struct Running {
    id: String,
    /// Its file in the staging directory while it runs. A complete one has the
    /// id as its name.
    name: String,
    /// When it began, in milliseconds since 1970.
    began: u64,
    progress: watch::Sender<Progress>,
}

impl Running {
    fn runs(&self) -> bool {
        *self.progress.borrow() == Progress::Running
    }
}

enum Done {
    Download(String),
    Picker((String, String)),
}

struct Actor {
    ask: Ask,
    /// By id, until each has ended and its file is gone from here.
    downloads: HashMap<String, Running>,
    /// The open pickers: context and input. The first of each is the tab's
    /// context; dropping the second ends it.
    pickers: HashMap<(String, String), (String, oneshot::Sender<()>)>,
    work: JoinSet<Done>,
}

impl Actor {
    async fn run(
        mut self,
        mut events: mpsc::UnboundedReceiver<FileEvent>,
        mut ending: oneshot::Receiver<()>,
    ) {
        let mut attached = self.ask.apps.attached();
        attached.mark_changed();
        // Whether Firefox ends each download on its own.
        let mut denies = true;
        // Tells it whether to, while it does not know yet.
        let mut telling = None;
        loop {
            tokio::select! {
                biased;
                _ = &mut ending => break,
                changed = attached.changed() => {
                    let state = *attached.borrow_and_update();
                    if changed.is_err() || state == AppState::Closed {
                        break;
                    }
                    denies = false;
                    let tells = self.ask.source.clone().allow(state == AppState::Attached);
                    telling = Some(Box::pin(tells));
                }
                allowed = async { telling.as_mut().expect("it tells").await },
                    if telling.is_some() =>
                {
                    telling = None;
                    // These may have begun before.
                    for _ in 0..events.len() {
                        let Ok(event) = events.try_recv() else { break };
                        self.event(event, false);
                    }
                    denies = !allowed;
                }
                Some(done) = self.work.join_next(), if !self.work.is_empty() => match done {
                    Ok(Done::Download(id)) => drop(self.downloads.remove(&id)),
                    Ok(Done::Picker(key)) => drop(self.pickers.remove(&key)),
                    Err(_) => break,
                },
                event = events.recv() => match event {
                    Some(event) => self.event(event, denies),
                    None => break,
                },
            }
        }
        self.ask.open.store(false, Ordering::Release);
        self.ask.apps.cancel(None);
        self.work.shutdown().await;
        let source = &self.ask.source;
        let downloads = std::mem::take(&mut self.downloads).into_values();
        join_all(downloads.map(|download| source.downloads.stop(&source.bidi, download))).await;
    }

    fn event(&mut self, event: FileEvent, denies: bool) {
        match event {
            FileEvent::Begins {
                download,
                url,
                user_context,
                asker,
            } => {
                let source = &self.ask.source;
                let of = asker.and_then(|asker| Some((source.tab(&asker.top)?, asker)));
                let elsewhere = user_context.is_some_and(|id| id != source.user_context);
                if of.is_some() || !elsewhere {
                    self.begins(download, url, of, denies);
                }
            }
            FileEvent::Ends { id, complete } => {
                let Some(download) = self.downloads.get(&id) else {
                    return;
                };
                let kept = complete && self.ask.source.downloads.keep(download).is_ok();
                download.progress.send_replace(match kept {
                    true => Progress::Complete,
                    false => Progress::Failed,
                });
            }
            FileEvent::Picker {
                input,
                multiple,
                folders,
                asker,
            } => {
                let key = (asker.context.clone(), input);
                if self.pickers.contains_key(&key) {
                    return;
                }
                let Some(tab) = self.ask.source.tab(&asker.top) else {
                    return;
                };
                let (alive, gone) = oneshot::channel();
                self.pickers.insert(key.clone(), (asker.top.clone(), alive));
                let (ask, moment) = (self.ask.clone(), self.ask.apps.moment(&tab));
                self.work.spawn(async move {
                    let of = (&tab, &asker, key.1.as_str());
                    ask.files(of, moment, multiple, folders, gone).await;
                    Done::Picker(key)
                });
            }
            FileEvent::Left { context } => {
                self.pickers
                    .retain(|(in_frame, _), (top, _)| *in_frame != context && *top != context);
                if let Some(tab) = self.ask.source.tab(&context) {
                    self.ask.apps.cancel(Some(&tab));
                }
            }
        }
    }

    /// `of` is the page that began it, unless that is gone. `denies` says that
    /// Firefox ends it.
    fn begins(
        &mut self,
        download: Running,
        url: String,
        mut of: Option<(TabId, Asker)>,
        denies: bool,
    ) {
        let ask = self.ask.clone();
        if (denies || *ask.apps.attached().borrow() != AppState::Attached)
            && let Some((tab, _)) = of.take()
        {
            ask.report(&tab, FileActivity::Download, FileOutcome::NoApp, None);
        }
        if denies {
            return;
        }
        let of = of.map(|of| (ask.apps.moment(&of.0), of));
        self.downloads.insert(download.id.clone(), download.clone());
        self.work.spawn(async move {
            let wanted = match &of {
                Some((moment, of)) => ask.download(of, *moment, url, &download).await,
                None => false,
            };
            if !wanted {
                let source = &ask.source;
                source.downloads.end(&source.bidi, &download).await;
            }
            Done::Download(download.id)
        });
    }
}

/// Puts one question to the app and carries out the answer.
#[derive(Clone)]
struct Ask {
    source: Source,
    apps: Arc<dyn AppRequests>,
    open: Arc<AtomicBool>,
}

impl Ask {
    fn report(
        &self,
        tab: &TabId,
        activity: FileActivity,
        outcome: FileOutcome,
        asked: Option<&AppDecision>,
    ) {
        let request = asked.map(AppDecision::request);
        self.apps.report(tab, activity, outcome, request);
    }

    /// Asks about a download of the tab's page, and brings its file to its place.
    /// Whether an app wanted it.
    async fn download(
        &self,
        (tab, asker): &(TabId, Asker),
        moment: Moment,
        mut url: String,
        download: &Running,
    ) -> bool {
        let Told { origin, held, all } = self.source.told(asker).await;
        // It broke off, or Firefox still refused it: the app attached just now.
        let failed = *download.progress.borrow() == Progress::Failed;
        if failed || !self.source.shows(asker) {
            let outcome = match failed {
                true => FileOutcome::Failed,
                false => FileOutcome::Refused,
            };
            self.report(tab, FileActivity::Download, outcome, None);
            return false;
        }
        let mut filename = download.name.clone();
        // Either text can hold a password that a busy page did not name.
        if !all {
            url = origin_of(&url);
            "download".clone_into(&mut filename);
        }
        let want = AppWant::Download { url, filename };
        let asked = self.apps.request_since(moment, tab, origin, want, &held);
        let Some(mut asked) = asked else {
            return false;
        };
        let Some(outcome) = self.outcome(&mut asked, download).await else {
            return false;
        };
        self.source.downloads.staging.discard(&download.id);
        self.report(tab, FileActivity::Download, outcome, Some(&asked));
        true
    }

    /// `None` for a download that nobody wants, of which the workspace knows.
    async fn outcome(&self, asked: &mut AppDecision, download: &Running) -> Option<FileOutcome> {
        let mut progress = download.progress.subscribe();
        let answer = tokio::select! {
            biased;
            answer = asked.wait() => Some(answer),
            _ = progress.wait_for(|progress| *progress == Progress::Failed) => None,
        };
        let Some(answer) = answer else {
            // A yes may have come just before, and waits for the end.
            let failed =
                asked.withdraw() || matches!(asked.wait().await, Some(AppAnswer::Save { .. }));
            return failed.then_some(FileOutcome::Failed);
        };
        let Some(AppAnswer::Save { path, replace }) = answer else {
            return None;
        };
        let complete = progress
            .wait_for(|progress| *progress != Progress::Running)
            .await
            .is_ok_and(|progress| *progress == Progress::Complete);
        let (downloads, open) = (self.source.downloads.clone(), self.open.clone());
        let id = download.id.clone();
        let saved = complete
            && tokio::task::spawn_blocking(move || {
                let Downloads { staging, saves, .. } = &*downloads;
                downloads::save(staging, &id, Path::new(&path.0), replace, &open, saves)
            })
            .await
            .is_ok_and(|saved| saved.is_ok());
        Some(match saved {
            true => FileOutcome::Finished,
            false => FileOutcome::Failed,
        })
    }

    /// Asks for the files of an input, until its document goes.
    async fn files(
        &self,
        (tab, asker, input): (&TabId, &Asker, &str),
        moment: Moment,
        multiple: bool,
        folders: bool,
        gone: oneshot::Receiver<()>,
    ) {
        let mut told = folders;
        let refuse = |asked: Option<&AppDecision>| {
            self.report(tab, FileActivity::FilePicker, FileOutcome::Refused, asked);
        };
        let work = async {
            let mut asked = None;
            if folders {
                refuse(None);
            } else {
                let Told { origin, held, .. } = self.source.told(asker).await;
                let want = AppWant::Files { multiple };
                told = true;
                asked = (self.apps).request_since(moment, tab, origin, want, &held);
            }
            let answer = match &mut asked {
                Some(asked) => asked.wait().await,
                None => None,
            };
            if let Some(AppAnswer::Files { paths }) = answer {
                let paths = paths.into_iter().map(|path| path.0).collect();
                let chosen = self.source.choose(&asker.context, input, paths);
                if chosen.await.is_ok() {
                    return;
                }
                refuse(asked.as_ref());
            }
            let _ = self.source.on_input(&asker.context, input, CANCEL).await;
        };
        let went = tokio::select! {
            biased;
            _ = gone => true,
            () = work => false,
        };
        if went && !told {
            refuse(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_belongs_to_the_document_that_asked_for_it() {
        let mut loads = Loads::default();
        let mut note = |method: &str, request: &str, navigation: &str, url: &str| {
            let request = json!({ "request": request, "url": url });
            let p = json!({ "context": "c", "navigation": navigation, "request": request });
            loads.note(method, &p);
            let left = |url: &str| loads.left("c", url);
            (left("https://a.test/late"), left("https://a.test/now"))
        };
        let (sent, answered) = ("network.beforeRequestSent", "network.responseStarted");
        let committed = "browsingContext.navigationCommitted";
        note(sent, "1", "first", "https://a.test/go");
        note(sent, "2", "page", "https://a.test/");
        note(answered, "2", "page", "https://a.test/");
        note(committed, "", "page", "");
        // Redirected, under the same id.
        note(sent, "1", "first", "https://a.test/late");
        let first = note(answered, "1", "first", "https://a.test/late#part");
        assert_eq!(first, (true, false));
        note(sent, "3", "second", "https://a.test/now");
        let second = note(answered, "3", "second", "https://a.test/now");
        assert_eq!(second, (true, false));
        // Asked for once more, by the page that is there.
        note(sent, "4", "third", "https://a.test/late");
        let third = note(answered, "4", "third", "https://a.test/late");
        assert_eq!(third, (false, false));
        assert!(!loads.left("another", "https://a.test/late"));
    }
}
