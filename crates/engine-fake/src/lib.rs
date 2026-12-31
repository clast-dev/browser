//! An in-memory engine for tests: tabs are entries in a map and every
//! snapshot shows the same canned page. The selector `button` locates its
//! visible button, and a pick ends at once on that button
//! unless the tab's URL contains `pending`, which keeps it running until a
//! cancel or a new document. It exercises SDK → socket → service →
//! engine without a browser.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use clast_browser_engine::{
    AnchorMatch, AppAnswer, AppRequests, AppWant, Area, Bounds, Capability, Changes, Chord,
    CloseReason, Context, Cookie, CookieCopy, CookieKey, Described, Dialog, DialogKind, DriveInput,
    Driven, EVENT_BUFFER, Engine, EngineError, FileActivity, FileOutcome, FrameStream, HeldKey,
    LoadState, Located, LoginBinding, LoginField, OverlayItem, OverlayPlacement, PageSnapshot,
    PointFrame, Pointer, Popup, PopupOption, Press, ProcessStats, Result, Screenshot,
    SelectedOption, SignInState, StreamFrame, TabEvent, TabEventKind, TabId, TabInfo, TabLifecycle,
    TabLifecycleEvent, TabObserver, TabStats, UploadFile,
};

pub const FAKE_TITLE: &str = "Fake page";
/// Navigating or opening a tab here never finishes, so tests can hold one workspace busy and
/// check that others still make progress.
pub const FAKE_BLOCKING_URL: &str = "fake:block";
pub const FAKE_SNAPSHOT: &str = "- document \"Fake page\"\n  - button \"Fake button\" [ref=e1]\n";
const BUTTON_ANCHOR: &str = r#"{"root":null,"path":[["body",0],["button",0]],"tag":"button","text":"Fake button","context":null,"lookalikes":1}"#;
/// What a [`LoginEngine`] tab's snapshot shows: one password field, whose
/// value a snapshot reports as `[secret]`.
pub const FAKE_LOGIN_SNAPSHOT: &str =
    "- document \"Fake page\"\n  - textbox \"Password\" [ref=e1] value=\"[secret]\"\n";

#[derive(Default)]
pub struct FakeEngine;

/// What a [`LoggingEngine`]'s contexts did to held keys, in order: lines
/// such as `key_down t1 ShiftLeft` and `release_keys t1 KeyA ShiftLeft`
/// (the keys released, last pressed first).
pub type KeyLog = Arc<Mutex<Vec<String>>>;

/// A [`FakeEngine`] whose contexts log their key calls to `log`, for tests
/// that check what the engine saw and when.
pub struct LoggingEngine(pub KeyLog);

impl Engine for LoggingEngine {
    type Context = FakeContext;

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::History,
            Capability::Snapshot,
            Capability::SnapshotRoot,
            Capability::Locate,
            Capability::Events,
            Capability::Pick,
            Capability::Anchor,
            Capability::AnchorLookup,
            Capability::Overlay,
            Capability::Takeover,
            Capability::KeyHold,
            Capability::Press,
            Capability::SelectOption,
            Capability::Paste,
            Capability::Upload,
            Capability::Dialogs,
            Capability::Pointer,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext {
            log: Some(self.0.clone()),
            ..FakeContext::default()
        })
    }
}

/// Pauses an overlay set on `fake:slow-overlay` just before it draws.
#[derive(Clone, Default)]
pub struct OverlayGate {
    entered: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

impl OverlayGate {
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    pub fn resume(&self) {
        self.resume.notify_one();
    }
}

pub struct SlowOverlayEngine(pub KeyLog, pub OverlayGate);

impl Engine for SlowOverlayEngine {
    type Context = FakeContext;

    fn capabilities(&self) -> &'static [Capability] {
        LoggingEngine(self.0.clone()).capabilities()
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext {
            log: Some(self.0.clone()),
            overlay_gate: Some(self.1.clone()),
            ..FakeContext::default()
        })
    }
}

/// A [`LoggingEngine`] a person can watch and drive (#10): its screenshots
/// are [`FAKE_PNG`], and it logs drive input and frame streams.
pub struct DrivingEngine(pub KeyLog);

/// Every screenshot of a [`DrivingEngine`] tab.
pub const FAKE_PNG: &[u8] = b"\x89PNG fake";
/// Every frame of a [`DrivingEngine`] tab's frame stream.
pub const FAKE_JPEG: &[u8] = b"\xff\xd8 fake";
/// The viewport of a [`DrivingEngine`] tab, in CSS pixels.
pub const FAKE_VIEWPORT: [f64; 2] = [800.0, 600.0];

/// The menu `id` a press answers on a [`DrivingEngine`] tab whose URL
/// contains `select`: `One` chosen, `Two` in a group.
pub fn fake_select(id: u64) -> Popup {
    let option = |index: u32, label: &str, group: Option<&str>| PopupOption {
        index,
        label: label.into(),
        value: label.to_lowercase(),
        disabled: false,
        group: group.map(Into::into),
    };
    Popup::Select {
        id,
        bounds: Bounds {
            x: 10.0,
            y: 20.0,
            width: 200.0,
            height: 30.0,
        },
        options: vec![option(0, "One", None), option(1, "Two", Some("More"))],
        selected: Some(0),
    }
}

impl Engine for DrivingEngine {
    type Context = FakeContext;

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::History,
            Capability::Snapshot,
            Capability::SnapshotRoot,
            Capability::Locate,
            Capability::Events,
            Capability::Pick,
            Capability::PickExtend,
            Capability::Anchor,
            Capability::AnchorLookup,
            Capability::Takeover,
            Capability::KeyHold,
            Capability::Press,
            Capability::Paste,
            Capability::Pointer,
            Capability::Screenshot,
            Capability::Drive,
            Capability::DrivePress,
            Capability::Dialogs,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext {
            log: Some(self.0.clone()),
            shows: true,
            ..FakeContext::default()
        })
    }
}

impl Engine for FakeEngine {
    type Context = FakeContext;

    fn name(&self) -> &'static str {
        "fake"
    }

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::History,
            Capability::Snapshot,
            Capability::SnapshotRoot,
            Capability::Locate,
            Capability::Events,
            Capability::Downloads,
            Capability::FilePicker,
            Capability::Pick,
            Capability::Anchor,
            Capability::AnchorLookup,
            Capability::Overlay,
            Capability::Takeover,
            Capability::KeyHold,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext::default())
    }

    /// One browser process with fixed figures.
    async fn process_stats(&self) -> Result<Vec<ProcessStats>> {
        Ok(vec![ProcessStats {
            pid: 1,
            kind: "browser".into(),
            cpu_percent: Some(2.5),
            memory_bytes: Some(FAKE_TAB_HEAP),
        }])
    }
}

/// The heap every fake tab reports ([`Context::tab_stats`]).
pub const FAKE_TAB_HEAP: u64 = 1 << 20;

/// A [`FakeEngine`] whose contexts copy cookies ([`Context::copy_cookies`])
/// into jars a test reads and steers through the [`FakeJars`].
pub struct CookieEngine(pub FakeJars);

impl Engine for CookieEngine {
    type Context = FakeContext;

    fn name(&self) -> &'static str {
        "fake"
    }

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::Snapshot,
            Capability::Events,
            Capability::SiteCookies,
            Capability::TestSignIn,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        self.0.0.creating.pass().await;
        let jar = Arc::default();
        lock(&self.0.0.contexts).push(Arc::clone(&jar));
        Ok(FakeContext {
            jar: Some((jar, self.0.clone())),
            ..FakeContext::default()
        })
    }
}

/// A [`FakeEngine`] whose contexts fill saved logins ([`Context::bind_login`],
/// [`Context::fill_login`]) from the logins a test saves in its
/// [`FakeLogins`]. Every tab shows one password field, ref `e1` renumbered
/// per document like the button's.
pub struct LoginEngine(pub FakeLogins);

impl Engine for LoginEngine {
    type Context = FakeContext;

    fn name(&self) -> &'static str {
        "fake"
    }

    fn capabilities(&self) -> &'static [Capability] {
        &[
            Capability::Open,
            Capability::Navigate,
            Capability::Snapshot,
            Capability::Events,
            Capability::FillLogin,
            Capability::Takeover,
        ]
    }

    async fn create_context(&self) -> Result<FakeContext> {
        Ok(FakeContext {
            logins: Some(self.0.clone()),
            ..FakeContext::default()
        })
    }
}

/// The saved logins of a [`LoginEngine`], what its page's field received,
/// and the page's state a test changes between a bind and a fill.
#[derive(Clone, Default)]
pub struct FakeLogins(Arc<Mutex<Logins>>);

#[derive(Default)]
struct Logins {
    saved: Vec<SavedLogin>,
    /// The field is not a password field.
    plain: bool,
    /// The field is a username field.
    username: bool,
    /// Bumped when the page replaces the field without navigating.
    field: u64,
    next_binding: u64,
    bound: Vec<(String, Bound)>,
    /// The `(username, password)` pairs the field received.
    filled: Vec<(String, String)>,
    /// The usernames the field received while it was a username field.
    filled_usernames: Vec<String>,
}

struct SavedLogin {
    origin: String,
    site: String,
    username: String,
    password: String,
}

struct Bound {
    tab: String,
    origin: String,
    revision: u64,
    field: u64,
    kind: LoginField,
}

impl FakeLogins {
    /// Saves a login for `origin` (`https://example.test`), whose
    /// registrable domain is `site`.
    pub fn save(&self, origin: &str, site: &str, username: &str, password: &str) {
        lock(&self.0).saved.push(SavedLogin {
            origin: origin.to_owned(),
            site: site.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
        });
    }

    /// Deletes the saved login `username` of `origin`.
    pub fn remove(&self, origin: &str, username: &str) {
        lock(&self.0)
            .saved
            .retain(|l| l.origin != origin || l.username != username);
    }

    /// Whether the page's field is a password field (it is until a test
    /// says otherwise).
    pub fn set_password_field(&self, password: bool) {
        lock(&self.0).plain = !password;
    }

    /// Whether the page's field is a username field, as on the first step of
    /// an identifier-first sign-in (it is a password field until a test says
    /// otherwise).
    pub fn set_username_field(&self, username: bool) {
        lock(&self.0).username = username;
    }

    /// The usernames a username field received, in order.
    pub fn filled_usernames(&self) -> Vec<String> {
        lock(&self.0).filled_usernames.clone()
    }

    /// The page replaces its field without navigating.
    pub fn replace_field(&self) {
        lock(&self.0).field += 1;
    }

    /// The `(username, password)` pairs the page's field received, in order.
    pub fn filled(&self) -> Vec<(String, String)> {
        lock(&self.0).filled.clone()
    }
}

/// `https://example.test:8080` of `https://example.test:8080/a?b#c`.
fn origin_of(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    format!("{scheme}://{host}")
}

/// The cookies of a [`CookieEngine`]'s contexts, and how its writes behave.
#[derive(Clone, Default)]
pub struct FakeJars(Arc<Jars>);

#[derive(Default)]
struct Jars {
    /// Each context's cookies, in the order the contexts were made.
    contexts: Mutex<Vec<Arc<Mutex<Vec<Cookie>>>>>,
    /// Names a write leaves out, as a browser refusing them would.
    refused: Mutex<Vec<String>>,
    creating: Pause,
    written: Pause,
}

/// A point a [`CookieEngine`] call passes only while no test holds it.
#[derive(Default)]
pub struct Pause {
    gate: Arc<tokio::sync::Mutex<()>>,
    reached: tokio::sync::Notify,
}

impl Pause {
    /// Holds every call that reaches the point from now on until the guard
    /// drops.
    pub async fn hold(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate.clone().lock_owned().await
    }

    /// Returns once a call has reached the point since the last return.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    async fn pass(&self) {
        self.reached.notify_one();
        drop(self.gate.lock().await);
    }
}

impl FakeJars {
    /// Where making a context starts.
    pub fn creating(&self) -> &Pause {
        &self.0.creating
    }

    /// Where a copy has written its cookies and not yet read them back.
    pub fn written(&self) -> &Pause {
        &self.0.written
    }

    /// The cookies of the `n`th context made, oldest first.
    pub fn cookies(&self, n: usize) -> Vec<Cookie> {
        lock(&lock(&self.0.contexts)[n]).clone()
    }

    /// Later writes leave out every cookie named `name`.
    pub fn refuse(&self, name: &str) {
        lock(&self.0.refused).push(name.to_owned());
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One context: its own tabs in opening order behind its own lock. Opening,
/// navigating and closing a tab send the events a real page would.
pub struct FakeContext {
    tabs: Mutex<(u64, Vec<(String, Page)>)>,
    events: broadcast::Sender<TabEvent>,
    apps: std::sync::OnceLock<Arc<dyn AppRequests>>,
    lifecycle: TabLifecycle,
    log: Option<KeyLog>,
    overlay_gate: Option<OverlayGate>,
    /// A [`DrivingEngine`]'s: it takes screenshots and streams frames.
    shows: bool,
    /// A [`DrivingEngine`]'s [`Context::changes`]: a navigation raises it.
    painted: tokio::sync::watch::Sender<u64>,
    /// How many cleanups were refused ([`FakeContext::drive`]).
    refused: std::sync::atomic::AtomicU8,
    /// The id of the last popup a press answered.
    popups: std::sync::atomic::AtomicU64,
    /// A [`CookieEngine`]'s: its cookies, and its engine's jars.
    jar: Option<(Arc<Mutex<Vec<Cookie>>>, FakeJars)>,
    /// A [`LoginEngine`]'s saved logins.
    logins: Option<FakeLogins>,
}

impl Default for FakeContext {
    fn default() -> Self {
        Self {
            tabs: Mutex::default(),
            events: broadcast::channel(EVENT_BUFFER).0,
            apps: Default::default(),
            lifecycle: TabLifecycle::default(),
            log: None,
            overlay_gate: None,
            shows: false,
            painted: Default::default(),
            refused: Default::default(),
            popups: Default::default(),
            jar: None,
            logins: None,
        }
    }
}

struct Page {
    // Each entry names the document it was added to, so adjacent fragment
    // entries share a document when traversed.
    history: Vec<(String, u64)>,
    index: usize,
    revision: u64,
    next_ref: u64,
    current_ref: Option<u64>,
    picked_ref: Option<String>,
    picking: bool,
    /// Key codes held down, in press order.
    held: Vec<String>,
    /// The open dialog; a new document ends it.
    dialog: Option<Dialog>,
    dialog_id: u64,
    /// Where the pointer is while its button is down.
    button: Option<[f64; 2]>,
    overlays: BTreeSet<String>,
}

impl Page {
    fn info(&self) -> TabInfo {
        TabInfo {
            url: self.history[self.index].0.clone(),
            title: FAKE_TITLE.into(),
            revision: self.revision,
            can_go_back: self.index > 0,
            can_go_forward: self.index + 1 < self.history.len(),
            opener: None,
        }
    }

    fn commit(&mut self) {
        self.revision += 1;
        self.current_ref = None;
        self.picked_ref = None;
        self.dialog = None;
        self.overlays.clear();
    }

    /// A new document ends the pick; whether there was one.
    fn end_pick(&mut self) -> bool {
        std::mem::take(&mut self.picking)
    }

    /// Moves through history; returns the URL now shown and whether it is
    /// another document.
    fn traverse(&mut self, delta: isize) -> Result<(String, bool)> {
        let index = self
            .index
            .checked_add_signed(delta)
            .filter(|i| *i < self.history.len())
            .ok_or_else(|| EngineError::NavigationFailed("no history entry".into()))?;
        let new_document = self.history[self.index].1 != self.history[index].1;
        if new_document {
            self.commit();
        }
        self.index = index;
        Ok((self.history[index].0.clone(), new_document))
    }

    fn button_ref(&mut self) -> String {
        let n = self.current_ref.get_or_insert_with(|| {
            self.next_ref += 1;
            self.next_ref
        });
        format!("e{n}")
    }
}

impl FakeContext {
    /// A tab whose URL contains `slowstart` holds its page loads, stops and
    /// close for a second before they start, so tests can take it meanwhile.
    async fn starting(&self, tab: &TabId) -> Result<()> {
        if self.with_page(tab, |page| page.history[page.index].0.contains("slowstart"))? {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        clast_browser_engine::may_start()
    }

    fn remove_tab(&self, tab: &TabId, reason: CloseReason) -> Result<()> {
        self.with_tab(tab, |tabs, i| {
            tabs.remove(i);
            self.lifecycle.emit(tab, TabLifecycleEvent::Closed(reason));
        })?;
        self.emit(tab, TabEventKind::Closed);
        Ok(())
    }

    fn emit(&self, tab: &TabId, kind: TabEventKind) {
        if matches!(
            kind,
            TabEventKind::Closed | TabEventKind::NavigationCommitted { .. }
        ) && let Some(apps) = self.apps.get()
        {
            apps.cancel(Some(tab));
        }
        let tab = tab.clone();
        let _ = self.events.send(TabEvent { tab, kind });
    }

    /// What a page load sends: start, commit, title, load states.
    fn emit_load(&self, tab: &TabId, url: &str) {
        if self.with_page(tab, Page::end_pick).unwrap_or(false) {
            self.emit(tab, TabEventKind::PickCancelled);
        }
        let url = url.to_owned();
        self.emit(tab, TabEventKind::NavigationStarted { url: url.clone() });
        let committed = TabEventKind::NavigationCommitted {
            url: url.clone(),
            person: false,
        };
        self.emit(tab, committed);
        self.emit(tab, TabEventKind::Load(LoadState::Loading));
        let title = FAKE_TITLE.to_owned();
        self.emit(tab, TabEventKind::TitleChanged { url, title });
        self.emit(tab, TabEventKind::Load(LoadState::Interactive));
        self.emit(tab, TabEventKind::Load(LoadState::Complete));
    }

    /// A load of a new document, or a move within the shown one.
    fn emit_move(&self, tab: &TabId, (url, new_document): (String, bool)) {
        if new_document {
            self.emit_load(tab, &url);
        } else {
            self.emit(tab, TabEventKind::UrlChanged { url });
        }
    }

    /// Logs `answer_dialog t1 accept|dismiss [text]`.
    fn answer_fake_dialog(
        &self,
        tab: &TabId,
        expected: Option<u64>,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        if self.log.is_none() {
            return Err(EngineError::Unsupported(Capability::Dialogs));
        }
        let open = self.with_page(tab, |page| {
            expected.is_none_or(|id| id == page.dialog_id) && page.dialog.take().is_some()
        })?;
        if !open {
            return Err(EngineError::NoDialog(tab.0.clone()));
        }
        let verdict = if accept { "accept" } else { "dismiss" };
        let text = text.map(|t| format!(" {t}")).unwrap_or_default();
        self.log(format!("answer_dialog {} {verdict}{text}", tab.0));
        self.emit(tab, TabEventKind::DialogClosed);
        Ok(())
    }

    fn log(&self, line: String) {
        if let Some(log) = &self.log {
            log.lock().unwrap_or_else(|e| e.into_inner()).push(line);
        }
    }

    fn logged(&self, line: &str) -> bool {
        let log = self.log.as_ref();
        log.is_some_and(|log| lock(log).iter().any(|l| l == line))
    }

    fn with_tab<T>(
        &self,
        tab: &TabId,
        f: impl FnOnce(&mut Vec<(String, Page)>, usize) -> T,
    ) -> Result<T> {
        let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let i = tabs
            .1
            .iter()
            .position(|(id, _)| *id == tab.0)
            .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))?;
        Ok(f(&mut tabs.1, i))
    }

    fn with_page<T>(&self, tab: &TabId, f: impl FnOnce(&mut Page) -> T) -> Result<T> {
        self.with_tab(tab, |tabs, i| f(&mut tabs[i].1))
    }

    pub fn overlay_layers(&self, tab: &TabId) -> Result<Vec<String>> {
        self.with_page(tab, |page| page.overlays.iter().cloned().collect())
    }

    /// Only a driving context: logs `drive_click t1 x,y count`,
    /// `drive_wheel t1 x,y dx,dy`, `drive_text t1 <text>` or
    /// `drive_key t1 <code>`, `drive_compose t1 <text>` (and
    /// `<start>..<end>` with a selection), `drive_paste t1
    /// <text>` or `drive_copy t1 <cut>`; `drive_scale t1 <scale>`,
    /// `drive_down t1 x,y count`,
    /// `drive_move t1 x,y <pressed>` and `drive_up t1 x,y count`. A copy
    /// copies `fake selection`; a hover's cursor is `pointer`. A tab whose
    /// URL contains `refuse-once` refuses the first cleanup `up` (count 0),
    /// `scale` 1 or empty composition it gets, and one with `refuse-twice` the first two. A page
    /// whose URL contains `closes-itself` closes
    /// once it has the press. With `popups`, a press on a tab whose URL
    /// contains `select` answers [`fake_select`] with the next id;
    /// `drive_choose t1 <popup> <index>` and `drive_color t1 <popup>
    /// <value>` log a pick, and a choose of index 2 or beyond is not
    /// interactable. A composition in a tab whose URL contains `answers-late`
    /// times out and still shows. Input to a tab whose URL contains `hangs` waits until a
    /// test adds the line `awake` to the log.
    async fn drive_fake(&self, tab: &TabId, input: &DriveInput, popups: bool) -> Result<Driven> {
        if !self.shows {
            return Err(EngineError::Unsupported(Capability::Drive));
        }
        while self.with_page(tab, |page| page.history[page.index].0.contains("hangs"))?
            && !self.logged("awake")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (refusals, select, closes, late) = self.with_page(tab, |page| {
            let url = &page.history[page.index].0;
            let has = |marker| url.contains(marker);
            let refusals = match () {
                () if has("refuse-once") => 1,
                () if has("refuse-twice") => 2,
                () => 0,
            };
            (
                refusals,
                has("select"),
                has("closes-itself"),
                has("answers-late"),
            )
        })?;
        // Such a tab refuses the first cleanup it is sent, as a page behind a
        // dialog does.
        if (matches!(input, DriveInput::Up { count: 0, .. })
            || matches!(input, DriveInput::Compose { text, .. } if text.is_empty())
            || matches!(input, DriveInput::Scale(scale) if *scale == 1.0))
            && self.refused.load(std::sync::atomic::Ordering::Relaxed) < refusals
        {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(EngineError::Engine("cleanup refused".into()));
        }
        // That tab's cleanup release takes its time, so a test can tell
        // whether other input waits for it.
        if refusals > 0 && matches!(input, DriveInput::Up { count: 0, .. }) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if let DriveInput::Choose {
            index: index @ 2.., ..
        } = input
        {
            return Err(EngineError::NotInteractable(
                format!("option {index}"),
                "no such option".into(),
            ));
        }
        let mut driven = Driven::Done;
        let line = match input {
            DriveInput::Click { at, count, .. } => {
                format!("drive_click {} {},{} {count}", tab.0, at[0], at[1])
            }
            DriveInput::RightClick { at } => {
                format!("drive_right_click {} {},{}", tab.0, at[0], at[1])
            }
            DriveInput::Wheel(at, delta) => format!(
                "drive_wheel {} {},{} {},{}",
                tab.0, at[0], at[1], delta[0], delta[1]
            ),
            DriveInput::Down { at, count } => {
                if popups && select {
                    let id = self
                        .popups
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    driven = Driven::Popup(fake_select(id + 1));
                }
                format!("drive_down {} {},{} {count}", tab.0, at[0], at[1])
            }
            DriveInput::Move { at, pressed } => {
                if !pressed {
                    driven = Driven::Text("pointer".to_owned());
                }
                format!("drive_move {} {},{} {pressed}", tab.0, at[0], at[1])
            }
            DriveInput::Up { at, count } => {
                format!("drive_up {} {},{} {count}", tab.0, at[0], at[1])
            }
            DriveInput::Scale(scale) => format!("drive_scale {} {scale}", tab.0),
            DriveInput::Text(text) => format!("drive_text {} {text}", tab.0),
            DriveInput::Key(chord) => format!("drive_key {} {}", tab.0, chord.key.code),
            DriveInput::Compose {
                text,
                selection: None,
            } => format!("drive_compose {} {text}", tab.0),
            DriveInput::Compose {
                text,
                selection: Some([start, end]),
            } => format!("drive_compose {} {text} {start}..{end}", tab.0),
            DriveInput::Paste(text) => format!("drive_paste {} {text}", tab.0),
            DriveInput::Copy { cut } => {
                driven = Driven::Text("fake selection".to_owned());
                format!("drive_copy {} {cut}", tab.0)
            }
            DriveInput::Choose { popup, index } => {
                format!("drive_choose {} {popup} {index}", tab.0)
            }
            DriveInput::Color { popup, value } => {
                format!("drive_color {} {popup} {value}", tab.0)
            }
            DriveInput::Back => format!("drive_back {}", tab.0),
            DriveInput::Forward => format!("drive_forward {}", tab.0),
            DriveInput::Navigate(url) => format!("drive_navigate {} {url}", tab.0),
            DriveInput::Reload => format!("drive_reload {}", tab.0),
            DriveInput::Stop => format!("drive_stop {}", tab.0),
        };
        self.log(line);
        if late && matches!(input, DriveInput::Compose { text, .. } if !text.is_empty()) {
            return Err(EngineError::Timeout("no answer".into()));
        }
        if closes && matches!(input, DriveInput::Down { .. }) {
            self.remove_tab(tab, CloseReason::Page)?;
        }
        Ok(driven)
    }
}

impl Context for FakeContext {
    fn set_app_requests(&self, requests: Arc<dyn AppRequests>) {
        let _ = self.apps.set(requests);
    }

    fn observe_tabs(&self, observer: TabObserver) {
        self.lifecycle.observe(observer);
    }

    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        let id = {
            let mut tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            tabs.0 += 1;
            let id = TabId(format!("t{}", tabs.0));
            tabs.1.push((
                id.0.clone(),
                Page {
                    history: vec![(url.unwrap_or("about:blank").to_owned(), 1)],
                    index: 0,
                    revision: 1,
                    next_ref: 0,
                    current_ref: None,
                    picked_ref: None,
                    picking: false,
                    held: Vec::new(),
                    dialog: None,
                    dialog_id: 0,
                    button: None,
                    overlays: BTreeSet::new(),
                },
            ));
            self.lifecycle.emit(&id, TabLifecycleEvent::Opened);
            id
        };
        self.emit(&id, TabEventKind::Opened);
        if url == Some(FAKE_BLOCKING_URL) {
            std::future::pending::<()>().await;
        }
        if let Some(url) = url {
            self.emit_load(&id, url);
        }
        Ok(id)
    }

    fn events(&self) -> Result<broadcast::Receiver<TabEvent>> {
        Ok(self.events.subscribe())
    }

    /// A [`CookieEngine`]'s context writes every cookie whose name its
    /// jars do not refuse, then waits at [`FakeJars::written`] before it
    /// reads them back.
    async fn copy_cookies(&self, cookies: &[Cookie]) -> Result<CookieCopy> {
        let Some((jar, jars)) = &self.jar else {
            return Err(EngineError::Unsupported(Capability::SiteCookies));
        };
        let refused = lock(&jars.0.refused).clone();
        for cookie in cookies.iter().filter(|c| !refused.contains(&c.name)) {
            let mut held = lock(jar);
            held.retain(|c| c.key() != cookie.key());
            held.push(cookie.clone());
        }
        jars.0.written.pass().await;
        let held = lock(jar);
        let mut copy = CookieCopy::default();
        for cookie in cookies {
            if held.iter().any(|c| c == cookie) {
                copy.copied.push(cookie.key());
            } else {
                copy.refused.push(cookie.name.clone());
            }
        }
        Ok(copy)
    }

    async fn delete_cookies(&self, keys: &[CookieKey]) -> Result<()> {
        let Some((jar, _)) = &self.jar else {
            return Err(EngineError::Unsupported(Capability::SiteCookies));
        };
        lock(jar).retain(|c| !keys.contains(&c.key()));
        Ok(())
    }

    /// One cookie, `sid`, on every origin.
    async fn save_sign_in(&self, origins: &[String]) -> Result<SignInState> {
        let sid = Cookie {
            name: "sid".into(),
            value: "fixture".into(),
            domain: "a.test".into(),
            path: "/".into(),
            expires: None,
            secure: false,
            http_only: true,
            same_site: None,
        };
        Ok(SignInState {
            cookies: vec![sid],
            local_storage: origins.iter().map(|o| (o.clone(), Vec::new())).collect(),
        })
    }

    /// Fails partway, undoing nothing, when the jars refuse a cookie.
    async fn restore_sign_in(
        &self,
        state: &SignInState,
    ) -> Result<std::result::Result<(), String>> {
        let copied = self.copy_cookies(&state.cookies).await?;
        match copied.refused.is_empty() {
            true => Ok(Ok(())),
            false => Err(EngineError::Engine("the undo failed".into())),
        }
    }

    /// A loaded tab whose URL contains `noheap` reports no heap, as when its
    /// read fails.
    async fn tab_stats(&self) -> Result<Vec<(TabId, TabStats)>> {
        let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let stats = |p: &Page| {
            let read = !p.history[p.index].0.contains("noheap");
            TabStats {
                loaded: true,
                js_heap_used_bytes: read.then_some(FAKE_TAB_HEAP),
                js_heap_total_bytes: read.then_some(2 * FAKE_TAB_HEAP),
            }
        };
        Ok(tabs
            .1
            .iter()
            .map(|(id, p)| (TabId(id.clone()), stats(p)))
            .collect())
    }

    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        // A tab whose URL contains `slowlist` stalls the listing until it
        // navigates away, so tests can hold a takeover midway.
        while self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .iter()
            .any(|(_, p)| p.history[p.index].0.contains("slowlist"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        Ok(tabs
            .1
            .iter()
            .map(|(id, page)| (TabId(id.clone()), page.info()))
            .collect())
    }

    /// Every tab counts as idle: answers all of them, so tests see which
    /// workspaces the service asks to freeze. One whose URL contains
    /// `stuckfreeze` never answers.
    async fn freeze_idle(&self, _idle: std::time::Duration) -> Result<Vec<TabId>> {
        let stuck = |page: &Page| page.history[page.index].0.contains("stuckfreeze");
        if (self.tabs.lock().unwrap_or_else(|e| e.into_inner()).1.iter()).any(|(_, p)| stuck(p)) {
            std::future::pending::<()>().await;
        }
        let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        Ok(tabs.1.iter().map(|(id, _)| TabId(id.clone())).collect())
    }

    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        self.starting(tab).await?;
        self.remove_tab(tab, CloseReason::Client)
    }

    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        self.with_page(tab, |page| page.info())
    }

    async fn typed_passwords(&self, tab: &TabId) -> Result<Vec<String>> {
        self.with_page(tab, |_| Vec::new())
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        self.starting(tab).await?;
        if url == FAKE_BLOCKING_URL {
            self.with_page(tab, |_| ())?;
            std::future::pending::<()>().await;
        }
        self.painted.send_modify(|changes| *changes += 1);
        let new_document = self.with_page(tab, |page| {
            let (current, document) = &page.history[page.index];
            // As in Chromium: a URL with a fragment on the same document
            // stays in it, even the very same URL.
            let same = url.contains('#') && url.split('#').next() == current.split('#').next();
            let document = if same {
                *document
            } else {
                page.commit();
                page.revision
            };
            page.history.truncate(page.index + 1);
            page.history.push((url.to_owned(), document));
            page.index += 1;
            !same
        })?;
        self.emit_move(tab, (url.to_owned(), new_document));
        if let Some(apps) = self.apps.get() {
            let origin = "http://fixture.test".to_owned();
            match url {
                "http://fixture.test/file-picker" => {
                    if let Some(mut answer) =
                        apps.request(tab, origin, AppWant::Files { multiple: false }, &[])
                    {
                        tokio::spawn(async move {
                            let _ = answer.wait().await;
                        });
                    }
                }
                "http://fixture.test/download" | "http://fixture.test/slow-download" => {
                    let takes = std::time::Duration::from_millis(match url.contains("slow") {
                        true => 500,
                        false => 0,
                    });
                    let want = AppWant::Download {
                        url: format!("{url}?token=example-secret"),
                        filename: "../\u{202e}example.txt".into(),
                    };
                    if let Some(mut answer) = apps.request(tab, origin, want, &[]) {
                        let (apps, tab) = (apps.clone(), tab.clone());
                        tokio::spawn(async move {
                            if matches!(answer.wait().await, Some(AppAnswer::Save { .. })) {
                                tokio::time::sleep(takes).await;
                                let (saved, request) = (FileOutcome::Finished, answer.request());
                                apps.report(&tab, FileActivity::Download, saved, Some(request));
                            }
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn back(&self, tab: &TabId) -> Result<()> {
        self.starting(tab).await?;
        let moved = self.with_page(tab, |page| page.traverse(-1))??;
        self.emit_move(tab, moved);
        Ok(())
    }

    async fn forward(&self, tab: &TabId) -> Result<()> {
        self.starting(tab).await?;
        let moved = self.with_page(tab, |page| page.traverse(1))??;
        self.emit_move(tab, moved);
        Ok(())
    }

    async fn reload(&self, tab: &TabId) -> Result<()> {
        self.starting(tab).await?;
        let url = self.with_page(tab, |page| {
            page.commit();
            page.history[page.index].0.clone()
        })?;
        self.emit_load(tab, &url);
        Ok(())
    }

    async fn stop(&self, tab: &TabId) -> Result<()> {
        self.starting(tab).await?;
        self.with_page(tab, |_| ())
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        let canned = if self.logins.is_some() {
            FAKE_LOGIN_SNAPSHOT
        } else {
            FAKE_SNAPSHOT
        };
        self.with_page(tab, |page| PageSnapshot {
            held: None,
            url: page.history[page.index].0.clone(),
            text: canned.replace("e1", &page.button_ref()),
            revision: page.revision,
        })
    }

    /// The page's one field is the ref its snapshot last showed; a ref of
    /// an earlier document is stale.
    async fn bind_login(&self, tab: &TabId, r: &str) -> Result<LoginBinding> {
        let Some(logins) = &self.logins else {
            return Err(EngineError::Unsupported(Capability::FillLogin));
        };
        let (url, revision, current) = self.with_page(tab, |page| {
            let current = page.current_ref.map(|n| format!("e{n}"));
            (page.history[page.index].0.clone(), page.revision, current)
        })?;
        if current.as_deref() != Some(r) {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        let mut st = lock(&logins.0);
        if st.plain {
            let why = "not a password field".to_owned();
            return Err(EngineError::NotInteractable(r.to_owned(), why));
        }
        let kind = if st.username {
            LoginField::Username
        } else {
            LoginField::Password
        };
        let origin = origin_of(&url);
        let matching = st.saved.iter().filter(|l| l.origin == origin);
        let site = matching.clone().next().map(|l| l.site.clone());
        let usernames: Vec<String> = matching.map(|l| l.username.clone()).collect();
        st.next_binding += 1;
        let binding = format!("b{}", st.next_binding);
        let bound = Bound {
            tab: tab.0.clone(),
            origin: origin.clone(),
            revision,
            field: st.field,
            kind,
        };
        st.bound.push((binding.clone(), bound));
        Ok(LoginBinding {
            binding,
            site: site.unwrap_or_else(|| origin.clone()),
            origin,
            usernames,
            field: kind,
        })
    }

    async fn fill_login(&self, tab: &TabId, binding: &str, username: &str) -> Result<()> {
        let Some(logins) = &self.logins else {
            return Err(EngineError::Unsupported(Capability::FillLogin));
        };
        let (url, revision) = self.with_page(tab, |page| {
            (page.history[page.index].0.clone(), page.revision)
        })?;
        let mut st = lock(&logins.0);
        let stale = || EngineError::StaleRef(binding.to_owned());
        let bound = st
            .bound
            .iter()
            .find(|(id, _)| id == binding)
            .map(|(_, b)| b)
            .ok_or_else(stale)?;
        let kind = bound.kind;
        let origin = origin_of(&url);
        if bound.tab != tab.0
            || bound.origin != origin
            || bound.revision != revision
            || bound.field != st.field
        {
            return Err(stale());
        }
        let password = st
            .saved
            .iter()
            .find(|l| l.origin == origin && l.username == username)
            .map(|l| l.password.clone())
            .ok_or_else(|| {
                EngineError::NotInteractable(binding.to_owned(), "no such saved login".into())
            })?;
        match kind {
            LoginField::Password => st.filled.push((username.to_owned(), password)),
            LoginField::Username => st.filled_usernames.push(username.to_owned()),
        }
        Ok(())
    }

    /// The button is the only element with a subtree of its own.
    async fn snapshot_root(&self, tab: &TabId, r: &str) -> Result<PageSnapshot> {
        self.is_visible(tab, r).await?;
        self.with_page(tab, |page| PageSnapshot {
            held: None,
            url: page.history[page.index].0.clone(),
            text: format!("- button \"Fake button\" [ref={r}]\n"),
            revision: page.revision,
        })
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<Located>> {
        // A tab whose URL contains `slowlocate` resolves selectors only once
        // it navigates away, so tests can hold a workflow step midway.
        while self.with_page(tab, |p| p.history[p.index].0.contains("slowlocate"))? {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.with_page(tab, |page| match selector {
            "button" => Ok(Some(Located {
                r#ref: page.button_ref(),
                more: false,
            })),
            // Another element than the button, and a selector two elements
            // match: for saved workflows whose candidates disagree.
            "twin" => Ok(Some(Located {
                r#ref: "e900".into(),
                more: false,
            })),
            "twins" => Ok(Some(Located {
                r#ref: page.button_ref(),
                more: true,
            })),
            s if s.contains("((") => Err(EngineError::InvalidSelector(s.into())),
            _ => Ok(None),
        })?
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        self.with_page(tab, |page| {
            match r.strip_prefix('e').and_then(|n| n.parse::<u64>().ok()) {
                Some(n) if Some(n) == page.current_ref => Ok(true),
                Some(n) if n > 0 && n <= page.next_ref => Err(EngineError::StaleRef(r.into())),
                _ => Err(EngineError::UnknownRef(r.into())),
            }
        })?
    }

    /// The canned button: its text, and the test id `fake-button`.
    async fn describe(&self, tab: &TabId, r: &str) -> Result<Described> {
        self.is_visible(tab, r).await?;
        Ok(Described {
            label: None,
            text: Some("Fake button".into()),
            test_id: Some("fake-button".into()),
        })
    }

    async fn pick_start(&self, tab: &TabId) -> Result<()> {
        // A tab whose URL contains `slowpick` fails its start, once it
        // navigates away.
        let mut slow = false;
        while self.with_page(tab, |p| p.history[p.index].0.contains("slowpick"))? {
            slow = true;
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if slow {
            return Err(EngineError::Engine("the pick could not start".into()));
        }
        let started = self.with_page(tab, |page| {
            if page.picking {
                return None;
            }
            let hold = page.history[page.index].0.contains("pending");
            page.picking = hold;
            let reference = page.button_ref();
            if !hold {
                page.picked_ref = Some(reference.clone());
            }
            Some((reference, page.revision, hold))
        })?;
        let Some((r#ref, revision, hold)) = started else {
            return Err(EngineError::Busy("a pick is already running".into()));
        };
        if !hold {
            let bounds = Bounds {
                x: 10.0,
                y: 20.0,
                width: 30.0,
                height: 40.0,
            };
            let picked = TabEventKind::Picked {
                r#ref,
                bounds,
                revision,
                anchor: None,
                extend: false,
                in_row: false,
            };
            self.emit(tab, picked);
        }
        Ok(())
    }

    async fn pick_cancel(&self, tab: &TabId) -> Result<()> {
        if self.with_page(tab, |page| std::mem::take(&mut page.picking))? {
            self.emit(tab, TabEventKind::PickCancelled);
        }
        Ok(())
    }

    async fn picking(&self, tab: &TabId) -> Result<bool> {
        self.with_page(tab, |page| page.picking)
    }

    async fn picked_anchor(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> Result<Option<String>> {
        self.with_page(tab, |page| {
            (page.revision == revision && page.picked_ref.as_deref() == Some(reference))
                .then(|| BUTTON_ANCHOR.to_owned())
        })
    }

    async fn lookup_anchor(&self, tab: &TabId, anchor: &str) -> Result<AnchorMatch> {
        self.with_page(tab, |page| {
            if anchor == BUTTON_ANCHOR {
                AnchorMatch::Found {
                    r#ref: page.button_ref(),
                }
            } else {
                AnchorMatch::Missing
            }
        })
    }

    async fn set_overlay(
        &self,
        tab: &TabId,
        layer: &str,
        revision: u64,
        items: &[OverlayItem],
    ) -> Result<OverlayPlacement> {
        if let Some(gate) = &self.overlay_gate
            && self.with_page(tab, |page| {
                page.history[page.index].0 == "fake:slow-overlay"
            })?
        {
            gate.entered.notify_one();
            gate.resume.notified().await;
        }
        let placement = self.with_page(tab, |page| {
            if revision != page.revision {
                return Err(EngineError::StaleRevision("the page changed".into()));
            }
            let mut placed = OverlayPlacement::default();
            let button = page.button_ref();
            for item in items {
                let refs = if item.r#ref != button {
                    &mut placed.missing
                } else if item.badge.as_ref().is_some_and(|badge| !badge.is_empty()) || item.outline
                {
                    &mut placed.drawn
                } else {
                    &mut placed.hidden
                };
                refs.push(item.r#ref.clone());
            }
            if placed.drawn.is_empty() {
                page.overlays.remove(layer);
            } else {
                page.overlays.insert(layer.to_owned());
            }
            Ok(placed)
        })??;
        self.log(format!("set_overlay {} {layer}", tab.0));
        Ok(placement)
    }

    async fn clear_overlay(&self, tab: &TabId, layer: &str) -> Result<()> {
        self.with_page(tab, |page| page.overlays.remove(layer))?;
        self.log(format!("clear_overlay {} {layer}", tab.0));
        Ok(())
    }

    /// A tab whose URL contains `stall` takes its time to press a key, until
    /// it navigates away, so tests can hold a press in flight.
    /// Only a logging context presses: the line is `press t1 <chord>`. On a
    /// tab whose URL contains `dialog`, `Enter` opens an alert saying
    /// `pressed Enter` and the press returns [`EngineError::DialogOpened`], as
    /// a click that opens one does in a browser.
    async fn press(&self, tab: &TabId, _: Option<&str>, key: &Chord) -> Result<()> {
        if self.log.is_none() {
            return Err(EngineError::Unsupported(Capability::Press));
        }
        let key = key.to_string();
        let dialog = self.with_page(tab, |page| {
            let opens = key == "Enter" && page.history[page.index].0.contains("dialog");
            opens.then(|| {
                let dialog = Dialog {
                    kind: DialogKind::Alert,
                    url: page.history[page.index].0.clone(),
                    message: format!("pressed {key}"),
                    default_prompt: None,
                };
                page.dialog = Some(dialog.clone());
                page.dialog_id += 1;
                dialog
            })
        })?;
        self.log(format!("press {} {key}", tab.0));
        if let Some(dialog) = dialog {
            self.emit(tab, TabEventKind::DialogOpened(dialog.clone(), None));
            return Err(EngineError::DialogOpened(dialog));
        }
        Ok(())
    }

    async fn dialog(&self, tab: &TabId) -> Result<Option<Dialog>> {
        self.with_page(tab, |page| page.dialog.clone())
    }

    /// A tab sent to an address that contains `never` waits for it until it
    /// is sent elsewhere or stopped.
    async fn opening(&self, tab: &TabId) -> Result<bool> {
        let Some(log) = &self.log else {
            return Ok(false);
        };
        let lines = log.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let prefixes = ["drive_navigate", "drive_stop"].map(|op| format!("{op} {}", tab.0));
        let last = lines
            .iter()
            .rfind(|line| prefixes.iter().any(|prefix| line.starts_with(prefix)));
        Ok(last.is_some_and(|line| line.contains("never")))
    }

    async fn identified_dialog(&self, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
        self.with_page(tab, |page| {
            page.dialog.clone().map(|dialog| (page.dialog_id, dialog))
        })
    }

    async fn answer_dialog(&self, tab: &TabId, accept: bool, text: Option<&str>) -> Result<()> {
        self.answer_fake_dialog(tab, None, accept, text)
    }

    async fn answer_identified_dialog(
        &self,
        tab: &TabId,
        id: u64,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        self.answer_fake_dialog(tab, Some(id), accept, text)
    }

    /// Only a logging context selects: the line is `select_option t1 <ref>
    /// <option>`, and the option's value and label are both `option`.
    async fn select_option(&self, tab: &TabId, r: &str, option: &str) -> Result<SelectedOption> {
        if self.log.is_none() {
            return Err(EngineError::Unsupported(Capability::SelectOption));
        }
        self.with_page(tab, |_| ())?;
        self.log(format!("select_option {} {r} {option}", tab.0));
        Ok(SelectedOption {
            value: option.into(),
            label: option.into(),
        })
    }

    /// Only a logging context pastes: the line is `paste t1 <text>`.
    async fn paste(&self, tab: &TabId, _: Option<&str>, text: &str) -> Result<()> {
        if self.log.is_none() {
            return Err(EngineError::Unsupported(Capability::Paste));
        }
        self.with_page(tab, |_| ())?;
        self.log(format!("paste {} {text}", tab.0));
        Ok(())
    }

    /// Only a logging context uploads: the line is `upload t1 <ref>
    /// <name>:<mime>:<contents>,…`, the contents as lossy UTF-8.
    async fn upload(&self, tab: &TabId, r: &str, files: &[UploadFile]) -> Result<()> {
        if self.log.is_none() {
            return Err(EngineError::Unsupported(Capability::Upload));
        }
        self.with_page(tab, |_| ())?;
        let files: Vec<_> = files
            .iter()
            .map(|f| {
                format!(
                    "{}:{}:{}",
                    f.name,
                    f.mime,
                    String::from_utf8_lossy(&f.bytes)
                )
            })
            .collect();
        self.log(format!("upload {} {r} {}", tab.0, files.join(",")));
        Ok(())
    }

    /// Only a logging context points. A drag logs `pointer_down t1 <ref>
    /// x,y` at its first point, then `pointer_move t1 x,y` for each later
    /// point, 20 ms apart, and `pointer_up t1 x,y` where the pointer is,
    /// also when the call is dropped midway. A held button logs the same
    /// lines across calls: `Down` logs `pointer_down` at its point, `Move`
    /// `pointer_move`, `Up` `pointer_up`; keys held then show as a
    /// ` keys=ShiftLeft` suffix. Any other gesture logs `pointer t1 <ref>`.
    async fn pointer(&self, tab: &TabId, r: &str, pointer: &Pointer, _: PointFrame) -> Result<()> {
        let Some(log) = self.log.clone() else {
            return Err(EngineError::Unsupported(Capability::Pointer));
        };
        let keys = self.with_page(tab, |page| page.held.join(" "))?;
        let keys = if keys.is_empty() {
            keys
        } else {
            format!(" keys={keys}")
        };
        let at = |[x, y]: [f64; 2]| format!("{x},{y}");
        match pointer {
            Pointer::Down(p) => {
                self.with_page(tab, |page| page.button = Some(*p))?;
                self.log(format!("pointer_down {} {r} {}{keys}", tab.0, at(*p)));
                return Ok(());
            }
            Pointer::Move(p) => {
                self.with_page(tab, |page| page.button.iter_mut().for_each(|b| *b = *p))?;
                self.log(format!("pointer_move {} {}{keys}", tab.0, at(*p)));
                return Ok(());
            }
            Pointer::Up(p) => {
                self.with_page(tab, |page| page.button = None)?;
                self.log(format!("pointer_up {} {}{keys}", tab.0, at(*p)));
                return Ok(());
            }
            _ => {}
        }
        let Pointer::Drag(path) = pointer else {
            self.log(format!("pointer {} {r}", tab.0));
            return Ok(());
        };
        self.log(format!("pointer_down {} {r} {}", tab.0, at(path[0])));
        /// Logs the release where the pointer is, on the way out.
        struct Up(KeyLog, String);
        impl Drop for Up {
            fn drop(&mut self) {
                let line = std::mem::take(&mut self.1);
                self.0.lock().unwrap_or_else(|e| e.into_inner()).push(line);
            }
        }
        let mut up = Up(log, format!("pointer_up {} {}", tab.0, at(path[0])));
        for &p in &path[1..] {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.log(format!("pointer_move {} {}", tab.0, at(p)));
            up.1 = format!("pointer_up {} {}", tab.0, at(p));
        }
        Ok(())
    }

    async fn key_down(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        while self.with_page(tab, |page| page.history[page.index].0.contains("stall"))? {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.with_page(tab, |page| page.held.push(key.key.code.clone()))?;
        self.log(format!("key_down {} {}", tab.0, key.key.code));
        Ok(())
    }

    async fn key_up(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        self.with_page(tab, |page| page.held.retain(|c| *c != key.key.code))?;
        self.log(format!("key_up {} {}", tab.0, key.key.code));
        Ok(())
    }

    async fn release_keys(&self, tab: &TabId) -> Result<()> {
        if let Some(p) = self.with_page(tab, |page| page.button.take())? {
            self.log(format!("pointer_up {} {},{}", tab.0, p[0], p[1]));
        }
        let mut held = self.with_page(tab, |page| std::mem::take(&mut page.held))?;
        held.reverse();
        self.log(format!("release_keys {} {}", tab.0, held.join(" ")));
        Ok(())
    }

    async fn forget_refs(&self, tab: &TabId) -> Result<()> {
        self.with_page(tab, |page| {
            page.current_ref = None;
            page.picked_ref = None;
        })
    }

    async fn click(&self, _: &TabId, _: &str) -> Result<()> {
        Err(EngineError::Unsupported(Capability::Input))
    }

    async fn type_text(&self, _: &TabId, _: &str, _: &str) -> Result<()> {
        Err(EngineError::Unsupported(Capability::Input))
    }

    /// A tab whose URL contains `nopicture` has none, as a page between
    /// documents.
    async fn screenshot(&self, tab: &TabId, _: &Area) -> Result<Screenshot> {
        if !self.shows {
            return Err(EngineError::Unsupported(Capability::Screenshot));
        }
        self.log(format!("screenshot {}", tab.0));
        if self.with_page(tab, |p| p.history[p.index].0.contains("nopicture"))? {
            return Err(EngineError::Engine("no picture yet".into()));
        }
        Ok(Screenshot {
            png: FAKE_PNG.to_vec(),
            revision: self.with_page(tab, |page| page.revision)?,
            element: None,
            geometry: None,
        })
    }

    async fn drive(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_fake(tab, input, false).await
    }

    async fn drive_popups(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        self.drive_fake(tab, input, true).await
    }

    /// Logs `drive_press t1 middle mod shift key`, with what applies, before the
    /// input.
    async fn drive_press(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        let told = [
            (press.middle, "middle"),
            (press.platform, "mod"),
            (press.shift, "shift"),
            (press.key, "key"),
        ];
        let told: Vec<_> = (told.iter())
            .filter(|(on, _)| *on)
            .map(|(_, name)| *name)
            .collect();
        if !told.is_empty() {
            self.log(format!("drive_press {} {}", tab.0, told.join(" ")));
        }
        self.drive_fake(tab, input, popups).await
    }

    /// Only a driving context: one [`FAKE_JPEG`] frame. Logs
    /// `frames_start t1`, and `frames_end t1` once the stream is dropped. On
    /// a tab whose URL contains `slowstream` it starts only once the tab
    /// navigates away, so tests can drop a start midway.
    async fn frames(&self, tab: &TabId) -> Result<FrameStream> {
        let (Some(log), true) = (self.log.clone(), self.shows) else {
            return Err(EngineError::Unsupported(Capability::Drive));
        };
        let revision = self.with_page(tab, |page| page.revision)?;
        self.log(format!("frames_start {}", tab.0));
        let (frames, stream) = tokio::sync::watch::channel(Some(StreamFrame {
            jpeg: FAKE_JPEG.to_vec(),
            css_size: FAKE_VIEWPORT,
            revision,
        }));
        let end = format!("frames_end {}", tab.0);
        tokio::spawn(async move {
            frames.closed().await;
            log.lock().unwrap_or_else(|e| e.into_inner()).push(end);
        });
        while self.with_page(tab, |p| p.history[p.index].0.contains("slowstream"))? {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok(stream)
    }

    async fn changes(&self, _: &TabId) -> Result<Changes> {
        match self.shows {
            true => Ok(self.painted.subscribe()),
            false => Err(EngineError::Unsupported(Capability::Drive)),
        }
    }

    async fn viewport(&self, tab: &TabId) -> Result<[f64; 2]> {
        if !self.shows {
            return Err(EngineError::Unsupported(Capability::Drive));
        }
        self.with_page(tab, |_| FAKE_VIEWPORT)
    }
}
