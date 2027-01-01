//! The portable engine interface (ADR 0034): what the service needs from a
//! browser engine. Chromium implements it first; engine-only abilities will
//! live in their own namespace (`chromium.*`), not here.
//!
//! An [`Engine`] is one running browser. A [`Context`] is an isolated part of
//! it (own tabs, cookies, storage, lock). The engine knows nothing about
//! workspaces or tokens: the service maps each workspace to one context.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub mod certificate_hosts;
pub mod drive_script;
mod dyn_engine;
pub mod geometry;
pub mod hidden;
mod keys;
mod page_json;
pub mod passwords;
pub mod popup;
pub mod request_rules;
pub mod reveal;
pub mod shown;
pub mod test_setup;

pub use clast_browser_protocol::{
    AccessibilityFinding, AccessibilityReport, AccessibilityRule, AccessibilitySkip,
    AccessibilitySkipReason, AnchorMatch, AppAnswer, AppWant, Capability, CertificateHosts,
    ColorScheme, CookieSameSite, DeviceEmulation, FileActivity, FileOutcome, HostText as ShownText,
    MAX_ACCESSIBILITY_ITEMS, MAX_CERTIFICATE_HOSTS, MAX_SETUP_ITEMS, MediaFeatures, ModifyRequest,
    NetworkConditions, NetworkState, OverlayItem, OverlayPlacement, PermissionState, ReducedMotion,
    RequestAction, RequestRule, RequestRules, SecretValue, SetupCookie, SetupItem, SetupLocation,
    SetupPermission, SetupScript, SetupStorage, TestSetup, Touch, UserAgent, Viewport,
};
pub use dyn_engine::{DynContext, DynEngine};
pub use keys::{ALT, CONTROL, Chord, HeldKey, Key, META, SHIFT};
pub use page_json::{from_page_json, replace_lone_surrogates};

/// Opaque tab id, unique within its context.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TabId(pub String);

/// Bounded page data, before the service redacts and marks it.
#[derive(Debug)]
pub enum PageScriptValue {
    Returned(serde_json::Value),
    Undefined,
    Threw(String),
    Rejected(String),
}

#[derive(Clone, Copy)]
pub enum CloseReason {
    Client,
    Page,
    Person,
    Unknown,
}

pub enum TabLifecycleEvent {
    Opened,
    Closed(CloseReason),
}

pub type TabObserver = Box<dyn Fn(&TabId, TabLifecycleEvent) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    Detached,
    Attached,
    Closed,
}

/// A pending answer. Dropping it tells the broker that this request's
/// document or download went away before the app answered.
pub struct AppDecision {
    request: u64,
    answer: tokio::sync::oneshot::Receiver<AppAnswer>,
    gone: Option<Box<dyn FnOnce() -> bool + Send>>,
}

impl AppDecision {
    pub fn new(
        request: u64,
        answer: tokio::sync::oneshot::Receiver<AppAnswer>,
        gone: impl FnOnce() -> bool + Send + 'static,
    ) -> Self {
        Self {
            request,
            answer,
            gone: Some(Box::new(gone)),
        }
    }

    /// Names the request in [`AppRequests::report`].
    pub fn request(&self) -> u64 {
        self.request
    }

    pub async fn wait(&mut self) -> Option<AppAnswer> {
        (&mut self.answer).await.ok()
    }

    /// Ends the request. False when it had already ended.
    pub fn withdraw(&mut self) -> bool {
        self.gone.take().is_some_and(|gone| gone())
    }

    /// [`Self::withdraw`], for another to call while this one waits. Then
    /// [`Self::wait`] ends too, and dropping this no longer withdraws.
    pub fn take_withdraw(&mut self) -> Option<Box<dyn FnOnce() -> bool + Send>> {
        self.gone.take()
    }
}

impl Drop for AppDecision {
    fn drop(&mut self) {
        self.withdraw();
    }
}

/// How a tab stood as its page asked for a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moment {
    /// A person had the tab.
    pub by_person: bool,
    /// How many of an agent's uploads the tab's page has had.
    pub uploads: u64,
}

/// The service's decision maker for this engine context. Calls never wait
/// for an app or for I/O. Engines must refuse requests without a decision.
pub trait AppRequests: Send + Sync + 'static {
    fn attached(&self) -> tokio::sync::watch::Receiver<AppState>;
    /// `passwords` is what the requesting tab's password fields held, for redaction.
    fn request(
        &self,
        tab: &TabId,
        origin: String,
        want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision>;
    /// An engine that looks further into what a page asks for takes this
    /// first, for [`Self::request_since`].
    fn moment(&self, _tab: &TabId) -> Moment {
        Moment::default()
    }
    /// As [`Self::request`], for a page that asked at `moment`.
    fn request_since(
        &self,
        _moment: Moment,
        tab: &TabId,
        origin: String,
        want: AppWant,
        passwords: &[String],
    ) -> Option<AppDecision> {
        self.request(tab, origin, want, passwords)
    }
    /// A tab left its document or closed. `None` ends the whole context.
    fn cancel(&self, tab: Option<&TabId>);
    /// The page of `request` went. Said before [`AppDecision::withdraw`], which
    /// alone means that a download broke off.
    fn page_went(&self, _request: u64) {}
    /// The download that `request` asks about would fill the disk. Whether the
    /// engine stops it, which it does not once the app wants the file. Said
    /// before [`AppDecision::withdraw`].
    fn no_space(&self, _request: u64) -> bool {
        true
    }
    /// An agent put files in the input that `request` asks for.
    fn uploaded(&self, _request: u64) {}
    /// The person clicked or typed in the tab, whose view the engine hosts.
    fn person_acts(&self, _tab: &TabId) {}
    /// `request` is the one that led to it, if the app was asked. Its
    /// [`AppDecision`] is dropped after this.
    fn report(
        &self,
        tab: &TabId,
        activity: FileActivity,
        outcome: FileOutcome,
        request: Option<u64>,
    );
}

/// The longest name [`download_name`] gives, in bytes, and the longest end
/// of it that counts as an extension.
const MAX_NAME: usize = 200;
const MAX_EXTENSION: usize = 20;

/// How [`Context::navigate`] fails for an address that is a download.
pub const DOWNLOAD_STARTED: &str = "the address started a download";

/// The name a page gives a download, fit for a file and for showing it: no
/// path, and no characters that turn its extension around.
pub fn download_name(raw: &str) -> String {
    let kept = |c: &char| {
        !c.is_control()
            && !matches!(c, '/' | '\\' | ':' | '\u{061c}' | '\u{200e}' | '\u{200f}'
            | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
    };
    let name: String = raw.chars().filter(kept).collect();
    let mut name = name.trim().trim_end_matches(['.', ' ']).to_owned();
    if name.len() > MAX_NAME {
        // Its end says what the file is.
        let extension = name.rfind('.').map(|dot| name.split_off(dot));
        let extension = extension.filter(|e| e.len() <= MAX_EXTENSION);
        let extension = extension.unwrap_or_default();
        let mut end = name.len().min(MAX_NAME - extension.len());
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
        name.push_str(&extension);
    }
    let name = name.trim_end_matches(['.', ' ']);
    if name.is_empty() {
        "download".into()
    } else {
        name.into()
    }
}

/// Reports lifecycle changes synchronously with the registry update. The
/// subscriber stream can lag without losing the service's close reasons.
#[derive(Default)]
pub struct TabLifecycle(std::sync::Mutex<Option<TabObserver>>);

impl TabLifecycle {
    pub fn observe(&self, observer: TabObserver) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(observer);
    }

    pub fn emit(&self, tab: &TabId, event: TabLifecycleEvent) {
        if let Some(observer) = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            observer(tab, event);
        }
    }
}

/// Refs already issued by a tab's picker, with each picked element's DOM
/// anchor ([`anchor_expression`]) when it has one. Some elements it can
/// name are absent from the semantic snapshot.
#[derive(Default)]
pub struct PickedRefs {
    revision: u64,
    refs: HashMap<String, Option<String>>,
}

impl PickedRefs {
    pub fn record(&mut self, revision: u64, reference: String, anchor: Option<String>) {
        if revision < self.revision {
            return;
        }
        if revision > self.revision {
            self.refs.clear();
            self.revision = revision;
        }
        self.refs.insert(reference, anchor);
    }

    pub fn contains(&self, revision: u64, reference: &str) -> bool {
        self.revision == revision && self.refs.contains_key(reference)
    }

    /// The DOM anchor the picker recorded for `reference` at `revision`.
    pub fn anchor(&self, revision: u64, reference: &str) -> Option<String> {
        if self.revision != revision {
            return None;
        }
        self.refs.get(reference).cloned().flatten()
    }

    pub fn clear(&mut self) {
        self.refs.clear();
    }
}

/// Which part of a saved login a bound field takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoginField {
    #[default]
    Password,
    /// A username or email field: a fill puts in the username only.
    Username,
}

/// A field bound for a saved-login fill ([`Context::bind_login`]).
/// Holds the saved logins' usernames and never a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginBinding {
    /// Opaque; names the bound field in [`Context::fill_login`].
    pub binding: String,
    /// The page's committed origin.
    pub origin: String,
    /// The origin's registrable domain.
    pub site: String,
    /// The saved logins for the origin.
    pub usernames: Vec<String>,
    /// The kind of field that was bound.
    pub field: LoginField,
}

#[derive(Debug, Clone, Default)]
pub struct MarkerTarget {
    /// The badge's text; empty for an outline without a badge.
    pub note: String,
    pub r#ref: String,
    /// Draw a box around the element as well as its badge.
    pub outline: bool,
    /// Scroll the element into view before measuring it.
    pub reveal: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MarkerPlacement {
    pub drawn: Vec<String>,
    pub hidden: Vec<String>,
}

/// One isolated-world expression taking a layer id, its items and their DOM nodes.
pub fn overlay_expression() -> &'static str {
    include_str!("overlay.js").trim_end().trim_end_matches(';')
}

/// The overlay every engine's picker runs ([`Context::pick_start`]): one
/// engine-neutral JavaScript function expression, `(report) => controller`.
/// An engine injects [`picker_expression`] with a binding of its own for `report` and nothing
/// else; see the script's header for what it reports and the controller's
/// calls.
const PICKER_JS: &str = include_str!("picker.js");

/// [`PICKER_JS`] as one expression to evaluate, ready to be called with the
/// engine's `report`. The file ends in a statement semicolon (the repo's
/// formatter adds it); an expression cannot.
pub fn picker_expression() -> &'static str {
    PICKER_JS.trim_end().trim_end_matches(';')
}

/// How a picked element is found again in a later document (#821): one
/// engine-neutral JavaScript function expression, `(operation, argument)`.
/// `describe` takes an element and returns its anchor (a JSON string, or
/// null); `find` takes an anchor and returns the one element it names, or
/// null. `lookup` returns the strict match status and only includes an
/// element when the recorded and current match counts are both one.
const ANCHOR_JS: &str = include_str!("anchor.js");

/// [`ANCHOR_JS`] as one expression to evaluate.
pub fn anchor_expression() -> &'static str {
    ANCHOR_JS.trim_end().trim_end_matches(';')
}

/// What a person reads to find an element again (#967): one engine-neutral
/// JavaScript function expression, `(element) => JSON string`, whose JSON
/// is a [`Described`]. See the script's header for what each field holds.
const DESCRIBE_JS: &str = include_str!("describe.js");

/// [`DESCRIBE_JS`] as one expression to evaluate.
pub fn describe_expression() -> &'static str {
    DESCRIBE_JS.trim_end().trim_end_matches(';')
}

/// The element behind a ref as [`Context::describe`] reads it. Page text,
/// so untrusted; each field is short and absent when the element has none.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct Described {
    pub label: Option<String>,
    pub text: Option<String>,
    pub test_id: Option<String>,
}

/// An element's markup and the selectors that find it: one engine-neutral
/// JavaScript function expression, `(element, selector, depth, name) => JSON
/// string`. See the script's header for its arguments and answers.
const INSPECT_JS: &str = include_str!("inspect.js");

/// [`INSPECT_JS`] as one expression to evaluate.
pub fn inspect_expression() -> &'static str {
    INSPECT_JS.trim_end().trim_end_matches(';')
}

/// What [`Context::inspect`] looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectTarget {
    Ref(String),
    /// The first match in the document, or else in an open shadow root or a
    /// same-origin frame.
    Selector(String),
}

/// How [`Context::inspect`] looks at it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectOptions {
    /// Levels of elements below the target to read.
    pub depth: u32,
    /// The target's accessible name, to learn whether it may be shown
    /// ([`Inspected::hides_name`]).
    pub name: Option<String>,
}

impl InspectOptions {
    /// The last arguments of [`inspect_expression`].
    pub fn arguments(&self) -> String {
        format!("{}, {}", self.depth, serde_json::json!(self.name))
    }
}

/// The answer of [`inspect_expression`], as JSON.
#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum InspectAnswer {
    Ok { inspected: Box<Inspected> },
    None,
    Invalid,
}

/// Reads what [`inspect_expression`] answered for `target`: `None` when its
/// selector matches nothing.
pub fn parse_inspected(json: &str, target: &InspectTarget) -> Result<Option<Inspected>> {
    let answer = from_page_json(json)
        .map_err(|e| EngineError::Engine(format!("invalid inspect result: {e}")))?;
    match (answer, target) {
        (InspectAnswer::Ok { inspected }, _) => Ok(Some(*inspected)),
        (InspectAnswer::Invalid, InspectTarget::Selector(s)) => {
            Err(EngineError::InvalidSelector(s.clone()))
        }
        _ => Ok(None),
    }
}

/// An element as [`Context::inspect`] reads it. Page text throughout. The
/// values of fields people fill in and of hidden ones are already left out;
/// other credentials are not, so only the service may read it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Inspected {
    /// The URL of the element's document.
    pub url: String,
    pub place: InspectedPlace,
    /// The element and its ancestors, outermost first, as short selectors.
    pub path: Vec<String>,
    pub tree: InspectedNode,
    /// In no particular order.
    pub candidates: Vec<InspectedCandidate>,
    /// [`InspectOptions::name`] holds a password field's value, or is too
    /// long to tell.
    pub hides_name: bool,
    /// The selector of every element like this one, in a list or a table.
    pub similar: Option<InspectedSimilar>,
    /// What the target's selector matches, for a selector.
    pub matched: Option<InspectedMatches>,
}

impl Inspected {
    /// As JSON, for a host to send; [`from_page_json`] reads it.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("strings and numbers")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectedPlace {
    Document,
    Shadow,
    Frame,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct InspectedNode {
    pub tag: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<InspectedChild>,
    /// Elements and texts in it that were left out.
    pub omitted: u32,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum InspectedChild {
    Text(String),
    Element(InspectedNode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectedKind {
    TestId,
    Id,
    Attribute,
    Class,
    Structure,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct InspectedCandidate {
    pub kind: InspectedKind,
    pub selector: String,
    /// How many elements it matches in the element's document or shadow root.
    pub matches: u32,
    /// Run on the tab's document, it matches this element alone.
    pub unique: bool,
    /// It uses a name a build tool or framework made up.
    pub generated: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct InspectedSimilar {
    pub selector: String,
    pub matches: u32,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct InspectedMatches {
    pub count: u32,
    /// The first few, without the elements in them.
    pub first: Vec<InspectedNode>,
}

/// `selector` with its CSS escapes decoded, as the page spells its names.
pub fn unescaped_selector(selector: &str) -> String {
    let mut out = String::with_capacity(selector.len());
    let mut chars = selector.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6
            && let Some(digit) = chars.next_if(char::is_ascii_hexdigit)
        {
            hex.push(digit);
        }
        if hex.is_empty() {
            out.extend(chars.next());
        } else {
            chars.next_if_eq(&' ');
            let code = u32::from_str_radix(&hex, 16).ok();
            out.push(code.and_then(char::from_u32).unwrap_or('\u{fffd}'));
        }
    }
    out
}

/// Longest anchor an engine keeps; a longer one (a page with a very deep
/// tree) is dropped, and its note falls back to its pinned ref.
pub const MAX_ANCHOR: usize = 4 << 10;

/// An element's border box in viewport CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Something that happened to one of a context's tabs, in the order the
/// engine saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct TabEvent {
    pub tab: TabId,
    pub kind: TabEventKind,
}

/// URLs and titles are page-controlled.
#[derive(Debug, Clone, PartialEq)]
pub enum TabEventKind {
    /// Sent before the tab's first navigation event.
    Opened,
    Closed,
    /// The main frame started loading a new document from `url`.
    NavigationStarted {
        url: String,
    },
    /// The main frame committed a new document at `url`; refs from before
    /// are stale. `person`: a host app says the person started it.
    NavigationCommitted {
        url: String,
        person: bool,
    },
    /// A navigation ended unfinished: no document came (an HTTP 204, a
    /// download), or the committed one stopped loading before its load
    /// event.
    NavigationFailed {
        url: String,
    },
    /// The URL changed within the same document (history API, fragment);
    /// refs stay valid.
    UrlChanged {
        url: String,
    },
    TitleChanged {
        url: String,
        title: String,
    },
    /// The main document's load state, as `document.readyState` names it.
    Load(LoadState),
    /// The engine fell behind the browser and lost an unknown number of
    /// this tab's events; read its state again.
    Missed,
    /// The pick ([`Context::pick_start`]) ended on an element: its ref (in
    /// the series snapshots use), its box when picked, the revision the
    /// ref belongs to, and its DOM anchor when it has one.
    Picked {
        r#ref: String,
        bounds: Bounds,
        revision: u64,
        anchor: Option<String>,
        extend: bool,
        /// The nearest sibling with a box is alongside the picked element.
        in_row: bool,
    },
    /// The pick ended without an element: cancelled, the page navigated, or
    /// the element could not be named.
    PickCancelled,
    /// An element the tab's note markers point at left the document, or one
    /// that was missing may be there. Set the markers again to learn which
    /// notes are missing now.
    NoteAnchorLost,
    /// The page opened a modal dialog. With its number in
    /// [`Context::identified_dialog`] where the engine's events carry it.
    DialogOpened(Dialog, Option<u64>),
    /// The tab's dialog ended: answered by anyone, or closed by the browser.
    DialogClosed,
    /// The tab's page tried to open a tab that was refused (no click or key
    /// press allowed it, the input already opened one, or no room).
    PopupRefused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    BeforeUnload,
}

impl DialogKind {
    pub fn name(self) -> &'static str {
        match self {
            DialogKind::Alert => "alert",
            DialogKind::Confirm => "confirm",
            DialogKind::Prompt => "prompt",
            DialogKind::BeforeUnload => "beforeunload",
        }
    }
}

/// A modal dialog a page opened. `message`, `default_prompt` and `url` are
/// page-controlled, and cut for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    pub kind: DialogKind,
    /// The URL of the document that opened it, as it was then: the origin
    /// its text is marked with, whichever document the tab shows later.
    pub url: String,
    pub message: String,
    pub default_prompt: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    /// The DOM is parsed (`DOMContentLoaded`).
    Interactive,
    /// The load event fired: the navigation finished.
    Complete,
}

/// Events a context buffers for a subscriber that has not read them yet;
/// past this the subscriber misses the oldest ones and is told how many.
pub const EVENT_BUFFER: usize = 256;

/// What a screenshot shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Area {
    Viewport,
    /// The whole document, beyond the viewport. An engine may cut a very
    /// long page at its largest texture size.
    FullPage,
    /// The border box of the element behind this ref.
    Element(String),
    /// A visible element, without scrolling, for a private clip.
    Recording(String),
}

/// Mouse input at points in an element's frame ([`Context::pointer`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Pointer {
    Click([f64; 2]),
    Hover([f64; 2]),
    /// At least two points; every one is mapped from one reading of the
    /// element's geometry.
    Drag(Vec<[f64; 2]>),
    /// The point, then the wheel's `[x, y]` deltas in CSS pixels.
    Wheel([f64; 2], [f64; 2]),
    ScrollIntoView,
    /// Moves there, presses the left button and leaves it down, until
    /// [`Pointer::Up`] or [`Context::release_keys`]. The service never sends
    /// it with the button held.
    Down([f64; 2]),
    /// Moves there; with the button down, as a drag segment.
    Move([f64; 2]),
    /// Moves there and releases the button [`Pointer::Down`] left down.
    Up([f64; 2]),
}

/// A person's input to a tab they drive ([`Context::drive`]), at viewport
/// points in CSS pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum DriveInput {
    /// Presses and releases the left button; `count` 2 is the second click
    /// of a double-click.
    Click {
        at: [f64; 2],
        count: u8,
        extend: bool,
    },
    /// Presses and releases the right button once.
    RightClick {
        at: [f64; 2],
    },
    /// The point, then the wheel's `[x, y]` deltas in CSS pixels.
    Wheel([f64; 2], [f64; 2]),
    /// Presses the left button and leaves it down until [`DriveInput::Up`]
    /// (#15); `count` 2 is the second press of a double-click.
    Down {
        at: [f64; 2],
        count: u8,
    },
    /// Moves the pointer; with `pressed`, the button held down. Without,
    /// [`Context::drive`] returns the CSS cursor under it.
    Move {
        at: [f64; 2],
        pressed: bool,
    },
    /// Moves and releases the button [`DriveInput::Down`] left down. A
    /// drag in progress drops there.
    Up {
        at: [f64; 2],
        count: u8,
    },
    /// The pixels per CSS pixel the tab renders at from now on (#15): the
    /// page's `devicePixelRatio` and the frames of [`Context::frames`]
    /// follow, its CSS viewport does not. 1 is the tab's own density.
    Scale(f64),
    /// Inserted where the page's focus is; commits a composition.
    Text(String),
    Key(Chord),
    /// The text being composed at the focus (a dead key or an input
    /// method), replacing the previous composition; empty cancels it.
    /// `selection` is the selected segment of `text`, `[start, end]` in
    /// UTF-16 units; without it the caret is at the end.
    Compose {
        text: String,
        selection: Option<[usize; 2]>,
    },
    /// Pasted at the focus as [`Context::paste`] pastes.
    Paste(String),
    /// Copies the page's selection ([`Context::drive`] returns it); `cut`
    /// deletes a selection in an editable field too.
    Copy {
        cut: bool,
    },
    /// Chooses the option at `index` of the `<select>` whose menu
    /// [`Popup::Select`] `popup` named, with `input` and `change` events.
    /// Refused unless that menu is the one open and the option is still
    /// the one it showed there.
    Choose {
        popup: u64,
        index: u32,
    },
    /// Sets the color input whose picker [`Popup::Color`] `popup` named to
    /// a `#rrggbb` value, with `input` and `change` events.
    Color {
        popup: u64,
        value: String,
    },
    /// Goes to the previous history entry without waiting for the page.
    /// Fails with `NavigationFailed` if there is none.
    Back,
    /// Goes to the next history entry, as [`DriveInput::Back`].
    Forward,
    /// Loads the URL. Fails with `NavigationFailed` if that shows at once;
    /// a slower load is not waited for.
    Navigate(String),
    /// Loads the page again without waiting for it.
    Reload,
    /// Stops the page's loading.
    Stop,
}

/// How a press differs from a plain one of the left button.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Press {
    /// The middle button, for [`DriveInput::Click`] only.
    pub middle: bool,
    /// Held with it: ⌘ on macOS and Ctrl elsewhere.
    pub platform: bool,
    pub shift: bool,
    /// The one character of a [`DriveInput::Text`] is typed with its key.
    pub key: bool,
}

/// What [`Context::drive`] answers besides landing.
#[derive(Debug, Clone, PartialEq)]
pub enum Driven {
    Done,
    /// The copied text for [`DriveInput::Copy`]; the CSS cursor keyword
    /// under the pointer for a hover ([`DriveInput::Move`] without
    /// `pressed`).
    Text(String),
    /// The press would have opened a popup the frames do not show.
    Popup(Popup),
}

/// A popup a person's press would have opened (#15), which the engine
/// kept closed: its frames would not show it.
#[derive(Debug, Clone, PartialEq)]
pub enum Popup {
    /// A `<select>`'s menu: the options a person can see, in order, and
    /// the index of the one shown. `id` names it for [`DriveInput::Choose`].
    Select {
        id: u64,
        bounds: Bounds,
        options: Vec<PopupOption>,
        selected: Option<u32>,
    },
    /// A color input's picker at its `#rrggbb` value. `id` names it for
    /// [`DriveInput::Color`].
    Color {
        id: u64,
        bounds: Bounds,
        value: String,
    },
}

impl Popup {
    pub fn id(&self) -> u64 {
        match self {
            Popup::Select { id, .. } | Popup::Color { id, .. } => *id,
        }
    }
}

/// One option of a [`Popup::Select`].
#[derive(Debug, Clone, PartialEq)]
pub struct PopupOption {
    /// Its index among the select's options, hidden ones included.
    pub index: u32,
    pub label: String,
    pub value: String,
    /// Disabled itself or by its `<optgroup>`.
    pub disabled: bool,
    /// The label of its `<optgroup>`.
    pub group: Option<String>,
}

/// One frame of a tab's frame stream ([`Context::frames`]).
#[derive(Debug, Clone, PartialEq)]
pub struct StreamFrame {
    pub jpeg: Vec<u8>,
    /// The viewport the frame shows, in CSS pixels.
    pub css_size: [f64; 2],
    pub revision: u64,
}

/// A tab's live frames: the newest one, replaced as the page paints, never
/// queued. The stream ends (the sender is gone) when the tab closes, and
/// dropping the receiver stops it.
pub type FrameStream = tokio::sync::watch::Receiver<Option<StreamFrame>>;

/// Counts what a tab paints anew ([`Context::changes`]). It ends (the
/// sender is gone) with the tab, and dropping the receiver stops it.
pub type Changes = tokio::sync::watch::Receiver<u64>;

/// How a [`Pointer`]'s numbers place a point in the element: from its
/// border box's corner instead of its content box's, and as fractions of
/// the box instead of CSS pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PointFrame {
    pub border: bool,
    pub frac: bool,
    /// The [`ElementShot::observation`] the points were read from: when
    /// the element's frame no longer matches it, the call fails with
    /// [`Refusal::GeometryChanged`] before any event.
    pub observed: Option<u64>,
}

/// Why a [`Pointer`] was refused. Every refusal but
/// [`Refusal::GeometryChanged`] comes before the first event; that one does
/// too when the frame no longer matches [`PointFrame::observed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    OutsideBox,
    Covered,
    Transformed,
    InFrame,
    GeometryChanged,
}

/// A page snapshot: indented accessibility lines, actionable elements tagged
/// `[ref=eN]`. Refs belong to the revision the snapshot was taken from.
#[derive(Debug, Clone)]
pub struct PageSnapshot {
    pub url: String,
    pub text: String,
    pub revision: u64,
    /// From an engine whose app keeps the passwords it hid. `None` when
    /// [`Context::typed_passwords`] and [`Context::snapshot_and_hidden`] tell
    /// them, or nothing was to be hidden.
    pub held: Option<HeldByApp>,
}

impl PageSnapshot {
    /// The page's address without the passwords that its app keeps.
    pub fn shown_url(&self) -> &str {
        self.held.as_ref().map_or(&self.url, |held| &held.url)
    }
}

/// What an app says of the passwords it hid in a [`PageSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldByApp {
    /// Stands for them ([`passwords::token`]).
    pub token: String,
    /// The page's address without them.
    pub url: String,
}

/// The PNG and the page revision captured in it.
/// A file for [`Context::upload`]: its name, type (empty for none) and
/// contents, as the client sent them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadFile {
    pub name: String,
    pub mime: String,
    pub bytes: std::sync::Arc<[u8]>,
}

/// The option a `<select>` shows after [`Context::select_option`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedOption {
    pub value: String,
    pub label: String,
}

/// The element [`Context::locate`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub r#ref: String,
    /// Whether another element also matches the selector.
    pub more: bool,
}

#[derive(Debug, Clone)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub revision: u64,
    /// For an element capture by an engine that measures it: how the
    /// image maps onto the element's frame.
    pub element: Option<ElementShot>,
    /// Renderer measurements of the viewport and captured rectangle.
    pub geometry: Option<CaptureGeometry>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureGeometry {
    pub viewport: [f64; 2],
    pub crop: [f64; 4],
    pub scale: f64,
}

/// How an element screenshot maps onto the element's frame. The image
/// shows the border box from its top left corner: image pixel `(x, y)` is
/// the border-box point `(x / scale, y / scale)` in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElementShot {
    /// Image-local x, y and button feedback (1 for pressed or recently clicked).
    pub pointer: Option<[f64; 3]>,
    /// Image pixels per CSS pixel.
    pub scale: f64,
    /// The content box inside the image, in image pixels: `[x, y, width,
    /// height]`.
    pub content: [f64; 4],
    /// The element's frame when it was captured: its ref, revision, size,
    /// borders, padding and transforms. Pass it as [`PointFrame::observed`].
    pub observation: u64,
}

/// A context's tabs against its cap on loaded tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub loaded_tabs: usize,
    pub unloaded_tabs: usize,
    /// `None` when the context has no cap.
    pub max_loaded_tabs: Option<usize>,
}

/// One process of a running engine ([`Engine::process_stats`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessStats {
    pub pid: u32,
    /// As the engine names it: `browser`, `renderer`, `GPU`, …
    pub kind: String,
    /// Percent of one core over the sample; `None` where the engine cannot
    /// tell.
    pub cpu_percent: Option<f64>,
    /// Proportional memory on Linux, where pages shared with other
    /// processes count in part; the physical footprint on macOS. `None`
    /// where the platform's figure is not read yet.
    pub memory_bytes: Option<u64>,
}

/// One tab's cost ([`Context::tab_stats`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabStats {
    pub loaded: bool,
    /// The JavaScript heap of the tab's renderer, which other tabs in the
    /// same process share. `None` for an unloaded tab.
    pub js_heap_used_bytes: Option<u64>,
    pub js_heap_total_bytes: Option<u64>,
}

/// A context's tabs across an engine sleep ([`Context::carry`]). It holds
/// passwords: kept in memory only, and not `Debug`.
#[derive(Clone, Default)]
pub struct Carried {
    /// Each tab, with the number its next ref counts on from.
    pub tabs: Vec<(TabId, TabInfo, u64)>,
    /// Explicit viewports to restore before their tabs load.
    pub viewports: Vec<(TabId, Viewport)>,
    /// Media overrides to restore before their tabs load.
    pub media: Vec<(TabId, MediaFeatures)>,
    /// Hosts whose self-signed certificates the context accepts.
    pub certificate_hosts: Vec<String>,
    /// Who may ask for a location, set before their pages load.
    pub location_permissions: Vec<SetupPermission>,
    /// Touch and user agent overrides to restore before their tabs load.
    pub devices: Vec<(TabId, DeviceEmulation)>,
    /// Networks other than the computer's own, in place before their tabs load.
    pub networks: Vec<(TabId, NetworkConditions)>,
    /// Test setup that still waits, to give to their pages before they load.
    pub setup: Vec<(TabId, test_setup::Setup)>,
    /// Request rules, in place before their tabs load.
    pub request_rules: Vec<(TabId, request_rules::Rules)>,
    /// What the tabs' password fields held: their addresses and titles can
    /// still show it.
    pub passwords: Vec<(TabId, passwords::Passwords)>,
    /// The number the next tab id counts on from.
    pub next_tab: u64,
    /// The context's cookies and site storage, so its logins survive.
    pub site_data: SiteData,
}

/// What a context's site data needs across an engine sleep beyond what the
/// engine keeps on disk, in the form of the engine that saved it; only that
/// engine reads it. It holds credentials: kept in memory only, and `Debug`
/// shows counts, not values.
#[derive(Clone, Default, PartialEq)]
pub struct SiteData {
    /// Every cookie, session cookies included, as the engine reports it.
    pub cookies: Vec<serde_json::Value>,
    /// Each unloaded tab's sessionStorage items, with the top-level origin
    /// they belong to: closing a page erases them.
    pub session_storage: Vec<(TabId, String, StorageItems)>,
    /// Unpartitioned cookies taken out while the engine slept
    /// ([`Engine::forget_cookies`]): the next engine deletes them from what
    /// it kept on disk before any tab loads.
    pub revoked: Vec<CookieKey>,
}

/// Web storage items, each key with its value.
pub type StorageItems = Vec<(String, String)>;

impl std::fmt::Debug for SiteData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteData")
            .field("cookies", &self.cookies.len())
            .field("session_storage_tabs", &self.session_storage.len())
            .field("revoked", &self.revoked.len())
            .finish()
    }
}

/// What signs a test user in to some origins ([`Context::save_sign_in`]).
/// It holds credentials: `Debug` shows counts, not values.
#[derive(Clone, Default, PartialEq)]
pub struct SignInState {
    /// The unpartitioned cookies the origins are sent.
    pub cookies: Vec<Cookie>,
    /// Each of the origins, with its localStorage items if it has any.
    pub local_storage: Vec<(String, StorageItems)>,
}

impl std::fmt::Debug for SignInState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignInState")
            .field("cookies", &self.cookies.len())
            .field("local_storage_origins", &self.local_storage.len())
            .finish()
    }
}

/// One cookie to copy into a context ([`Context::copy_cookies`]), in the
/// shape a WebKit cookie store exports it. It holds a credential: `Debug`
/// shows its name and domain, never its value.
#[derive(Clone, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// A leading dot includes subdomains; without one the cookie is
    /// host-only.
    pub domain: String,
    pub path: String,
    /// Whole seconds since the Unix epoch; `None` for a session cookie.
    pub expires: Option<i64>,
    pub secure: bool,
    pub http_only: bool,
    /// `None` when the cookie sets no `SameSite`.
    pub same_site: Option<SameSite>,
}

impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Cookie {
    pub fn key(&self) -> CookieKey {
        CookieKey::new(&self.name, &self.domain, &self.path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

/// What names an unpartitioned cookie in a context: a cookie written with
/// the same key replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CookieKey {
    pub name: String,
    /// Without a leading dot.
    pub domain: String,
    pub host_only: bool,
    pub path: String,
}

impl CookieKey {
    /// `domain` as in [`Cookie`]: a leading dot includes subdomains.
    pub fn new(name: &str, domain: &str, path: &str) -> Self {
        Self {
            name: name.to_owned(),
            domain: domain.trim_start_matches('.').to_owned(),
            host_only: !domain.starts_with('.'),
            path: path.to_owned(),
        }
    }

    /// The domain as in [`Cookie`].
    pub fn cookie_domain(&self) -> String {
        let dot = if self.host_only { "" } else { "." };
        format!("{dot}{}", self.domain)
    }
}

/// What a [`Context::copy_cookies`] left in the context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookieCopy {
    /// The keys of the cookies read back as they were written.
    pub copied: Vec<CookieKey>,
    /// The names of the others, in the order they were given.
    pub refused: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub url: String,
    pub title: String,
    pub revision: u64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// The tab whose page opened this one (a `target="_blank"` link or
    /// `window.open`); `None` for a tab a client opened.
    pub opener: Option<TabId>,
}

/// The OpenSearch description a page links to, both addresses as the page
/// gives them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct SearchLink {
    pub page: String,
    pub href: String,
}

impl SearchLink {
    /// A page script whose string result [`SearchLink::parse`] reads.
    pub const SCRIPT: &str = include_str!("search_link.js");

    pub fn parse(result: &str) -> Option<Self> {
        serde_json::from_str(result).ok()
    }
}

/// Console severity, coarsest first. Engines map their own kinds onto it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

/// One console message or uncaught exception, oldest first. `text` and
/// `url` (the script that logged it, when known) are page-controlled.
#[derive(Debug, Clone)]
pub struct ConsoleMessage {
    pub level: Level,
    pub text: String,
    pub url: Option<String>,
}

/// One request a tab made, in the order it started. `status` is unset until
/// the response headers arrive; `failure` is set when no response came
/// (DNS, refused connection, blocked, cancelled).
#[derive(Debug, Clone)]
pub struct NetworkRequest {
    /// Engine id, for [`Context::response_body`].
    pub id: String,
    pub method: String,
    pub url: String,
    /// Document, script, fetch, image and so on, as the engine names it.
    pub resource_type: String,
    pub status: Option<u16>,
    pub mime_type: Option<String>,
    pub failure: Option<String>,
    /// The script that started it, when one did and the engine knows which.
    pub script: Option<ScriptPosition>,
    /// For a WebSocket or an event stream: how many messages it had so far
    /// ([`Context::network_messages`]).
    pub messages: Option<u64>,
}

/// A point in what a tab recorded of its traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrafficPoint {
    /// Which record it is in. A tab whose record started over, and every
    /// other tab, has another.
    pub log: u32,
    /// Documents, requests and messages the record had seen by then.
    pub documents: u64,
    pub requests: u64,
    pub messages: u64,
}

/// [`Context::network_since`].
#[derive(Debug, Clone)]
pub struct Traffic {
    pub recorded: Recorded<NetworkRequest>,
    /// Where the record stands now; `None` on an engine that has no
    /// [`Capability::Traffic`].
    pub now: Option<TrafficPoint>,
    /// How many requests that belong in the list are no longer kept.
    pub dropped: u64,
    /// The tab's document changed since the point asked for.
    pub navigated: bool,
}

/// Traffic with the provenance and sequence needed for a site brief.
pub struct BriefTraffic {
    pub entries: Vec<BriefRequest>,
    /// Matched headers from retained exchanges, by request ID. The service
    /// uses these for redaction only, including for excluded resources.
    pub credential_headers: std::collections::HashMap<String, Vec<(String, String)>>,
    pub now: TrafficPoint,
    pub dropped: u64,
    pub missed_events: bool,
}

pub struct BriefRequest {
    pub request: NetworkRequest,
    /// The request's position in this tab's traffic log.
    pub number: u64,
    /// The document URL or HTTP Origin/Referer that identifies its sender.
    pub document_url: Option<String>,
    /// Whether a Document request navigated the tab's main frame.
    pub main_frame: bool,
}

/// The messages of one WebSocket or event stream, oldest first. Nothing in
/// it is redacted, as in [`RequestDetails`].
#[derive(Clone)]
pub struct Messages {
    pub url: String,
    pub entries: Vec<Message>,
    /// Messages no longer kept. With a point, zero when none of them came
    /// after it, and else all of the connection's.
    pub dropped: u64,
    pub open: bool,
    pub now: TrafficPoint,
    /// As [`Recorded::missed_events`].
    pub missed_events: bool,
}

#[derive(Clone)]
pub struct Message {
    /// The page sent it; else it came from the server.
    pub sent: bool,
    /// A server-sent event's name.
    pub event: Option<String>,
    /// The start of its text; `None` for a binary message.
    pub text: Option<String>,
    /// The whole message's size in bytes.
    pub size: u64,
}

/// What a tab recorded, oldest first.
#[derive(Debug, Clone)]
pub struct Recorded<T> {
    pub entries: Vec<T>,
    /// The engine dropped events at least once (it fell behind the browser),
    /// so entries may be missing or show a request as still in flight.
    pub missed_events: bool,
}

/// One request as the browser sent it and was answered, redirects included.
/// Nothing in it is redacted: it holds cookies, tokens and passwords, so
/// only the service may read it, and it has no `Debug`.
#[derive(Clone)]
pub struct RequestDetails {
    /// The request and each redirect it followed, oldest first.
    pub steps: Vec<RequestStep>,
    pub resource_type: String,
    pub mime_type: Option<String>,
    pub failure: Option<String>,
    /// The script that started it, when one did and the engine knows which.
    pub script: Option<ScriptPosition>,
    /// When it started, in Unix milliseconds.
    pub started_at_ms: Option<f64>,
    /// From the start to the last step's response headers.
    pub response_ms: Option<f64>,
    /// From the start to the end of the response body, or to the failure.
    pub finished_ms: Option<f64>,
    /// As [`Recorded::missed_events`].
    pub missed_events: bool,
}

#[derive(Clone, Default)]
pub struct RequestStep {
    pub method: String,
    pub url: String,
    pub request_headers: Vec<(String, String)>,
    pub body: Option<SentBody>,
    pub status: Option<u16>,
    pub response_headers: Vec<(String, String)>,
}

/// What a request sent as its body.
#[derive(Clone)]
pub struct SentBody {
    /// The start of the body. `None` when the engine has no bytes of it: it
    /// contains a file or a blob, or is too large to keep.
    pub bytes: Option<Vec<u8>>,
    /// The whole body's size, when known.
    pub size: Option<u64>,
    /// `bytes` is only the start.
    pub truncated: bool,
}

/// A place in a page's script. Line and column count from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPosition {
    pub url: String,
    pub function: String,
    pub line: u32,
    pub column: u32,
}

/// Which scripts [`Context::scripts`] returns, and whether with their source:
/// every script without it when neither field is set.
#[derive(Debug, Clone, Default)]
pub struct ScriptQuery {
    /// Only the script with this id.
    pub id: Option<String>,
    /// Only scripts whose source contains this text.
    pub contains: Option<String>,
}

/// The scripts of a tab's current page. Nothing in it is redacted, so only
/// the service may read it, and it has no `Debug`.
#[derive(Clone)]
pub struct PageScripts {
    /// The page's URL.
    pub url: String,
    pub scripts: Vec<Script>,
    /// Scripts the query asked for and the engine could not read: there was
    /// no time left, or their source is no longer kept.
    pub unread: usize,
}

#[derive(Clone)]
pub struct Script {
    /// The same on every read of the document, and never another script's.
    pub id: String,
    /// The document's for an inline script.
    pub url: String,
    /// The URL of the document it runs in: the page's, or a frame's.
    pub document: String,
    pub inline: bool,
    pub module: bool,
    /// Where the source starts in what `url` names, from 1. 1:1 for an
    /// inline script whose place is not known.
    pub line: u32,
    pub column: u32,
    /// In UTF-16 units. `None` when the source is no longer kept.
    pub size: Option<u64>,
    /// The source map the script names. It is never loaded.
    pub source_map: Option<String>,
    pub source: Option<String>,
}

/// A response body, cut to the requested size.
#[derive(Debug, Clone)]
pub struct ResponseBody {
    /// URL of the request the body answers.
    pub url: String,
    pub content: BodyContent,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub enum BodyContent {
    Text(String),
    Binary(Vec<u8>),
}

/// What a performance trace shows, in milliseconds. Times are relative to
/// the start of the trace, load timings to the main frame's last navigation
/// in it.
#[derive(Debug, Clone, Default)]
pub struct TraceSummary {
    pub duration_ms: f64,
    pub load: LoadTimings,
    /// Main-thread tasks over 50 ms, longest first, at most
    /// [`MAX_LONG_TASKS`].
    pub long_tasks: Vec<LongTask>,
    /// Where main-thread time went, largest first, at most
    /// [`MAX_CONTRIBUTORS`].
    pub contributors: Vec<Contributor>,
    /// The time from asking the browser to end the trace until it had the data
    /// ready, when that was at least as long as it waits for a process that
    /// never confirms the end.
    pub slow_end_ms: Option<f64>,
    /// The trace has no events of a page process that started during it: the
    /// trace ended before that process had joined.
    pub incomplete: bool,
    /// What the password fields held of each tab there was during the trace,
    /// for the service to hide in the rest: tabs can share a process. `None`
    /// when that is not known.
    pub passwords: Option<Vec<SecretValue>>,
}

pub const MAX_LONG_TASKS: usize = 10;
pub const MAX_CONTRIBUTORS: usize = 5;

/// Unset when the trace saw no navigation, or the page never got there.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadTimings {
    pub dom_content_loaded_ms: Option<f64>,
    pub load_ms: Option<f64>,
    pub first_contentful_paint_ms: Option<f64>,
    pub largest_contentful_paint_ms: Option<f64>,
}

/// One long task, named by the work that took most of it. `function` and
/// `url` are page-controlled.
#[derive(Debug, Clone, PartialEq)]
pub struct LongTask {
    pub start_ms: f64,
    pub duration_ms: f64,
    /// The engine's name for that work: a function call, script
    /// evaluation, layout and so on.
    pub activity: String,
    pub function: Option<String>,
    pub url: Option<String>,
}

/// Main-thread time of one kind of work, from one script when known.
#[derive(Debug, Clone, PartialEq)]
pub struct Contributor {
    pub activity: String,
    pub url: Option<String>,
    pub total_ms: f64,
}

/// A finished recording of a tab.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    /// From the start to the stop, or to where the size limit cut it.
    pub duration_ms: u64,
    pub frames: u64,
    /// The recording reached the engine's size limit and ends there.
    pub truncated: bool,
    /// The finished video file, the `out` its start was given.
    pub file: std::path::PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("unknown tab {0}")]
    UnknownTab(String),
    #[error("ref {0} belongs to a document that is gone; take a new snapshot")]
    StaleRef(String),
    /// [`EngineError::StaleRef`] from an input call that sent the page no
    /// input: the same call on a fresh ref repeats nothing. A plain
    /// `StaleRef` does not say that, since the page may have navigated after
    /// part of the input ran.
    #[error("ref {0} belongs to a document that is gone; take a new snapshot")]
    StaleBeforeInput(String),
    #[error("ref {0} was never issued for this tab")]
    UnknownRef(String),
    #[error("invalid selector {0}")]
    InvalidSelector(String),
    #[error("invalid element anchor")]
    InvalidAnchor,
    #[error("element {0} cannot be acted on: {1}")]
    NotInteractable(String, String),
    #[error("unknown request {0}, or its body is no longer kept")]
    UnknownRequest(String),
    #[error("since is from another tab or an earlier traffic log; call network for a new cursor")]
    UnknownCursor,
    #[error("navigation failed: {0}")]
    NavigationFailed(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("all {0} loaded tabs are in use; wait for a call to finish or close a tab")]
    OverBudget(usize),
    #[error("this engine does not support {0:?}")]
    Unsupported(Capability),
    /// The engine takes screenshots, but not this one: the page is too
    /// large, say. The text says why and names the limit.
    #[error("cannot take this screenshot: {0}")]
    CannotCapture(String),
    /// A resource that allows one user is in use, such as the browser's
    /// tracer or a tab's recording. The message never names who holds it.
    #[error("busy: {0}")]
    Busy(String),
    /// The browser process ended while this call needed it. Every tab of
    /// the context is gone.
    #[error("the browser crashed: {0}")]
    Crashed(String),
    /// The tab's page crashed, before the call or while it ran. The tab stays
    /// and shows no page until it loads one.
    #[error("the page crashed; navigate the tab to load a page")]
    PageCrashed,
    /// A hosted context has no live host, or the call never reached it.
    /// The call did not run.
    #[error("host unavailable: {0}")]
    HostUnavailable(String),
    /// A change was sent to the host and no answer came. It may have run.
    #[error("outcome unknown: {0}")]
    OutcomeUnknown(String),
    /// The page is at another revision than the caller named; nothing ran.
    #[error("stale revision: {0}")]
    StaleRevision(String),
    /// The tab sleeps and so has no page view to act in, or the app did not
    /// show it when asked. Nothing ran.
    #[error("tab {0} has no live view; take a snapshot to wake it, or select it")]
    ViewNotMounted(String),
    /// A [`Pointer`] on the element behind the ref was refused; the text
    /// says why and names the input path.
    #[error("pointer on {0} refused: {2}")]
    PointRefused(String, Refusal, String),
    /// A [`Pointer`] a finger cannot do, on a tab with touch on. No event
    /// was sent.
    #[error("touch is on in this tab, and {0}")]
    NeedsMouse(&'static str),
    /// A gesture that stopped part way, such as a drag whose page navigated
    /// to another document. It stopped after the event in flight and
    /// released the button; the text says why and names the input path.
    #[error("interrupted: {0}")]
    Interrupted(String),
    /// A modal dialog blocks the tab's page, so the call, a change or a
    /// read that needs the page, did not run: it fails at once instead of
    /// waiting for the dialog to close.
    #[error("a {} dialog is open", .0.kind.name())]
    DialogOpen(Dialog),
    /// The call opened a modal dialog, or one opened while it ran, and it
    /// stopped waiting. The change itself ran as far as the page let it; a
    /// reply it would have had is lost.
    #[error("the call opened a {} dialog", .0.kind.name())]
    DialogOpened(Dialog),
    /// [`Context::answer_dialog`] on a tab with no dialog open.
    #[error("tab {0} has no open dialog")]
    NoDialog(String),
    /// The browser is still being downloaded; the text says how far. The
    /// call did not run.
    #[error("{0}")]
    Installing(String),
    /// Downloading the browser failed, for the reason given. The call did
    /// not run; the next one tries the download again.
    #[error("installing the browser failed: {0}")]
    InstallFailed(String),
    /// A person took the tab before the call's change was sent
    /// ([`may_start`]). Nothing ran.
    #[error("{0}")]
    UnderHumanControl(String),
    #[error("engine: {0}")]
    Engine(String),
}

impl EngineError {
    /// This error, from a point where the call had sent the page no input.
    pub fn before_input(self) -> Self {
        match self {
            EngineError::StaleRef(r) => EngineError::StaleBeforeInput(r),
            e => e,
        }
    }
}

pub type Result<T> = std::result::Result<T, EngineError>;

tokio::task_local! {
    static RELOAD: std::cell::RefCell<Option<String>>;
}

/// Runs one operation and returns, with its output, the URL its tab was
/// loaded again at if the engine had unloaded it. The report belongs to
/// this operation alone, also when other tasks use the same tab.
pub async fn reporting_reload<F: Future>(op: F) -> (F::Output, Option<String>) {
    RELOAD
        .scope(std::cell::RefCell::new(None), async move {
            let out = op.await;
            (out, RELOAD.with(|r| r.take()))
        })
        .await
}

/// Engines call this when they load an unloaded tab again for the running
/// operation; it reaches the enclosing [`reporting_reload`], if any.
pub fn report_reload(url: String) {
    let _ = RELOAD.try_with(|r| *r.borrow_mut() = Some(url));
}

/// Whether an operation may still change its tab.
#[derive(Clone)]
pub struct StartCheck(Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>);

tokio::task_local! {
    static START: StartCheck;
}

/// Runs an operation whose page load, stop or close starts only if `check`
/// still passes when the engine is about to send it. An engine can wait
/// before that, as behind another call in the tab.
pub async fn checking_start<F: Future>(
    check: impl Fn() -> Result<()> + Send + Sync + 'static,
    op: F,
) -> F::Output {
    START.scope(StartCheck(Some(Arc::new(check))), op).await
}

impl StartCheck {
    /// The check of the running operation, for an engine that sends the
    /// change from another thread. It passes outside [`checking_start`].
    pub fn current() -> Self {
        START.try_with(Clone::clone).unwrap_or(Self(None))
    }

    pub fn run(&self) -> Result<()> {
        self.0.as_ref().map_or(Ok(()), |check| check())
    }
}

tokio::task_local! {
    static ACTING: Option<String>;
}

/// Runs an operation for the agent of `grant`, if it has one.
pub async fn acting_for<F: Future>(grant: Option<String>, op: F) -> F::Output {
    ACTING.scope(grant, op).await
}

/// The grant the running operation acts for. `None` outside [`acting_for`].
pub fn acting_grant() -> Option<String> {
    ACTING.try_with(Clone::clone).ok().flatten()
}

/// Engines call this right before they send a page load, a stop or a tab's
/// close, with nothing to wait for in between, and fail with its error.
pub fn may_start() -> Result<()> {
    StartCheck::current().run()
}

pub trait Engine: Send + Sync + 'static {
    type Context: Context;

    fn name(&self) -> &'static str {
        "unknown"
    }

    fn capabilities(&self) -> &'static [Capability];

    /// Engine-owned TCP listeners to hide from local dev-server discovery.
    /// The bundled Chromium uses a pipe, and WebKit is embedded.
    fn listening_ports(&self) -> &[u16] {
        &[]
    }

    /// A new isolated context in the running browser. Never starts another
    /// browser.
    fn create_context(&self) -> impl Future<Output = Result<Self::Context>> + Send;

    /// The browser process has ended (crashed or killed); this engine and
    /// its contexts can do nothing more. The service then starts another.
    fn exited(&self) -> bool {
        false
    }

    /// Ends the browser and waits until its process is gone; an engine that
    /// keeps site data on disk writes it out first. [`Engine::exited`] is
    /// true after. Does nothing for an engine without a process of its own.
    fn close(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Each of the browser's processes, with CPU sampled over about one
    /// second. Never starts a page or wakes a tab.
    fn process_stats(&self) -> impl Future<Output = Result<Vec<ProcessStats>>> + Send {
        async { Err(EngineError::Unsupported(Capability::Stats)) }
    }

    /// Takes the unpartitioned cookies under `keys` out of `data`, a
    /// context's site data this engine saved ([`Context::carry`]), as
    /// [`Context::delete_cookies`] takes them out of a running context.
    /// Does nothing for an engine whose site data holds no cookies.
    fn forget_cookies(data: &mut SiteData, keys: &[CookieKey]) {
        let _ = (data, keys);
    }
}

/// A tab gets a fresh revision on every committed main-frame document
/// navigation, including reloads, page-initiated navigations, history
/// restores from cache and restoring an unloaded tab. Same-document URL
/// changes keep the revision. Revisions are never reused within a tab.
pub trait Context: Send + Sync + 'static {
    fn observe_tabs(&self, _observer: TabObserver) {}

    fn set_app_requests(&self, _requests: Arc<dyn AppRequests>) {}

    /// Downloads that would be lost if the context slept.
    fn downloads_pending(&self) -> bool {
        false
    }

    /// Opens a tab, navigated to `url` when given (`about:blank` otherwise).
    fn open_tab(&self, url: Option<&str>) -> impl Future<Output = Result<TabId>> + Send;

    /// URL, title, revision and history availability of the current page.
    fn tab_info(&self, tab: &TabId) -> impl Future<Output = Result<TabInfo>> + Send;

    /// The context's open tabs, in the order they were opened.
    fn list_tabs(&self) -> impl Future<Output = Result<Vec<(TabId, TabInfo)>>> + Send;

    /// Closes the tab. Later calls with its id fail with
    /// [`EngineError::UnknownTab`]; the id is never reused.
    fn close_tab(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send;

    /// Navigates and waits for the load event. A new revision makes earlier
    /// refs stale.
    fn navigate(&self, tab: &TabId, url: &str) -> impl Future<Output = Result<()>> + Send;

    /// Sets the tab's viewport, or returns to automatic sizing with `None`.
    fn set_viewport(
        &self,
        tab: &TabId,
        viewport: Option<Viewport>,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, viewport);
        async { Err(EngineError::Unsupported(Capability::SetViewport)) }
    }

    /// Sets or clears the supplied media overrides on one tab.
    fn emulate_media(
        &self,
        tab: &TabId,
        features: MediaFeatures,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, features);
        async { Err(EngineError::Unsupported(Capability::EmulateMedia)) }
    }
    /// Changes or lists the rules for the tab's requests; the inner error is
    /// why a change was refused. They stay until removed, also when the tab
    /// unloads.
    fn change_request_rules(
        &self,
        tab: &TabId,
        change: request_rules::RuleChange,
    ) -> impl Future<Output = Result<std::result::Result<RequestRules, String>>> + Send {
        let _ = (tab, change);
        async { Err(EngineError::Unsupported(Capability::RequestRules)) }
    }

    /// Changes or lists the local hosts whose self-signed certificates the
    /// context accepts; the inner error is why a change was refused. They
    /// go with the context, and with what [`Context::carry`] takes from it.
    fn change_certificate_hosts(
        &self,
        change: certificate_hosts::CertificateHostChange,
    ) -> impl Future<Output = Result<std::result::Result<CertificateHosts, String>>> + Send {
        let _ = change;
        async { Err(EngineError::Unsupported(Capability::LocalCertificates)) }
    }

    /// Evaluate JavaScript in the tab's current page and await its result.
    /// Returns the document URL and a bounded outcome.
    fn run_page_script(
        &self,
        tab: &TabId,
        source: &str,
        timeout: Duration,
    ) -> impl Future<Output = Result<(String, PageScriptValue)>> + Send {
        let _ = (tab, source, timeout);
        async { Err(EngineError::Unsupported(Capability::RunPageScript)) }
    }

    /// Wait for cleanup after dropping a page script during takeover.
    fn wait_page_script_idle(&self, _tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Sets or clears the supplied touch and user agent overrides on one tab,
    /// after its `size` if one is given; no other call on the tab runs between.
    /// With touch on, [`Context::click`] taps and [`Context::pointer`] acts
    /// with one finger; one that needs a mouse fails with
    /// [`EngineError::NeedsMouse`].
    fn emulate_device(
        &self,
        tab: &TabId,
        size: Option<Viewport>,
        device: DeviceEmulation,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, size, device);
        async { Err(EngineError::Unsupported(Capability::EmulateDevice)) }
    }

    /// Puts the tab's page, its frames and their workers on `conditions`, in
    /// place of what they were on; no other tab. They stay until changed, also
    /// when the tab unloads, which this neither does nor undoes.
    fn emulate_network(
        &self,
        tab: &TabId,
        conditions: NetworkConditions,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, conditions);
        async { Err(EngineError::Unsupported(Capability::EmulateNetwork)) }
    }

    /// Changes or lists what waits for the tab's next documents, or sets a
    /// cookie in the context. The inner error is why a change was refused:
    /// it then changed nothing.
    fn change_setup(
        &self,
        tab: &TabId,
        change: test_setup::SetupChange,
    ) -> impl Future<Output = Result<std::result::Result<TestSetup, String>>> + Send {
        let _ = (tab, change);
        async { Err(EngineError::Unsupported(Capability::TestSetup)) }
    }

    /// Goes to the previous history entry and waits for the page.
    /// Fails with `NavigationFailed` if there is no previous entry.
    fn back(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::History)) }
    }

    /// Goes to the next history entry and waits for the page.
    /// Fails with `NavigationFailed` if there is no next entry.
    fn forward(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::History)) }
    }

    /// Reloads the current page and waits for the load event.
    fn reload(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::History)) }
    }

    /// Interrupts a pending load without waiting for the tab's operations.
    /// The navigation it stops fails with `NavigationFailed`, also when its
    /// page had committed but not finished loading: compare revisions to
    /// tell. Does nothing when there is no pending load.
    fn stop(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::History)) }
    }

    fn snapshot(&self, tab: &TabId) -> impl Future<Output = Result<PageSnapshot>> + Send;

    /// Like [`Context::snapshot`], but only the element behind `r` and what
    /// lies inside it, with that element's line at depth 0 (its children's,
    /// when it has no role of its own). Any ref of the tab works as the
    /// root, also one [`Context::locate`] or a pick issued for an element
    /// the snapshot does not name. A root the full snapshot hides gives an
    /// empty text. A ref from an older revision fails with
    /// [`EngineError::StaleRef`].
    fn snapshot_root(
        &self,
        tab: &TabId,
        r: &str,
    ) -> impl Future<Output = Result<PageSnapshot>> + Send {
        let _ = (tab, r);
        async { Err(EngineError::Unsupported(Capability::SnapshotRoot)) }
    }

    /// A snapshot for a test workspace that opted into revealed password values.
    fn snapshot_with_revealed_passwords(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> impl Future<Output = Result<PageSnapshot>> + Send {
        async move {
            match root {
                Some(r) => self.snapshot_root(tab, r).await,
                None => self.snapshot(tab).await,
            }
        }
    }

    /// [`Context::snapshot`], or [`Context::snapshot_root`] with a `root`, and
    /// the passwords that the engine hid inside any text of it. A later one can
    /// hide others. Empty for an engine that does not say.
    fn snapshot_and_hidden(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> impl Future<Output = Result<(PageSnapshot, Vec<String>)>> + Send {
        async move {
            let snapshot = match root {
                Some(r) => self.snapshot_root(tab, r).await,
                None => self.snapshot(tab).await,
            };
            Ok((snapshot?, Vec::new()))
        }
    }

    /// Clicks the element behind `r`. A ref from an older revision fails
    /// with [`EngineError::StaleRef`]; it is never re-resolved by role or name.
    fn click(&self, tab: &TabId, r: &str) -> impl Future<Output = Result<()>> + Send;

    /// Focuses the element behind `r` and inserts `text`.
    fn type_text(
        &self,
        tab: &TabId,
        r: &str,
        text: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Presses `key` with its modifiers in the focused element, after
    /// focusing the element behind `r` when given.
    fn press(
        &self,
        tab: &TabId,
        r: Option<&str>,
        key: &Chord,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, r, key);
        async { Err(EngineError::Unsupported(Capability::Press)) }
    }

    /// Presses `key` and leaves it down in the tab's focused element, so
    /// that keys pressed later see its modifier. The service never calls it
    /// for a key already held. Held keys stay down until [`Context::key_up`]
    /// or [`Context::release_keys`].
    fn key_down(&self, tab: &TabId, key: &HeldKey) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, key);
        async { Err(EngineError::Unsupported(Capability::KeyHold)) }
    }

    /// Releases a key [`Context::key_down`] left down.
    fn key_up(&self, tab: &TabId, key: &HeldKey) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, key);
        async { Err(EngineError::Unsupported(Capability::KeyHold)) }
    }

    /// Releases the pointer button [`Pointer::Down`] left down, where the
    /// pointer is, then every key held in the tab, the last pressed first,
    /// and leaves none held even when an event fails. A tab that is gone
    /// has none held.
    fn release_keys(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::KeyHold)) }
    }

    /// Shows the tab in the app window that hosts it, without activating
    /// the app, and returns once its view is mounted there.
    fn select_tab(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::SelectTab)) }
    }

    /// Focuses the text field behind `r`, selects all of it and replaces it
    /// with `text`; returns the value the field then holds, or an empty
    /// string for a password field, whose value never leaves the page. An
    /// element that takes no text fails with [`EngineError::NotInteractable`].
    fn fill(
        &self,
        tab: &TabId,
        r: &str,
        text: &str,
    ) -> impl Future<Output = Result<String>> + Send {
        let _ = (tab, r, text);
        async { Err(EngineError::Unsupported(Capability::Fill)) }
    }

    /// Resolves the password, username or email field behind `r` and
    /// remembers it, with the page's committed origin and document
    /// revision, under a fresh binding ([`LoginBinding`], which says which
    /// kind). An element that is none of those in the top document fails
    /// with [`EngineError::NotInteractable`]. For an
    /// engine that fills saved logins ([`Capability::FillLogin`]).
    fn bind_login(
        &self,
        tab: &TabId,
        r: &str,
    ) -> impl Future<Output = Result<LoginBinding>> + Send {
        let _ = (tab, r);
        async { Err(EngineError::Unsupported(Capability::FillLogin)) }
    }

    /// Fills the saved login `username` into the field `binding` names: its
    /// password, which this context never returns, into a password field,
    /// only the username into a username field. Fails with
    /// [`EngineError::StaleRef`], filling nothing, unless the tab, its
    /// origin and document revision are those the binding saw and the field
    /// is still connected. For an engine that fills saved logins
    /// ([`Capability::FillLogin`]).
    fn fill_login(
        &self,
        tab: &TabId,
        binding: &str,
        username: &str,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, binding, username);
        async { Err(EngineError::Unsupported(Capability::FillLogin)) }
    }

    /// Selects the option of the `<select>` behind `r` whose value is
    /// `option`, or else the first whose label is, with the page's `input`
    /// and `change` events; returns the option the select then shows. No
    /// such option, a disabled one or another element fails with
    /// [`EngineError::NotInteractable`].
    fn select_option(
        &self,
        tab: &TabId,
        r: &str,
        option: &str,
    ) -> impl Future<Output = Result<SelectedOption>> + Send {
        let _ = (tab, r, option);
        async { Err(EngineError::Unsupported(Capability::SelectOption)) }
    }

    /// Focuses `r` when given, then pastes `text` into the focused element:
    /// a cancelable `paste` event carrying `text`, then the text as typed
    /// input unless the page cancelled it. Never touches the system
    /// clipboard.
    fn paste(
        &self,
        tab: &TabId,
        r: Option<&str>,
        text: &str,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, r, text);
        async { Err(EngineError::Unsupported(Capability::Paste)) }
    }

    /// How [`Context::pointer`] input reaches the page, as replies and
    /// refusals name it: `cdp` (DevTools input events) or `native` (events
    /// a host app sends to its page view).
    fn input_path(&self) -> &'static str {
        "cdp"
    }

    /// Sets the file input behind `r` to `files`, in order, with the
    /// page's `input` and `change` events. An element that is not an
    /// enabled file input, or several files for one without `multiple`,
    /// fails with [`EngineError::NotInteractable`]. Never opens a path.
    fn upload(
        &self,
        tab: &TabId,
        r: &str,
        files: &[UploadFile],
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, r, files);
        async { Err(EngineError::Unsupported(Capability::Upload)) }
    }

    /// Sends `pointer` to points in the element behind `r`, placed by
    /// `frame`, reading the element's geometry at dispatch. A point it
    /// cannot reach fails with [`EngineError::PointRefused`] before any
    /// event.
    fn pointer(
        &self,
        tab: &TabId,
        r: &str,
        pointer: &Pointer,
        frame: PointFrame,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, r, pointer, frame);
        async { Err(EngineError::Unsupported(Capability::Pointer)) }
    }

    /// Sends a person's `input` to the tab's viewport once ([`Driven`]).
    /// Popups open as the page has them; text sent to a focused date or
    /// time field goes in key by key, as such a field ignores inserted text.
    fn drive(
        &self,
        tab: &TabId,
        input: &DriveInput,
    ) -> impl Future<Output = Result<Driven>> + Send {
        let _ = (tab, input);
        async { Err(EngineError::Unsupported(Capability::Drive)) }
    }

    /// [`Context::drive`] for what the service sends to close what a person
    /// left open in a tab: an empty composition, a release outside the page or
    /// the tab's own density. It can come after the person went on to another
    /// tab, so it does not count as their input.
    fn undo(&self, tab: &TabId, input: &DriveInput) -> impl Future<Output = Result<Driven>> + Send {
        self.drive(tab, input)
    }

    /// [`Context::drive`] for a client that shows popups itself (#15): a
    /// press, release or arrow key that would open a `<select>`'s menu or a
    /// color picker keeps it closed and answers [`Driven::Popup`]; one that
    /// would open a date or time picker keeps it closed too. Only during
    /// that input: other input, an agent's included, opens them as before.
    /// An engine whose frames show its popups drives as [`Context::drive`].
    fn drive_popups(
        &self,
        tab: &TabId,
        input: &DriveInput,
    ) -> impl Future<Output = Result<Driven>> + Send {
        self.drive(tab, input)
    }

    /// [`Context::drive`], or with `popups` [`Context::drive_popups`], for an
    /// input that `press` tells more about. An engine without
    /// [`Capability::DrivePress`] presses plainly, and refuses the middle button.
    fn drive_press(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> impl Future<Output = Result<Driven>> + Send {
        async move {
            match (press.middle, popups) {
                (true, _) => Err(EngineError::Unsupported(Capability::Drive)),
                (_, true) => self.drive_popups(tab, input).await,
                (_, false) => self.drive(tab, input).await,
            }
        }
    }

    /// Starts the tab's frame stream: a frame each time the page paints.
    /// One stream per tab at a time; it may refuse with
    /// [`EngineError::Busy`] while something else streams the tab. Frames
    /// follow the tab's density ([`DriveInput::Scale`]).
    fn frames(&self, tab: &TabId) -> impl Future<Output = Result<FrameStream>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Drive)) }
    }

    /// A count that rises each time the tab looks different, once for how it
    /// looks at the start: a watcher of a still page needs no screenshots
    /// meanwhile, and one it takes does not raise the count. It can miss a
    /// change too slight for a JPEG. Each rise costs an encoded frame, so drop
    /// it while the page keeps changing. It leaves the tab free for
    /// [`Context::frames`] and a recording.
    fn changes(&self, tab: &TabId) -> impl Future<Output = Result<Changes>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Drive)) }
    }

    /// The tab's viewport size in CSS pixels.
    fn viewport(&self, tab: &TabId) -> impl Future<Output = Result<[f64; 2]>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Drive)) }
    }

    /// The modal dialog open in the tab, if any. A context whose engine
    /// declares no [`Capability::Dialogs`] has none.
    fn dialog(&self, tab: &TabId) -> impl Future<Output = Result<Option<Dialog>>> + Send {
        let _ = tab;
        async { Ok(None) }
    }

    /// Whether the tab is loading another document that has not replaced its
    /// page yet. An engine that does not know says it is not.
    fn opening(&self, tab: &TabId) -> impl Future<Output = Result<bool>> + Send {
        let _ = tab;
        async { Ok(false) }
    }

    /// Whether the tab loads: another document, as [`Context::opening`], or
    /// the one it shows until that has finished. An engine that does not
    /// know says what [`Context::opening`] says.
    fn loading(&self, tab: &TabId) -> impl Future<Output = Result<bool>> + Send {
        self.opening(tab)
    }

    /// Whether the tab's page crashed and the tab has loaded none since: calls
    /// that need the page then fail with [`EngineError::PageCrashed`]. An
    /// engine that does not know says it did not.
    fn crashed(&self, tab: &TabId) -> impl Future<Output = Result<bool>> + Send {
        let _ = tab;
        async { Ok(false) }
    }

    /// Whether a page opened the tab for a press or key that asks for a tab
    /// behind the shown one: with [`Press::platform`] or the middle button,
    /// and without Shift. An engine that does not know says it did not.
    fn opened_behind(&self, tab: &TabId) -> impl Future<Output = Result<bool>> + Send {
        let _ = tab;
        async { Ok(false) }
    }

    /// The open dialog and its identity for a watched-tab driver.
    fn identified_dialog(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<Option<(u64, Dialog)>>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Dialogs)) }
    }

    /// Answers only the observed dialog. A closed or replaced dialog is
    /// [`EngineError::NoDialog`].
    fn answer_identified_dialog(
        &self,
        tab: &TabId,
        id: u64,
        accept: bool,
        text: Option<&str>,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, id, accept, text);
        async { Err(EngineError::Unsupported(Capability::Dialogs)) }
    }

    /// Accepts or dismisses the tab's open dialog; `text` answers a prompt
    /// and is ignored by the other kinds. Accepting a prompt without `text`
    /// answers the default text the prompt shows. Fails with
    /// [`EngineError::NoDialog`] when none is open. Returns once the page
    /// has the answer and the dialog is gone from [`Context::dialog`].
    fn answer_dialog(
        &self,
        tab: &TabId,
        accept: bool,
        text: Option<&str>,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, accept, text);
        async { Err(EngineError::Unsupported(Capability::Dialogs)) }
    }

    /// PNG of `area` of the tab, in CSS pixels at the device scale. Fails
    /// with a retryable engine error when the page commits a new revision
    /// during the capture, so the PNG never claims the wrong revision.
    fn screenshot(
        &self,
        tab: &TabId,
        area: &Area,
    ) -> impl Future<Output = Result<Screenshot>> + Send;

    /// The viewport as the person watching the tab sees it, with their note
    /// markers. [`Context::screenshot`] leaves those out.
    fn watch_frame(&self, tab: &TabId) -> impl Future<Output = Result<Screenshot>> + Send {
        self.screenshot(tab, &Area::Viewport)
    }

    /// Capture the viewport when the note's element is gone. Engines can
    /// measure framing here without slowing down ordinary screenshots.
    fn note_viewport(&self, tab: &TabId) -> impl Future<Output = Result<Screenshot>> + Send {
        self.screenshot(tab, &Area::Viewport)
    }

    /// Console messages and uncaught exceptions the tab recorded since it
    /// opened; the engine keeps only the most recent ones.
    fn console(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<Recorded<ConsoleMessage>>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Console)) }
    }

    /// Requests the tab made since it opened; the engine keeps only the
    /// most recent ones.
    fn network(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<Recorded<NetworkRequest>>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Network)) }
    }

    /// Unloads every tab that no call has used for `idle` and that no call
    /// is using now, to free its memory. A tab that got input (a click,
    /// pointer, typing, a key, an upload) since its last navigation is
    /// spared until it navigates again. An unloaded tab keeps its id, URL,
    /// title, recorded console and network entries, and its ref counter;
    /// its page state (form input, scroll, script state, history) is gone.
    /// The next operation that needs its page loads it again (blank for a
    /// navigation); refs from before are stale. Returns the unloaded tabs.
    fn unload_idle(&self, idle: Duration) -> impl Future<Output = Result<Vec<TabId>>> + Send {
        let _ = idle;
        async { Ok(Vec::new()) }
    }

    /// Freezes every loaded tab that no call has used for `idle` and that no
    /// call is using now, so its page stops running timers, animation
    /// frames and scripts; a tab that records, traces, picks, holds keys
    /// down or shows a dialog stays awake. A frozen tab keeps its page
    /// state, and the next operation that needs its page wakes it first.
    /// Returns the tabs it froze.
    fn freeze_idle(&self, idle: Duration) -> impl Future<Output = Result<Vec<TabId>>> + Send {
        let _ = idle;
        async { Ok(Vec::new()) }
    }

    /// Wakes the tab if [`Context::freeze_idle`] froze it, for work that
    /// needs the page running without a call on it (a workflow's sleep, a
    /// person taking over). Does nothing for an unloaded or awake tab.
    fn wake(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Ok(()) }
    }

    /// What this context hands to a context of the next engine when its
    /// engine sleeps ([`Context::adopt_unloaded`]): its tabs and its
    /// [`SiteData`]. Fails rather than leave out site data it could not
    /// read. For an engine that can unload tabs ([`Capability::Budget`]).
    fn carry(&self) -> impl Future<Output = Result<Carried>> + Send {
        async { Err(EngineError::Unsupported(Capability::Budget)) }
    }

    /// Registers the tabs [`Context::carry`] took from a context of an
    /// engine that has since exited as unloaded tabs of this new context,
    /// under their old ids, with the URL, title and revision they had.
    /// Neither tab ids nor a tab's ref numbers are handed out again, those
    /// of tabs closed before the exit included. Their recorded console and
    /// network entries start empty; the first operation that needs a page
    /// loads it again, as for any unloaded tab. The carried site data is in
    /// place before any of them loads. For an engine that can unload tabs
    /// ([`Capability::Budget`]).
    fn adopt_unloaded(&self, carried: Carried) -> impl Future<Output = Result<()>> + Send {
        let _ = carried;
        async { Err(EngineError::Unsupported(Capability::Budget)) }
    }

    /// Writes `cookies` into the context, unpartitioned, then reads its
    /// cookies back. A cookie counts as copied only when the one read back
    /// under its key equals it: value, domain, host-only flag, path,
    /// Secure, HttpOnly, SameSite, whether it is a session cookie and, for
    /// a persistent one, its expiry to the second. Any other counts as
    /// refused, also one whose write the context took but whose earlier
    /// cookie stayed. Each is written and compared in the form the engine
    /// stores (Chromium: a lowercase domain, an empty path as `/`, an
    /// expiry over 400 days away as that cap). A refused cookie the write
    /// left under a key the context did not have before is deleted again.
    /// For an engine that copies cookies
    /// ([`Capability::SiteCookies`]).
    fn copy_cookies(&self, cookies: &[Cookie]) -> impl Future<Output = Result<CookieCopy>> + Send {
        let _ = cookies;
        async { Err(EngineError::Unsupported(Capability::SiteCookies)) }
    }

    /// Deletes the context's unpartitioned cookies under `keys`, whatever
    /// their value now, and fails when one is still there after. For an
    /// engine that copies cookies
    /// ([`Capability::SiteCookies`]).
    fn delete_cookies(&self, keys: &[CookieKey]) -> impl Future<Output = Result<()>> + Send {
        let _ = keys;
        async { Err(EngineError::Unsupported(Capability::SiteCookies)) }
    }

    /// Reads what signs the context in to `origins`, each as a page's
    /// `location.origin` has it: the unpartitioned cookies they are sent
    /// and their localStorage. No request reaches them. For an engine with
    /// [`Capability::TestSignIn`].
    fn save_sign_in(&self, origins: &[String]) -> impl Future<Output = Result<SignInState>> + Send {
        let _ = origins;
        async { Err(EngineError::Unsupported(Capability::TestSignIn)) }
    }

    /// Writes what [`Context::save_sign_in`] read into a context without
    /// tabs, cookies or localStorage of its origins, all of it or nothing.
    /// The inner error says why not; nothing of it is left then. After any
    /// other error the context may hold a part of it. The caller opens no
    /// tab and saves nothing meanwhile. For an engine with
    /// [`Capability::TestSignIn`].
    fn restore_sign_in(
        &self,
        state: &SignInState,
    ) -> impl Future<Output = Result<std::result::Result<(), String>>> + Send {
        let _ = state;
        async { Err(EngineError::Unsupported(Capability::TestSignIn)) }
    }

    /// Caps how many of the context's tabs are loaded at once (`None`: no
    /// cap). Opening a tab, or loading an unloaded one again, past the cap
    /// first unloads the tabs no call is using, least recently used first,
    /// as [`Context::unload_idle`] does; when every loaded tab stays in use it
    /// fails with [`EngineError::OverBudget`]. Lowering the cap unloads
    /// nothing until the next load.
    fn set_max_loaded_tabs(&self, max: Option<usize>) -> Result<()> {
        let _ = max;
        Err(EngineError::Unsupported(Capability::Budget))
    }

    /// A new receiver of the context's tab events from now on. Sending
    /// never waits for a receiver: one that falls more than
    /// [`EVENT_BUFFER`] events behind gets `Lagged` and resumes with the
    /// newest. The channel closes with the context.
    fn events(&self) -> Result<tokio::sync::broadcast::Receiver<TabEvent>> {
        Err(EngineError::Unsupported(Capability::Events))
    }

    /// Starts picking on the tab: the page shows a hover highlight, a click
    /// picks the element under the pointer and Escape cancels. The engine
    /// keeps a person's presses from the page and its frames meanwhile, and
    /// asks the overlay what is at the click. The result arrives as one
    /// [`TabEventKind::Picked`] or [`TabEventKind::PickCancelled`]; the
    /// overlay leaves nothing behind either way. Closing the tab ends a
    /// pending pick without a result event. Fails with [`EngineError::Busy`]
    /// while a pick runs on the tab.
    fn pick_start(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Pick)) }
    }

    /// The same for a session that shows revealed passwords, for an engine that
    /// would hide them in the anchor of the picked element.
    fn pick_start_with_revealed_passwords(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<()>> + Send {
        self.pick_start(tab)
    }

    /// Ends the tab's pick like Escape does; does nothing when none runs.
    fn pick_cancel(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Pick)) }
    }

    /// Whether a pick ([`Context::pick_start`]) runs on the tab now, for a
    /// caller that may have missed its end event. Unsupported by default, so
    /// a context that does not answer never reads as "no pick runs".
    fn picking(&self, tab: &TabId) -> impl Future<Output = Result<bool>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Pick)) }
    }

    /// Whether the picker issued this exact ref for the tab's current
    /// revision. Operations that use the ref check the element's current
    /// connection and geometry as needed.
    fn has_picked_ref(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> impl Future<Output = Result<bool>> + Send {
        let _ = (tab, reference, revision);
        async { Ok(false) }
    }

    /// The DOM anchor the picker recorded for this ref at the tab's current
    /// revision ([`anchor_expression`]); `None` when it has none.
    fn picked_anchor(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> impl Future<Output = Result<Option<String>>> + Send {
        let _ = (tab, reference, revision);
        async { Ok(None) }
    }

    /// The element `anchor` names in the tab's current document, as a ref
    /// in the same series as snapshot refs; `None` when nothing matches or
    /// several elements do.
    fn find_anchor(
        &self,
        tab: &TabId,
        anchor: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send {
        let _ = (tab, anchor);
        async { Err(EngineError::Unsupported(Capability::Anchor)) }
    }

    /// Resolves an anchor only if its tag, text and context matched exactly
    /// one element at pick time and match exactly one now.
    fn lookup_anchor(
        &self,
        tab: &TabId,
        anchor: &str,
    ) -> impl Future<Output = Result<AnchorMatch>> + Send {
        let _ = (tab, anchor);
        async { Err(EngineError::Unsupported(Capability::AnchorLookup)) }
    }

    /// Replaces one grant's overlay using refs from the supplied revision.
    fn set_overlay(
        &self,
        tab: &TabId,
        layer: &str,
        revision: u64,
        items: &[OverlayItem],
    ) -> impl Future<Output = Result<OverlayPlacement>> + Send {
        let _ = (tab, layer, revision, items);
        async { Err(EngineError::Unsupported(Capability::Overlay)) }
    }

    /// Clears one grant's overlay, regardless of the current revision.
    fn clear_overlay(&self, tab: &TabId, layer: &str) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, layer);
        async { Err(EngineError::Unsupported(Capability::Overlay)) }
    }

    /// Replaces the tab's markers and reports which live anchors got a badge.
    /// The refs belong to `revision`. An empty set clears any document.
    fn set_markers(
        &self,
        tab: &TabId,
        revision: Option<u64>,
        markers: &[MarkerTarget],
    ) -> impl Future<Output = Result<MarkerPlacement>> + Send {
        let _ = (tab, revision, markers);
        async { Err(EngineError::Unsupported(Capability::Markers)) }
    }

    /// [`Context::set_markers`] for a tab's notes. With `unresolved`, one of
    /// them has no marker as its element is not in the page. An engine that
    /// can tell sends [`TabEventKind::NoteAnchorLost`] when it may be there.
    fn set_note_markers(
        &self,
        tab: &TabId,
        revision: Option<u64>,
        markers: &[MarkerTarget],
        unresolved: bool,
    ) -> impl Future<Output = Result<MarkerPlacement>> + Send {
        let _ = unresolved;
        self.set_markers(tab, revision, markers)
    }

    /// The context's loaded and unloaded tabs and its cap.
    fn usage(&self) -> impl Future<Output = Result<Usage>> + Send {
        async { Err(EngineError::Unsupported(Capability::Budget)) }
    }

    /// Every tab with its heap, in the order they were opened. Reads loaded
    /// tabs as they are: it neither loads, wakes nor counts as a use.
    fn tab_stats(&self) -> impl Future<Output = Result<Vec<(TabId, TabStats)>>> + Send {
        async { Err(EngineError::Unsupported(Capability::Stats)) }
    }

    /// The first element in the tab's current document that matches the CSS
    /// `selector`, as a ref in the same series as snapshot refs (an element
    /// a snapshot already named keeps its ref), and whether another element
    /// matches too. `None` when nothing matches;
    /// [`EngineError::InvalidSelector`] when the selector does not parse.
    fn locate(
        &self,
        tab: &TabId,
        selector: &str,
    ) -> impl Future<Output = Result<Option<Located>>> + Send {
        let _ = (tab, selector);
        async { Err(EngineError::Unsupported(Capability::Locate)) }
    }

    /// Whether the element behind `r` is visible: attached, with a size,
    /// and not hidden by CSS. Being covered by another element or scrolled
    /// out of view still counts as visible.
    fn is_visible(&self, tab: &TabId, r: &str) -> impl Future<Output = Result<bool>> + Send {
        let _ = (tab, r);
        async { Err(EngineError::Unsupported(Capability::Locate)) }
    }

    /// The label, a short slice of text and the test id of the element
    /// behind `r`, so an audit event can name it beyond its role and name.
    fn describe(&self, tab: &TabId, r: &str) -> impl Future<Output = Result<Described>> + Send {
        let _ = (tab, r);
        async { Err(EngineError::Unsupported(Capability::Describe)) }
    }

    /// The origin of the frame document that the element behind `r` is in,
    /// or none for one in the page's own document. Engines whose refs name
    /// no element in a frame answer none.
    fn frame_of(
        &self,
        tab: &TabId,
        r: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send {
        let _ = (tab, r);
        async { Ok(None) }
    }

    /// The markup of `target` and the selectors that find it. `None` when a
    /// selector matches nothing; [`EngineError::InvalidSelector`] when it does
    /// not parse. Reads only, out of reach of the page's scripts.
    fn inspect(
        &self,
        tab: &TabId,
        target: &InspectTarget,
        options: &InspectOptions,
    ) -> impl Future<Output = Result<Option<Inspected>>> + Send {
        let _ = (tab, target, options);
        async { Err(EngineError::Unsupported(Capability::Inspect)) }
    }

    /// Checks the page and its frames for elements without an accessible
    /// name. Its refs are the tab's, as a snapshot's are; it only reads.
    fn check_accessibility(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<AccessibilityReport>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Accessibility)) }
    }

    /// Counts a selector on an already loaded document without waking or
    /// reloading it. `None` if no document can be read in place.
    fn live_selector_count(
        &self,
        tab: &TabId,
        selector: &str,
        origin: &str,
    ) -> impl Future<Output = Result<Option<u32>>> + Send {
        let _ = (tab, selector, origin);
        async { Err(EngineError::Unsupported(Capability::Inspect)) }
    }

    /// Pins an already awake tab for a group of reads. While the guard lives
    /// idle maintenance cannot freeze or unload it. An asleep tab stays asleep.
    fn hold_live_tab(
        &self,
        tab: &TabId,
    ) -> impl Future<Output = Result<Option<Box<dyn Send>>>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Traffic)) }
    }

    /// Makes every ref issued for the tab so far stale, as a navigation
    /// would, while the page stays as it is. Refs issued afterwards are new
    /// numbers, so an old ref never names another element.
    fn forget_refs(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Takeover)) }
    }

    /// Whether the tab is still there, once a close of it that is under way
    /// settled: [`EngineError::UnknownTab`] if not. A call that failed asks, to
    /// tell a closed tab from another fault. An engine that cannot say answers
    /// [`EngineError::Unsupported`].
    fn still_open(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Open)) }
    }

    /// Body of a finished response, at most `max_bytes` of it.
    fn response_body(
        &self,
        tab: &TabId,
        request: &str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<ResponseBody>> + Send {
        let _ = (tab, request, max_bytes);
        async { Err(EngineError::Unsupported(Capability::Network)) }
    }

    /// What request `request` (an id from [`Context::network`]) sent and got
    /// back. Needs no page: it answers for an unloaded tab as well.
    fn request_details(
        &self,
        tab: &TabId,
        request: &str,
    ) -> impl Future<Output = Result<RequestDetails>> + Send {
        let _ = (tab, request);
        async { Err(EngineError::Unsupported(Capability::RequestDetails)) }
    }

    /// The scripts of the tab's page that `query` asks for. It neither
    /// pauses the page nor sends a request, and stops reading at `until`.
    fn scripts(
        &self,
        tab: &TabId,
        query: &ScriptQuery,
        until: std::time::Instant,
    ) -> impl Future<Output = Result<PageScripts>> + Send {
        let _ = (tab, query, until);
        async { Err(EngineError::Unsupported(Capability::Scripts)) }
    }

    /// Where the tab's record of its traffic stands now. Needs no page, as
    /// the next two.
    fn traffic_point(&self, tab: &TabId) -> impl Future<Output = Result<TrafficPoint>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::Traffic)) }
    }

    /// [`Context::network`], only what started after `since` and the
    /// WebSockets and event streams that had messages after it. A point of
    /// another record ([`TrafficPoint::log`]) is the caller's to refuse.
    fn network_since(
        &self,
        tab: &TabId,
        since: Option<TrafficPoint>,
    ) -> impl Future<Output = Result<Traffic>> + Send {
        async move {
            if since.is_some() {
                return Err(EngineError::Unsupported(Capability::Traffic));
            }
            Ok(Traffic {
                recorded: self.network(tab).await?,
                now: None,
                dropped: 0,
                navigated: false,
            })
        }
    }

    fn brief_traffic(
        &self,
        tab: &TabId,
        credential_header: fn(&str) -> bool,
    ) -> impl Future<Output = Result<BriefTraffic>> + Send {
        let _ = (tab, credential_header);
        async { Err(EngineError::Unsupported(Capability::Traffic)) }
    }

    /// The messages of the WebSocket or event stream `request` (an id from
    /// [`Context::network`]), only those after `since` if given.
    fn network_messages(
        &self,
        tab: &TabId,
        request: &str,
        since: Option<TrafficPoint>,
    ) -> impl Future<Output = Result<Messages>> + Send {
        let _ = (tab, request, since);
        async { Err(EngineError::Unsupported(Capability::Traffic)) }
    }

    /// `texts` about the tab as clients may see them, in order, from an app
    /// that keeps what the tab's password fields held: [`Context::typed_passwords`]
    /// does not tell those. `None` from every other engine. Waits for no page
    /// and never loads a tab.
    fn hidden_by_app(
        &self,
        tab: &TabId,
        texts: &[ShownText],
    ) -> impl Future<Output = Result<Option<Vec<String>>>> + Send {
        let _ = (tab, texts);
        async { Ok(None) }
    }

    /// The values the tab's password fields held since it opened, for the
    /// service to hide in what it shows of the tab's traffic, address, title
    /// and console, and in the journal. Empty for an engine that does not
    /// follow them. Never loads a tab.
    fn typed_passwords(&self, tab: &TabId) -> impl Future<Output = Result<Vec<String>>> + Send {
        let _ = tab;
        async { Ok(Vec::new()) }
    }

    /// Starts a performance trace of the tab. An engine may run only one
    /// trace at a time across all contexts; another start then fails with
    /// [`EngineError::Busy`] until that trace stops or its tab closes.
    fn trace_start(&self, tab: &TabId) -> impl Future<Output = Result<()>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::ChromiumTrace)) }
    }

    /// Stops the tab's trace, writes the raw trace to the new file `out`
    /// and returns its summary. The file holds only the processes of the
    /// tab's frames, never another context's (a renderer the tab shares with
    /// a same-site tab of its own context is kept whole).
    fn trace_stop(
        &self,
        tab: &TabId,
        out: &Path,
    ) -> impl Future<Output = Result<TraceSummary>> + Send {
        let _ = (tab, out);
        async { Err(EngineError::Unsupported(Capability::ChromiumTrace)) }
    }

    /// Starts recording the tab as a video into the new file `out`; the
    /// file appears there once the recording stops. One recording per tab:
    /// another start fails with [`EngineError::Busy`]. Closing the tab
    /// discards its recording.
    fn record_start(&self, tab: &TabId, out: &Path) -> impl Future<Output = Result<()>> + Send {
        let _ = (tab, out);
        async { Err(EngineError::Unsupported(Capability::ChromiumRecord)) }
    }

    /// Stops the tab's recording and finishes its file.
    fn record_stop(&self, tab: &TabId) -> impl Future<Output = Result<Recording>> + Send {
        let _ = tab;
        async { Err(EngineError::Unsupported(Capability::ChromiumRecord)) }
    }
}

#[cfg(test)]
mod tests {
    use super::{report_reload, reporting_reload};

    /// Two operations in flight at once: each gets only its own reload,
    /// whichever finishes first (OCR finding on #633).
    #[test]
    fn a_long_download_name_keeps_its_extension() {
        use super::{MAX_NAME, download_name};
        let name = download_name(&format!("{}.tar.gz", "ä".repeat(150)));
        assert!(name.len() <= MAX_NAME && name.ends_with("ä.gz"), "{name}");
        assert_eq!(download_name("../\u{202e}a.txt. "), "..a.txt");
        assert_eq!(download_name(&"a".repeat(300)), "a".repeat(MAX_NAME));
        assert_eq!(download_name(" . "), "download");
    }

    #[tokio::test]
    async fn a_reload_is_reported_to_the_operation_that_did_it() {
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let reloading = tokio::spawn(reporting_reload(async move {
            report_reload("http://a/".into());
            wait.await.unwrap();
        }));
        let (_, other) = reporting_reload(async {
            tokio::task::yield_now().await;
        })
        .await;
        go.send(()).unwrap();
        let (_, own) = reloading.await.unwrap();
        assert_eq!(other, None);
        assert_eq!(own.as_deref(), Some("http://a/"));
        // Outside any operation, a report goes nowhere.
        report_reload("http://b/".into());
    }
}
