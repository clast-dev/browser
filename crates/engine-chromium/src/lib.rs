//! Chromium implementation of the engine interface: one pinned
//! `chrome-headless-shell` over a CDP pipe, one browser context per workspace.

mod accessibility;
mod cdp;
mod certificates;
mod download;
mod element_box;
mod events;
mod evidence;
mod file_activity;
mod frames;
mod keys;
mod lost_load;
use clast_browser_movie as movie;
mod navigation;
mod note_watch;
mod overlay;
mod page_script;
mod pick;
mod pointer;
pub use pointer::{Mouse, Placed};
mod network_conditions;
mod recording;
mod release;
mod request_rules;
mod scratch;
mod scripts;
mod service_workers;
mod sign_in_state;
mod site_data;
mod snapshot;
mod stats;
pub use stats::memory as process_memory;
mod test_setup;
mod touch;
mod trace;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use clast_browser_engine::certificate_hosts::CertificateHostChange;
use clast_browser_engine::drive_script::{COPY_SELECTION, CURSOR_AT};
use clast_browser_engine::geometry::{Frame, script};
use clast_browser_engine::hidden::Hidden;
use clast_browser_engine::request_rules::{RuleChange, Rules};
use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::test_setup::{Place, in_place};
use clast_browser_engine::{
    AccessibilityReport, AnchorMatch, Area, BodyContent, Capability, Carried, CertificateHosts,
    Changes, Chord, CloseReason, ColorScheme, ConsoleMessage, Context, Cookie, CookieCopy,
    CookieKey, Described, DeviceEmulation, Dialog, DialogKind, DriveInput, Driven, ElementShot,
    Engine, EngineError, FrameStream, HeldKey, InspectOptions, InspectTarget, Inspected,
    InspectedPlace, Located, MediaFeatures, Messages, NetworkConditions, NetworkRequest,
    PageScripts, PageSnapshot, PickedRefs, PointFrame, Pointer, Press, Recorded, Recording,
    ReducedMotion, RequestDetails, RequestRules, ResponseBody, Result, Screenshot, ScriptQuery,
    SearchLink, SelectedOption, SetupItem, SignInState, SiteData, StreamFrame, TabEvent,
    TabEventKind, TabId, TabInfo, TabLifecycle, TabLifecycleEvent, TabObserver, TabStats,
    TestSetup, Touch, TraceSummary, Traffic, TrafficPoint, UploadFile, Usage, UserAgent, Viewport,
    anchor_expression, describe_expression, from_page_json, inspect_expression, parse_inspected,
};
use clast_browser_engine::{CONTROL, META, SHIFT};
use clast_browser_engine::{MAX_SETUP_ITEMS, PermissionState, SetupPermission};
use clast_browser_engine::{passwords, popup};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard};

pub use download::{
    CHROME_VERSION, HeldChrome, UpdateOutcome, default_cache_dir, ensure_chrome, hold_chrome,
    hold_chrome_at, hold_chrome_reporting, update_chrome,
};

enum LocateMatch<T> {
    Found(T),
    Ambiguous,
    Missing,
}

impl LocateMatch<Located> {
    fn located(self) -> Option<Located> {
        match self {
            Self::Found(located) => Some(located),
            Self::Ambiguous | Self::Missing => None,
        }
    }
}

/// What [`Engine::name`] reports for Chromium, before one runs.
pub const NAME: &str = "chromium";

/// What [`Engine::capabilities`] reports for Chromium, before one runs.
pub const CAPABILITIES: &[Capability] = &[
    Capability::Open,
    Capability::Navigate,
    Capability::SetViewport,
    Capability::EmulateMedia,
    Capability::RunPageScript,
    Capability::EmulateDevice,
    Capability::EmulateNetwork,
    Capability::TestSetup,
    Capability::History,
    Capability::Snapshot,
    Capability::SnapshotRoot,
    Capability::Input,
    Capability::Press,
    Capability::Fill,
    Capability::SelectOption,
    Capability::Paste,
    Capability::Upload,
    Capability::Downloads,
    Capability::FilePicker,
    Capability::Dialogs,
    Capability::KeyHold,
    Capability::Pointer,
    Capability::Locate,
    Capability::Screenshot,
    Capability::Console,
    Capability::Network,
    Capability::RequestDetails,
    Capability::Traffic,
    Capability::Scripts,
    Capability::ChromiumTrace,
    Capability::ChromiumRecord,
    Capability::Budget,
    Capability::Events,
    Capability::Pick,
    Capability::PickExtend,
    Capability::Anchor,
    Capability::AnchorLookup,
    Capability::Overlay,
    Capability::Markers,
    Capability::Takeover,
    Capability::Describe,
    Capability::Inspect,
    Capability::Accessibility,
    Capability::Stats,
    Capability::Drive,
    Capability::DrivePress,
    Capability::SiteCookies,
    Capability::LocalCertificates,
    Capability::RequestRules,
    Capability::TestSignIn,
];

use cdp::{Browser, Cdp, CdpError, Routed};
use element_box::Capturing;
use frames::{Element, Focus, FrameDocument, Object};

const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest response body Chromium keeps per request (8 MiB); four times
/// that per tab.
const MAX_KEPT_BODY: u64 = 8 << 20;

/// Default deadline for one CDP reply.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a screencast waits to start while a navigation swaps the page's
/// renderer. A stalled machine takes seconds for that swap (#608).
const SCREENCAST_WAIT: Duration = Duration::from_secs(5);
/// How long a page may take to give way to the next before a person's reload
/// or a stop fails; as long as [`SCREENCAST_WAIT`], for the same reason (#744).
const SWAP_WAIT: Duration = Duration::from_secs(5);
/// How long an open waits for a loaded tab when calls use them all. Most
/// calls, such as a read of a tab's address, end within it (#728).
const IN_USE_WAIT: Duration = Duration::from_millis(500);
/// How long [`Shared::found_crashed`] waits for the page or its crash.
const CRASH_REPORT_WAIT: Duration = Duration::from_millis(500);
/// How long the stop of a recording waits for its first picture.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(1);

/// How long `stats` waits for one tab's heap; past it the heap is unknown.
const HEAP_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a tab's first request rule waits for documents about to show.
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long it waits for the answer of a frame, which a script may hold up.
const FRAME_ANSWER: Duration = Duration::from_secs(1);
/// How long a page may take to leave before its tab closes.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(3);
/// When a tab whose close failed gives up on the page it left. Chromium gives up
/// on a server first, and shows its error page.
const RETURN_TIMEOUT: Duration = Duration::from_secs(3600);

/// Runs on the clicked element, in an isolated world the page's scripts
/// cannot patch, after the pointer moved onto it: is the element still
/// attached, and is it what the pointer hits? Only then is the press sent.
///
/// The press itself is a person's click at that point. Whatever the page
/// does in response, such as re-rendering on press or forwarding to a
/// hidden input, is what a person clicking there would get, and shows in
/// the next snapshot. The engine never picks another element for a ref: a
/// stale ref fails, and nothing is matched by role or name.
///
/// The hit counts when it is the element or inside it in the flat tree, as
/// rendered: text slotted into a button's shadow root is part of the button
/// though `contains` says otherwise (#920).
const HIT_CHECK: &str = "function (x, y) {
    HELPERS;
    if (!this.isConnected) return 'detached';
    globalThis.__clastPasswordFields.mark(this);
    const root = rootOf(this);
    const hit = (root.elementFromPoint ? root : document).elementFromPoint(x, y);
    for (let n = hit; n; n = up(n)) {
        if (n === this) return 'ok';
    }
    return 'covered';
}";

/// Run on an element in an isolated world: `visible` when it is attached,
/// has a size and CSS does not hide it. `around`: it is a frame element, and
/// needs room for its content inside its border and padding.
const VISIBLE_CHECK: &str = "function (around) {
    if (!this.isConnected || !this.getBoundingClientRect) return 'hidden';
    const r = this.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return 'hidden';
    if (around) {
        const s = getComputedStyle(this);
        const width = this.clientWidth - parseFloat(s.paddingLeft) - parseFloat(s.paddingRight);
        const height = this.clientHeight - parseFloat(s.paddingTop) - parseFloat(s.paddingBottom);
        if (width < 1 || height < 1) return 'hidden';
    }
    const shown = this.checkVisibility({ opacityProperty: true, visibilityProperty: true });
    return shown ? 'visible' : 'hidden';
}";

/// Run on an element in an isolated world: whether it is still in its
/// document.
const CONNECTED_CHECK: &str = "function () {
    return this.isConnected ? 'connected' : 'detached';
}";

/// Finds draggable and password elements in the document and its open
/// shadow roots. The AX tree cannot identify revealed passwords on its
/// own, so use the isolated-world marks that protect fill readback. A form
/// control named `matches` hides its form's method, here too, so the reads go
/// through the prototypes.
const SNAPSHOT_ELEMENTS: &str = "(showRevealedPasswords) => {
    const shadowOf = Object.getOwnPropertyDescriptor(Element.prototype, 'shadowRoot').get;
    const passwords = globalThis.__clastPasswordFields;
    const elements = {};
    let next = 0;
    const within = (root, proto) => {
        for (const e of proto.querySelectorAll.call(root, '*')) {
            passwords.mark(e);
            if (Element.prototype.matches.call(e, '[draggable=true i]')) {
                elements['draggable' + next++] = e;
            }
            const shadow = shadowOf.call(e);
            if (shadow) within(shadow, ShadowRoot.prototype);
        }
    };
    within(document, Document.prototype);
    for (const ref of passwords.refs) {
        const field = ref.deref();
        if (!field) passwords.refs.delete(ref);
        else if (field.isConnected && (field.type === 'password' || !showRevealedPasswords)) {
            elements['password' + next++] = field;
        }
    }
    return next ? elements : null;
}";

const INPUT_WORLD: &str = "clast-click";
const WATCH_PASSWORD_FIELDS: &str = "(() => {
    const nodes = new WeakSet();
    const refs = new Set();
    const mark = (field) => {
        if (field instanceof HTMLInputElement && field.type === 'password' && !nodes.has(field)) {
            nodes.add(field);
            refs.add(new WeakRef(field));
        }
    };
    globalThis.__clastPasswordFields = { nodes, refs, mark };
    for (const type of ['focus', 'pointerdown', 'keydown', 'beforeinput', 'input', 'paste']) {
        addEventListener(type, (event) => mark(event.composedPath()[0]), true);
    }
})()";

/// What tells password fields in every document of a session: a binding and
/// a script that report their values, so that replies about traffic can hide
/// them, and a script that marks the fields for snapshots and fill.
fn password_setup() -> [(&'static str, Value); 3] {
    let binding = json!({ "name": passwords::BINDING, "executionContextName": passwords::WORLD });
    [
        ("Runtime.addBinding", binding),
        document_script(passwords::WATCH, passwords::WORLD, true),
        document_script(WATCH_PASSWORD_FIELDS, INPUT_WORLD, true),
    ]
}

/// Runs `source` in the isolated `world` of every later document, and of those
/// already there when `now`. Once in each, however often it is asked for: a
/// world has one such script.
fn document_script(source: &str, world: &str, now: bool) -> (&'static str, Value) {
    let source = format!(
        "if (globalThis.__clastRanIn !== document) {{ globalThis.__clastRanIn = document; {source} }}"
    );
    let params = json!({ "source": source, "worldName": world, "runImmediately": now });
    ("Page.addScriptToEvaluateOnNewDocument", params)
}

/// What a tab that a page opened needs again once it shows its first page. It
/// starts with an empty document, and a page of the same site takes over that
/// one's window: Chromium then runs no script for the new document.
fn first_page_scripts() -> [(&'static str, Value); 3] {
    [
        document_script(events::TITLE_WATCH, events::TITLE_WORLD, true),
        document_script(passwords::WATCH, passwords::WORLD, true),
        document_script(WATCH_PASSWORD_FIELDS, INPUT_WORLD, true),
    ]
}

/// Run on a field in an isolated world before input focuses it: marks a
/// password field, so that a focus handler that shows the password as text
/// does not make fill read it back. The mark lives as long as the tab's
/// isolated world.
const MARK_PASSWORD: &str = "function () { globalThis.__clastPasswordFields.mark(this); }";

/// Run on a focused element in an isolated world: selects all of its text
/// so that the next insert replaces it. `ok`, `password` for a field that
/// is or was a password field (see [`MARK_PASSWORD`]), or why it takes no
/// text.
const FILL_SELECT: &str = "function () {
    if (!this.isConnected) return 'detached';
    const textual = ['text', 'search', 'url', 'tel', 'email', 'password', 'number'];
    if (this instanceof HTMLTextAreaElement
        || (this instanceof HTMLInputElement && textual.includes(this.type))) {
        if (this.disabled || this.readOnly) return 'read-only';
        const passwords = globalThis.__clastPasswordFields;
        passwords.mark(this);
        this.select();
        return passwords.nodes.has(this) ? 'password' : 'ok';
    }
    if (this.isContentEditable) {
        const range = document.createRange();
        range.selectNodeContents(this);
        const selection = getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        return 'ok';
    }
    return 'not a text field';
}";

/// Run on the field [`FILL_SELECT`] selected: deletes the selection.
const FILL_CLEAR: &str = "function () { document.execCommand('delete'); }";

/// Run on an element in an isolated world with the wanted option: selects
/// the first option whose value is it, or else the first whose label is,
/// then sends `input` and `change` as a person's choice would. JSON: the
/// option the select then shows, or `{"error": why}`.
const SELECT_OPTION: &str = "function (wanted) {
    const fail = (error) => JSON.stringify({ error });
    if (!this.isConnected) return fail('detached');
    if (!(this instanceof HTMLSelectElement)) return fail('not a select');
    // Also disabled by an enclosing disabled fieldset.
    if (this.matches(':disabled')) return fail('the select is disabled');
    if (this.multiple) return fail('a multiple select takes no single option');
    const options = Array.from(this.options);
    const option = options.find((o) => o.value === wanted)
        ?? options.find((o) => o.label === wanted);
    if (!option) return fail('no option has that value or label');
    const group = option.parentElement;
    if (option.disabled || (group instanceof HTMLOptGroupElement && group.disabled)) {
        return fail('the option is disabled');
    }
    if (this.selectedIndex !== option.index) {
        this.selectedIndex = option.index;
        this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
        this.dispatchEvent(new Event('change', { bubbles: true }));
    }
    const shown = this.selectedOptions[0];
    return JSON.stringify(shown
        ? { value: shown.value, label: shown.label }
        : { value: '', label: '' });
}";

/// Bytes of a file sent to the page per DevTools call, before base64.
const UPLOAD_CDP_CHUNK: usize = 1 << 20;

/// Run on an element in an isolated world with a file count: why it cannot
/// take that many files, or `{}`.
const UPLOAD_CHECK: &str = "function (count) {
    const fail = (error) => JSON.stringify({ error });
    if (!this.isConnected) return fail('detached');
    if (!(this instanceof HTMLInputElement) || this.type !== 'file') {
        return fail('not a file input');
    }
    // Also disabled by an enclosing disabled fieldset.
    if (this.matches(':disabled')) return fail('the file input is disabled');
    if (count > 1 && !this.multiple) return fail('the file input takes one file');
    return '{}';
}";

/// Run on the file input in an isolated world: decodes one base64 chunk of
/// file `file` of upload `attempt` and keeps its bytes on this world's
/// wrapper, out of the page's reach. One slot per element: a new attempt
/// drops what an earlier, abandoned one left there.
const UPLOAD_CHUNK: &str = "function (attempt, file, chunk) {
    const text = atob(chunk);
    const bytes = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i++) bytes[i] = text.charCodeAt(i);
    if (this.__clastUpload?.attempt !== attempt) this.__clastUpload = { attempt, files: [] };
    (this.__clastUpload.files[file] ??= []).push(bytes);
    return '';
}";

/// Run on the file input in an isolated world: drops what `attempt` staged,
/// and nothing a later attempt did.
const UPLOAD_DROP: &str = "function (attempt) {
    if (this.__clastUpload?.attempt === attempt) delete this.__clastUpload;
    return '';
}";

/// Run on the file input in an isolated world with each file's name and
/// type: builds the files from `attempt`'s chunks, sets them, and sends
/// `input` and `change`. Why it could not, or `{}`.
const UPLOAD_COMMIT: &str = "function (attempt, files) {
    const staged = this.__clastUpload;
    delete this.__clastUpload;
    const chunks = staged?.attempt === attempt ? staged.files : [];
    const checked = JSON.parse((UPLOAD_CHECK_FN).call(this, files.length));
    if (checked.error) return JSON.stringify(checked);
    const transfer = new DataTransfer();
    files.forEach((f, i) => {
        transfer.items.add(new File(chunks[i] ?? [], f.name, { type: f.type }));
    });
    this.files = transfer.files;
    this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    this.dispatchEvent(new Event('change', { bubbles: true }));
    return '{}';
}";

/// Run on a field in an isolated world: the text it holds. An emptied
/// editable element keeps a placeholder line break, which is no text.
const FIELD_VALUE: &str = "function () {
    const passwords = globalThis.__clastPasswordFields;
    passwords.mark(this);
    if (passwords.nodes.has(this)) return '';
    if (!this.isContentEditable) return String(this.value);
    return this.innerText === '\\n' ? '' : this.innerText;
}";

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Run without Chromium's sandbox, for kernels that block it.
    pub no_sandbox: bool,
    /// Deadline for each CDP reply. The launch probe waits at least
    /// [`CALL_TIMEOUT`], since a cold start can be slow.
    pub call_timeout: Duration,
    /// Viewport of new tabs in CSS pixels; Chromium's default (800×600)
    /// when unset.
    pub window_size: Option<(u32, u32)>,
    /// Pixels per CSS pixel of every tab; Chromium's default (1) when unset.
    pub scale: Option<f64>,
    /// Give each site's frames a renderer of their own, as desktop Chromium
    /// does. The pinned `chrome-headless-shell` does it only for some sites.
    pub isolate_sites: bool,
    /// A profile directory the caller owns and keeps across launches (#48):
    /// the browser then has one context, its default one, whose site data
    /// stays there after [`Engine::close`]. Unset, the browser gets a
    /// temporary profile that goes with it, and a fresh context for each
    /// [`Engine::create_context`].
    pub profile: Option<PathBuf>,
    /// A file the browser process has open until it is gone, also when this
    /// process dies first. With a lock on it, nobody else uses the profile
    /// meanwhile.
    pub holds: Option<Arc<std::fs::File>>,
    /// Each [`Engine::create_context`] context makes a tab of every popup
    /// its pages open (#534), naming its opener ([`TabInfo::opener`]).
    /// Off, only tabs opened through the context are its tabs.
    pub adopt_popups: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            no_sandbox: false,
            call_timeout: CALL_TIMEOUT,
            window_size: None,
            scale: None,
            isolate_sites: false,
            profile: None,
            holds: None,
            adopt_popups: false,
        }
    }
}

/// How long a browser gets to write its profile and quit before it is
/// killed ([`Engine::close`]).
const CLOSE_WITHIN: Duration = Duration::from_secs(10);

/// Longest side of a full-page or element capture in CSS pixels:
/// Chromium's largest texture. A longer page (infinite scroll) or element is
/// cut there, which also keeps the reply line the client buffers bounded.
const MAX_CAPTURE: f64 = 16384.0;

/// Trace categories: the ones DevTools' performance panel records, without
/// screenshots and the JavaScript sampler, so a trace stays small.
const TRACE_CATEGORIES: &[&str] = &[
    "devtools.timeline",
    "disabled-by-default-devtools.timeline",
    "v8.execute",
    "toplevel",
    "blink.user_timing",
    "loading",
];

/// How long Chromium waits for its processes to confirm the end of a trace.
/// A renderer that started during the trace sometimes never does (#662).
const TRACE_END_WAIT: Duration = Duration::from_secs(5);

/// How long a trace goes on once it is asked to end, when a document arrived
/// during it. The renderer of a new site joins the trace on its own, up to some
/// 50 ms after its page loaded, and one that has not leaves no event (#707).
const TRACE_JOIN_WAIT: Duration = Duration::from_millis(100);

/// Largest raw trace read from the browser. A longer trace fails instead
/// of filling the disk; trace a shorter action.
const MAX_TRACE: u64 = 128 << 20;

/// Largest recording file. A longer recording ends where it reached this
/// and says it was cut.
const MAX_RECORDING: u64 = 256 << 20;

/// Screencast frames: JPEG at this quality, scaled down to fit this size
/// in device pixels.
const RECORDING_QUALITY: u32 = 70;
const RECORDING_MAX_SIDE: u32 = 1920;

/// Frames of a tab a person watches fit this size in device pixels: a
/// 1920 pt wide view on a Retina display.
const STREAM_MAX_SIDE: u32 = 3840;

/// Longest a call waits for the view: for the page to take its size
/// ([`ChromiumContext::set_view`]), and to show the page as it was before the
/// tab's [`Clips`].
const VIEW_WAIT: Duration = Duration::from_secs(1);

pub struct Chromium {
    browser: Browser,
    /// Launched with [`LaunchOptions::profile`]: contexts are its default one.
    profiled: bool,
    /// [`LaunchOptions::adopt_popups`].
    adopt_popups: bool,
}

impl Chromium {
    /// Starts the browser. The process lives as long as this value.
    pub async fn launch(executable: &Path, opts: &LaunchOptions) -> Result<Self> {
        let browser = Browser::launch(executable, opts)
            .map_err(|e| EngineError::Engine(format!("launch {}: {e}", executable.display())))?;
        // First round trip proves the pipe works before anyone connects. A
        // cold start on a loaded machine can take seconds, so a short call
        // timeout (meant for page calls) does not apply to it.
        let patient = opts.call_timeout.max(CALL_TIMEOUT);
        browser
            .cdp
            .call_within(None, "Browser.getVersion", json!({}), patient)
            .await
            .map_err(engine)?;
        let (method, params) = cdp::discover(false);
        browser
            .cdp
            .call_within(None, method, params, patient)
            .await
            .map_err(engine)?;
        let chromium = Self {
            browser,
            profiled: opts.profile.is_some(),
            adopt_popups: opts.adopt_popups,
        };
        if chromium.adopt_popups {
            // New pages wait before their first script for whoever adopts
            // them ([`ChromiumContext::adopt_popups`]), so a popup that
            // opens a dialog at once still gets its domains enabled.
            let (method, params) = cdp::attach_browser(true, false);
            chromium
                .browser
                .cdp
                .call(None, method, params)
                .await
                .map_err(engine)?;
        }
        if chromium.profiled {
            // The blank page the browser starts with would sit in the one
            // context, costing a renderer and showing as no tab.
            for target in chromium.page_targets().await? {
                let close = json!({ "targetId": target });
                let closed = chromium.browser.cdp.call(None, "Target.closeTarget", close);
                closed.await.map_err(engine)?;
            }
        }
        Ok(chromium)
    }

    pub fn pid(&self) -> u32 {
        self.browser.pid()
    }

    /// Open page targets in the whole browser. For tests and diagnostics;
    /// no client reaches this.
    pub async fn page_count(&self) -> Result<usize> {
        Ok(self.page_targets().await?.len())
    }

    async fn page_targets(&self) -> Result<Vec<String>> {
        let reply = self
            .browser
            .cdp
            .call(
                None,
                "Target.getTargets",
                json!({"filter":[{"type":"page"}]}),
            )
            .await
            .map_err(engine)?;
        Ok(reply
            .get("targetInfos")
            .and_then(Value::as_array)
            .map_or(Vec::new(), |t| {
                t.iter()
                    .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                    .filter_map(|t| t.get("targetId")?.as_str().map(str::to_owned))
                    .collect()
            }))
    }
}

impl Engine for Chromium {
    type Context = ChromiumContext;

    fn name(&self) -> &'static str {
        NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    async fn create_context(&self) -> Result<ChromiumContext> {
        let context = if self.profiled {
            // The default context keeps its site data in the profile; it is
            // never disposed.
            let reply = (self.browser.cdp)
                .call(None, "Target.getBrowserContexts", json!({}))
                .await
                .map_err(engine)?;
            let id = str_field(&reply, "defaultBrowserContextId")?;
            self.context(id, false)
        } else {
            self.context_with(json!({ "disposeOnDetach": false }))
                .await?
        };
        if self.adopt_popups {
            context.adopt_popups().await?;
        }
        Ok(context)
    }

    fn exited(&self) -> bool {
        self.browser.cdp.exited()
    }

    async fn close(&self) {
        self.browser.saves.stop().await;
        self.browser.close(CLOSE_WITHIN).await;
    }

    async fn process_stats(&self) -> Result<Vec<clast_browser_engine::ProcessStats>> {
        stats::processes(&self.browser.cdp).await
    }

    fn forget_cookies(data: &mut SiteData, keys: &[CookieKey]) {
        site_data::forget(data, keys);
    }
}

impl Chromium {
    /// A disposable session alongside the personal profile. Namespace its
    /// tabs (including popups) so the window can route them independently.
    pub async fn isolated_context(&self) -> Result<ChromiumContext> {
        let mut context = self.context_with(json!({"disposeOnDetach": false})).await?;
        let shared = Arc::get_mut(&mut context.0).expect("new context has one owner");
        shared.tab_prefix = format!("{}-", shared.context);
        if self.adopt_popups {
            context.adopt_popups().await?;
        }
        Ok(context)
    }

    /// Resolves once the browser is gone.
    pub async fn ended(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let mut events = self.browser.cdp.subscribe();
        while !matches!(events.recv().await, Err(RecvError::Closed)) {}
    }

    /// A new context made with `Target.createBrowserContext` `params`.
    async fn context_with(&self, params: Value) -> Result<ChromiumContext> {
        let cdp = self.browser.cdp.clone();
        // Not disposed on detach: a context created after its call was
        // dropped or timed out would stay until the browser exits.
        let late_cdp = cdp.clone();
        let dispose_late: cdp::Late = Box::new(move |reply| {
            if let Some(id) = reply.get("browserContextId").and_then(Value::as_str) {
                late_cdp.send_and_forget(
                    None,
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": id }),
                );
            }
        });
        let reply = cdp
            .call_creating(None, "Target.createBrowserContext", params, dispose_late)
            .await
            .map_err(engine)?;
        Ok(self.context(str_field(&reply, "browserContextId")?, true))
    }

    /// A handle on browser context `id`, disposed with it when `dispose`.
    fn context(&self, id: String, dispose: bool) -> ChromiumContext {
        ChromiumContext(Arc::new(Shared {
            cdp: self.browser.cdp.clone(),
            context: id,
            dispose,
            tabs: Mutex::default(),
            gone: std::sync::Mutex::default(),
            next_tab: AtomicU64::new(1),
            tab_prefix: String::new(),
            budget: std::sync::Mutex::default(),
            events: tokio::sync::broadcast::channel(clast_browser_engine::EVENT_BUFFER).0,
            lifecycle: TabLifecycle::default(),
            openers: std::sync::Mutex::default(),
            behind: std::sync::Mutex::default(),
            attached: std::sync::Mutex::default(),
            own_pages: std::sync::Mutex::default(),
            settling: Default::default(),
            linking: Arc::default(),
            traced: std::sync::Mutex::default(),
            certificates: Arc::default(),
            location_permissions: Mutex::default(),
            #[cfg(test)]
            closes_fail: AtomicBool::default(),
            profile: self.browser.profile.clone(),
            saves: self.browser.saves.clone(),
            files: Default::default(),
        }))
    }
}

/// Browser-closed tabs a context remembers for a racing client close.
const GONE_KEPT: usize = 1024;

/// One browser context: its own cookies, storage, tabs and lock. A handle:
/// work that must outlive a dropped call (an unload under way) holds the
/// state itself.
pub struct ChromiumContext(Arc<Shared>);

impl std::ops::Deref for ChromiumContext {
    type Target = Arc<Shared>;

    fn deref(&self) -> &Arc<Shared> {
        &self.0
    }
}

/// Public in a private module: the `Deref` above may name it, nothing
/// outside the crate can.
mod shared {
    use super::*;

    pub struct Shared {
        pub(crate) cdp: Arc<Cdp>,
        pub(crate) context: String,
        /// A context this handle created, which goes with it; never a
        /// browser's default one.
        pub(crate) dispose: bool,
        pub(crate) tabs: Mutex<HashMap<String, Slot>>,
        /// The latest [`GONE_KEPT`] tabs the browser closed without a client
        /// asking, already sent as `Closed`: a client's close racing it
        /// still succeeds, once. Tab ids never repeat. Locked only inside
        /// the `tabs` lock, never across an await.
        pub(crate) gone: std::sync::Mutex<std::collections::VecDeque<String>>,
        pub(crate) next_tab: AtomicU64,
        pub(crate) tab_prefix: String,
        /// Locked only inside the `tabs` lock, never across an await.
        pub(crate) budget: std::sync::Mutex<Budget>,
        /// Tab events for [`Context::events`], from each tab's watcher.
        pub(crate) events: tokio::sync::broadcast::Sender<TabEvent>,
        pub(crate) lifecycle: TabLifecycle,
        /// The tab that opened each popup, by the popup's id, until it
        /// closes. Never locked across an await.
        pub(crate) openers: std::sync::Mutex<HashMap<String, TabId>>,
        /// The popups whose press or key asked for a tab behind the shown one
        /// ([`clast_browser_engine::Context::opened_behind`]), as `openers`.
        pub(crate) behind: std::sync::Mutex<HashSet<String>>,
        /// While popups are adopted: each tab attached since adoption last
        /// looked, by target, with its id, session and passwords, so a tab
        /// that opens a popup and closes before a scan still names it. Never
        /// locked across an await.
        pub(crate) attached: std::sync::Mutex<Option<Vec<Attached>>>,
        /// The blank pages [`Shared::create_target`] makes.
        pub(crate) own_pages: std::sync::Mutex<OwnPages>,
        /// While popups are adopted: who waits until each popup there is now
        /// is a tab or refused ([`ChromiumContext::settle_popups`]).
        pub(crate) settling: std::sync::OnceLock<
            tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
        >,
        /// Held from the end of a click that may open a tab without an opener
        /// until that is settled ([`Shared::press_turn`]).
        pub(crate) linking: Arc<Mutex<()>>,
        /// What each tab there was since a trace started held, by the traced
        /// tab's id. Never locked across an await.
        pub(crate) traced: std::sync::Mutex<HashMap<String, Vec<evidence::Held>>>,
        pub(crate) certificates: Arc<certificates::Certificates>,
        pub(crate) location_permissions: Mutex<Vec<SetupPermission>>,
        /// The browser closes no page of a tab, as when it does not answer.
        #[cfg(test)]
        pub(crate) closes_fail: AtomicBool,
        pub(crate) profile: PathBuf,
        pub(super) saves: Arc<clast_browser_os::downloads::Saves>,
        pub(super) files: std::sync::OnceLock<file_activity::Files>,
    }

    /// Created with `disposeOnDetach: false`, a context outlives its
    /// handle unless disposed: its cookies and storage would stay in the
    /// browser until it exits (#905: ended sessions).
    impl Drop for Shared {
        fn drop(&mut self) {
            if !self.dispose {
                return;
            }
            self.cdp.send_and_forget(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": self.context }),
            );
        }
    }
}
use shared::Shared;

/// The cap on loaded tabs, and the loads it let in that are not registered
/// yet: they count as loaded, so two loads at once cannot pass the cap.
#[derive(Default)]
struct Budget {
    max: Option<usize>,
    loading: usize,
    /// The restore locks of the pages being given up ([`Restoring`]), held
    /// until each is closed. Those the budget let in still count in `loading`.
    leaving: Vec<Arc<Mutex<()>>>,
}

/// One load the budget let in. Drop it right after the tab is registered,
/// with the `tabs` lock still held, so the tab is never counted twice or
/// not at all; dropping it early (a failed load) gives the place back.
struct Admission<'a>(Option<&'a std::sync::Mutex<Budget>>);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if let Some(budget) = self.0 {
            budget.lock().unwrap_or_else(|e| e.into_inner()).loading -= 1;
        }
    }
}

/// A registered tab: loaded or unloaded.
enum Slot {
    Live(Arc<Tab>),
    Unloaded(Box<Parked>),
}

/// What an unloaded tab keeps: enough to list it, answer for its recorded
/// evidence, and load it again with its ref counter intact.
struct Parked {
    info: TabInfo,
    refs: Refs,
    log: Arc<std::sync::Mutex<evidence::Log>>,
    /// Held while the tab loads again, so two calls never load it twice,
    /// and while it unloads.
    restoring: Arc<Mutex<()>>,
    /// Stop can reach the pending page before the restore is published.
    restoring_page: Weak<Tab>,
    /// The restore's load, registered before its page exists.
    loading: Arc<navigation::Loading>,
    /// Its page is still being closed: until then it counts as loaded.
    closing: bool,
    /// The sessionStorage its page had, which the close erased: written
    /// back before the page's scripts run when it loads again.
    session_storage: Option<SessionStorage>,
    viewport: Option<Viewport>,
    media: MediaFeatures,
    device: DeviceEmulation,
    network: NetworkConditions,
    /// The page that loads for the tab again takes from it too.
    setup: Arc<std::sync::Mutex<test_setup::Active>>,
    /// The page that loads for the tab again counts in it too.
    rules: Arc<std::sync::Mutex<Rules>>,
}

/// A page's sessionStorage items and the top-level origin they belong to.
type SessionStorage = (String, Vec<(String, String)>);

/// What an unload read from a tab's page before it closed it.
struct LastShown {
    url: String,
    title: String,
    revision: u64,
    session_storage: Option<SessionStorage>,
}

/// How long the scripts of a page that is given up may still run. What one
/// that is cut off writes after that may be written again.
const GIVE_UP_WITHIN: Duration = Duration::from_secs(10);

/// How long an unload waits for a page's sessionStorage; a page that does
/// not answer unloads without it.
const SESSION_STORAGE_WITHIN: Duration = Duration::from_secs(2);

impl Slot {
    /// Whether a page in the browser belongs to it, for the budget.
    fn holds_page(&self) -> bool {
        match self {
            Slot::Live(_) => true,
            Slot::Unloaded(p) => p.closing,
        }
    }
}

/// Closes a page target when dropped, unless `target` was taken.
struct TargetGuard {
    cdp: Arc<Cdp>,
    target: Option<String>,
}

impl Drop for TargetGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            self.cdp
                .send_and_forget(None, "Target.closeTarget", json!({ "targetId": target }));
            follow_close(&self.cdp, target);
        }
    }
}

/// How long a closed page gets to go before the browser is asked about it.
const CLOSED_WITHIN: Duration = Duration::from_secs(1);
/// How often a page that is still there is closed again.
const CLOSE_AGAIN: usize = 5;

/// Closes the page `target` again while it is still there: a page that loads
/// another document as the close comes can stay, although Chromium answered that
/// it closes (#868).
fn follow_close(cdp: &Arc<Cdp>, target: String) {
    // A guard can be dropped as the runtime ends, and the browser with it.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let cdp = Arc::downgrade(cdp);
    runtime.spawn(async move {
        for _ in 0..CLOSE_AGAIN {
            tokio::time::sleep(CLOSED_WITHIN).await;
            let Some(cdp) = cdp.upgrade() else { return };
            let page = json!({ "targetId": target });
            match cdp.call(None, "Target.getTargetInfo", page.clone()).await {
                // The page is gone, or the browser.
                Err(e) if !e.timed_out => return,
                _ => drop(cdp.call(None, "Target.closeTarget", page).await),
            }
        }
    });
}

/// The page an unloaded tab loads again in, until it is the tab's. Given up,
/// by an error or because its caller went away, the page is closed only once
/// what runs in it ended, and followed until it is gone: what it took of the
/// tab's setup must not be given again. Other calls on the tab wait for that,
/// and the page counts as loaded until then.
struct Restoring<'a> {
    context: Arc<Shared>,
    page: Option<Arc<Tab>>,
    restoring: Arc<Mutex<()>>,
    held: Option<OwnedMutexGuard<()>>,
    admission: Admission<'a>,
}

impl Drop for Restoring<'_> {
    fn drop(&mut self) {
        let Some(page) = self.page.take() else {
            return;
        };
        let (context, held) = (self.context.clone(), self.held.take());
        let restoring = self.restoring.clone();
        // Its place under the cap goes on to the task.
        let counted = self.admission.0.take().is_some();
        context.budget().leaving.push(restoring.clone());
        tokio::spawn(async move {
            context.give_up(&page).await;
            let mut budget = context.budget();
            budget.leaving.retain(|lock| !Arc::ptr_eq(lock, &restoring));
            budget.loading -= usize::from(counted);
            drop(budget);
            drop(held);
        });
    }
}

/// Closes a tab whose open was cancelled during its first load, unless
/// `context` was taken.
struct Opening {
    context: Option<ChromiumContext>,
    tab: TabId,
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(context) = self.context.take() {
            let tab = self.tab.clone();
            tokio::spawn(async move {
                let _ = context.close_tab(&tab).await;
            });
        }
    }
}

/// A command sent in a tab's session when dropped, unless disarmed: it
/// undoes what a call started in the browser when the call is dropped part
/// way, for example because its client disconnected.
/// Under a dialog the page cannot take it (Chromium drops input sent behind
/// a blocked page, so a release would leave a button down): it is then sent
/// once the dialog is gone, as [`Shared::after_dialog`] does.
struct Undo {
    deferred: Deferred,
    command: Option<(&'static str, Value)>,
}

impl Undo {
    fn new(cdp: &Arc<Cdp>, tab: &Tab, method: &'static str, params: Value) -> Self {
        Self {
            deferred: Deferred::new(cdp, tab),
            command: Some((method, params)),
        }
    }

    fn disarm(mut self) {
        self.command = None;
    }
}

impl Drop for Undo {
    fn drop(&mut self) {
        if let Some(command) = self.command.take() {
            self.deferred.send(vec![command]);
        }
    }
}

/// Commands that wait for a tab's dialog to go. They leave in order, and
/// before any later call on the page ([`Shared::unless_dialog`]): a release
/// that came after the next press would end that one.
#[derive(Clone)]
struct Deferred {
    cdp: Arc<Cdp>,
    session: String,
    shown: tokio::sync::watch::Receiver<Option<cdp::Shown>>,
    waiting: Waiting,
}

/// The isolated world of the tab's page or of one of its frames.
struct FrameWorld {
    cdp: Arc<Cdp>,
    session: String,
    /// Whether the session is this one's own, to end with it.
    attached: bool,
    context: i64,
}

impl Drop for FrameWorld {
    fn drop(&mut self) {
        if self.attached {
            let session = json!({ "sessionId": self.session });
            self.cdp
                .send_and_forget(None, "Target.detachFromTarget", session);
        }
    }
}

/// The worlds a tab keeps for the popups in its frames.
#[derive(Default)]
struct FrameWorlds {
    /// By frame id, until the page goes: Chromium keeps every world as long
    /// as its document, so each press uses the same one.
    worlds: HashMap<String, Arc<FrameWorld>>,
    /// The one the person's popup is open in.
    popup: Option<Arc<FrameWorld>>,
}

/// What [`Shared::arm`] armed: each world with the guard that disarms it, and
/// where its document lies in the tab's viewport.
type Armed = Vec<(Undo, Arc<FrameWorld>, popup::Place)>;

/// How long an input waits for a frame of another origin to be armed: one that
/// does not answer holds up no input.
const FRAME_WITHIN: Duration = Duration::from_millis(250);

/// The object group of the frame elements an input is followed through.
const FRAME_GROUP: &str = "clast-frame";

/// How many documents of other origins an input is followed through.
const MAX_FRAME_DEPTH: usize = 8;

type Waiting = Arc<std::sync::Mutex<Vec<(&'static str, Value)>>>;

impl Deferred {
    fn new(cdp: &Arc<Cdp>, tab: &Tab) -> Self {
        Self {
            cdp: cdp.clone(),
            session: tab.session.clone(),
            shown: tab.revision.dialog(),
            waiting: tab.after_dialog.clone(),
        }
    }

    /// The same for a frame's `session`, whose commands wait on their own.
    fn in_session(cdp: &Arc<Cdp>, tab: &Tab, session: &str) -> Self {
        Self {
            session: session.to_owned(),
            waiting: Waiting::default(),
            ..Self::new(cdp, tab)
        }
    }

    /// Sends `commands` now, or once the open dialog is gone.
    fn send(&self, commands: Vec<(&'static str, Value)>) {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(commands);
        if self.shown.borrow().is_none() {
            return self.flush();
        }
        let mut this = self.clone();
        tokio::spawn(async move {
            // A tab that goes away clears it too.
            let _ = this.shown.wait_for(Option::is_none).await;
            this.flush();
        });
    }

    fn flush(&self) {
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        // Under the lock, so a second caller returns only once they left.
        for (method, params) in waiting.drain(..) {
            self.cdp
                .send_and_forget(Some(&self.session), method, params);
        }
    }
}

/// The data stream of the trace that ended in `session`.
async fn trace_complete(
    events: &mut tokio::sync::broadcast::Receiver<cdp::Event>,
    session: &str,
) -> Result<String> {
    loop {
        match events.recv().await {
            Ok(ev)
                if ev.session.as_deref() == Some(session)
                    && ev.method == "Tracing.tracingComplete" =>
            {
                return str_field(&ev.params, "stream");
            }
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(_) => return Err(EngineError::Crashed("browser exited".into())),
        }
    }
}

/// A trace that starts on `tab`: dropped before it runs, also with its call, it
/// takes back what [`Shared::traced`] keeps for it, if that `ends` with it.
struct Starting<'a> {
    shared: &'a Shared,
    tab: &'a TabId,
    ends: bool,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if self.ends {
            self.shared.traced_lock().remove(&self.tab.0);
        }
    }
}

/// Ends a trace nobody will read and closes its data stream.
async fn discard_trace(cdp: Arc<Cdp>, session: String) {
    let mut events = cdp.subscribe();
    if cdp
        .call(Some(&session), "Tracing.end", json!({}))
        .await
        .is_err()
    {
        return;
    }
    let complete = trace_complete(&mut events, &session);
    if let Ok(Ok(stream)) = tokio::time::timeout(NAVIGATION_TIMEOUT, complete).await {
        let _ = cdp
            .call(Some(&session), "IO.close", json!({ "handle": stream }))
            .await;
    }
}

struct Tab {
    id: TabId,
    target: String,
    session: String,
    revision: cdp::Revision,
    refs: Mutex<Refs>,
    /// The isolated world element checks run in, with the loader id of the
    /// document it belongs to. Made once per document: Chromium keeps every
    /// world until the frame navigates, so a world per check would pile up
    /// while a workflow polls.
    world: Mutex<Option<(String, i64)>>,
    frame_worlds: std::sync::Mutex<FrameWorlds>,
    /// Serializes client navigations, snapshots and actions. Shared so
    /// that work outliving its call (a chord's key events) keeps holding it.
    /// Taken with [`Tab::turn`] only.
    busy: Arc<Mutex<()>>,
    loading: navigation::Loading,
    stops: navigation::Stops,
    /// Console and network evidence, filled by the pipe reader for as long
    /// as `revision` lives.
    log: Arc<std::sync::Mutex<evidence::Log>>,
    /// Sends the tab's events ([`events::watch`]).
    watcher: tokio::task::AbortHandle,
    certificates: certificates::Answering,
    /// False once closed; the watcher sends only under this lock while true.
    open: Arc<std::sync::Mutex<bool>>,
    /// Its page is left before the tab closes ([`Shared::leave_held`]): the
    /// watcher keeps that to itself.
    leaving: Arc<AtomicBool>,
    /// The closes under way ([`Closing`]).
    closing: tokio::sync::watch::Sender<usize>,
    /// Closes take turns: one that fails brings the page back, which the next
    /// one leaves again.
    closes: Mutex<()>,
    /// The page that a close which failed took from the tab
    /// ([`Shared::come_back`]).
    returning: Arc<tokio::sync::watch::Sender<Option<Returning>>>,
    /// [`Context::forget_refs`] came while the tab closed: the next call that
    /// gets its turn forgets them first.
    forget: AtomicBool,
    /// When a call last needed the page; idle unloading reads it.
    last_used: std::sync::Mutex<Instant>,
    /// The revision that last got input ([`Tab::mark_input`]); `u64::MAX`
    /// for none. The idle timer never unloads a touched tab (#939).
    input_at: AtomicU64,
    /// Whether the page is frozen ([`Context::freeze_idle`]). Held while a
    /// freeze or a wake is sent, so a call that wakes the tab never runs
    /// on a page a freeze reaches after it.
    frozen: Mutex<bool>,
    /// Only one trace call may own this session's completion event and
    /// stream, including when its client has gone away.
    trace_call: Arc<Mutex<()>>,
    /// A trace runs in this tab's session; unloading would lose it.
    tracing: std::sync::atomic::AtomicBool,
    /// The revision when the last trace started.
    traced_from: AtomicU64,
    /// The running recording, if any; unloading would end it.
    recording: Arc<Mutex<Option<Recorder>>>,
    /// A frame stream ([`Context::frames`]) runs; it and a recording share
    /// the tab's one screencast.
    streaming: AtomicBool,
    /// A person's composition may be open in the page (#14). The page can have
    /// ended it, as it does when it moves the focus ([`cancel_composition`]).
    composing: AtomicBool,
    /// The running element pick, if any ([`pick`]).
    picking: std::sync::Mutex<Option<pick::Picking>>,
    /// Starts and cancels of a pick take turns ([`pick`]).
    pick_gate: Mutex<()>,
    /// The pick the left button went down for, or 0: its release is no page's.
    pick_pressed: AtomicU64,
    /// What reads of the page's scripts found; they take turns ([`scripts`]).
    scripts: Mutex<scripts::Seen>,
    /// Keeps the next evaluation behind cancellation of its predecessor. Held
    /// also while the tab unloads, which needs its last reference.
    page_script: Arc<Mutex<()>>,
    /// The page that a page script left stuck.
    page_script_stuck: std::sync::Mutex<Option<page_script::StuckPage>>,
    /// Whether the page script that has the turn was sent to the page.
    page_script_sent: Arc<AtomicBool>,
    /// Keys left down by `key_down`, in press order.
    held: std::sync::Mutex<Vec<HeldKey>>,
    /// The pointer button left down by `Pointer::Down`.
    button: std::sync::Mutex<pointer::Button>,
    /// What the page gets once its dialog is gone ([`Deferred`]).
    after_dialog: Waiting,
    /// The density a person's display asked for ([`DriveInput::Scale`]);
    /// `None` is the tab's own. While there is one, the frame stream takes
    /// screenshots.
    scaled: std::sync::Mutex<Option<Scaled>>,
    sizing: Mutex<ViewportSizing>,
    /// The confirmed media overrides. Changes hold `busy` through the CDP reply.
    media: std::sync::Mutex<MediaFeatures>,
    /// Changes to the tab's request rules and network take turns.
    rules_turn: Arc<Mutex<()>>,
    /// The touch and user agent overrides, kept like `media`.
    device: std::sync::Mutex<DeviceEmulation>,
    /// The CSS size a person's view gave the tab
    /// ([`ChromiumContext::set_view`]), which its window takes back
    /// once a density override ends.
    view_size: std::sync::Mutex<Option<[f64; 2]>>,
    /// The view size changed at the tab's own density: the stream takes one
    /// screenshot. Chromium drops a screencast frame the resize overtook,
    /// and a page that does not change paints no other (#423).
    resized: std::sync::Mutex<Option<Scaled>>,
    clips: tokio::sync::watch::Sender<Clips>,
    /// A person's button is down ([`DriveInput::Down`]): a scaled stream
    /// takes no screenshot meanwhile.
    pressed: AtomicBool,
    /// Held until the browser has answered a screenshot, so no other one, no
    /// press and no density change starts while one is still being taken.
    capture: Arc<Mutex<()>>,
    /// A screenshot was taken since the last input to a point
    /// ([`Shared::aim`]).
    captured: AtomicBool,
    /// Where overlay layers were last drawn.
    drawn: Mutex<Option<overlay::Drawn>>,
    /// Where note markers are drawn. Held by a capture that hides them and by
    /// a new set, after `busy` and `capture`.
    notes_drawn: Mutex<Option<overlay::Drawn>>,
    /// Tells when the note markers have to be set again.
    note_watch: std::sync::Mutex<Option<note_watch::Watching>>,
    /// Wakes the frame stream once the density or the button changed, so
    /// a page that does not paint still gets a frame at the new density.
    restyled: Arc<tokio::sync::Notify>,
    /// The script writing back the sessionStorage of the unloaded tab this
    /// page replaced, until its first navigation is done.
    restoring_storage: std::sync::Mutex<Option<String>>,
}

/// What a tab showed before [`Shared::leave_held`].
struct Left {
    url: String,
    /// The revision of the blank page. `None` if the page did not leave.
    blank: Option<u64>,
}

/// A page on its way back to a tab that was left for `about:blank`.
struct Returning {
    /// Tells this load from the one of a later close.
    load: Arc<()>,
    url: String,
    /// The revision of the blank page, if it came to that.
    blank: Option<u64>,
    /// The load is over, with or without a page: a server can answer that
    /// there is none.
    ended: bool,
}

/// A density override: `scale` pixels per CSS pixel for a viewport of
/// `css` CSS pixels, its size when the override was set.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Scaled {
    scale: f64,
    css: [f64; 2],
}

/// A tab's screenshots of something else than the view. Chromium's own frames
/// show those too, with the part of the page that moved for one, and on a page
/// that stands still no other frame follows (#813).
#[derive(Clone, Copy, Default)]
struct Clips {
    /// Those whose page may not be as it was before.
    open: usize,
    over: u64,
    /// How many were over when the view was last known to show that
    /// ([`Tab::leave_clips`]).
    left: u64,
}

impl Tab {
    fn is_scaled(&self) -> bool {
        let scaled = self.scaled.lock().unwrap_or_else(|e| e.into_inner());
        scaled.is_some()
    }

    /// The size on record, and whether Chromium may have another
    /// ([`ViewportSizing`]).
    async fn recorded_size(&self) -> (Option<Viewport>, bool) {
        let sizing = self.sizing.lock().await;
        (sizing.explicit, sizing.unsure)
    }

    /// Has the frame stream take a picture at `size`, the tab's own again.
    fn owe_picture(&self, size: Scaled) {
        *self.resized.lock().unwrap_or_else(|e| e.into_inner()) = Some(size);
        self.restyled.notify_one();
    }

    /// Waits until the view shows the page as it was before its [`Clips`]. The
    /// caller holds the capture lock, so that no other opens.
    async fn leave_clips(&self, cdp: &Cdp) {
        let mut clips = self.clips.subscribe();
        let over = match clips.wait_for(|clips| clips.open == 0).await {
            Ok(clips) if clips.left != clips.over => clips.over,
            _ => return,
        };
        // The page has painted, but Chromium can still show the picture before
        // that. It shows the new one once a screenshot is done; what that one
        // has in it does not matter. None during a person's drag (`pressed`).
        if self.pressed.load(Ordering::Relaxed) {
            tokio::time::sleep(PRESSED_CLIP_WAIT).await;
        } else {
            let revision = self.revision.get();
            let picture = json!({ "format": "jpeg", "quality": 1 });
            self.captured.store(true, Ordering::Relaxed);
            let shot = cdp.call(Some(&self.session), "Page.captureScreenshot", picture);
            unless_left(|| self.revision.get() != revision, shot).await;
        }
        // Nothing changes for who waits for them.
        self.clips.send_if_modified(|clips| {
            clips.left = over;
            false
        });
    }
}

/// One of a tab's [`Clips`]. Dropped once the page was told to be as before, it
/// lasts until the page has painted that.
struct Clipping {
    /// Weak: a dialog can keep it waiting long after the workspace has ended.
    engine: Weak<Shared>,
    tab: Arc<Tab>,
}

impl Clipping {
    /// Before anything moves.
    fn new(engine: &Arc<Shared>, tab: &Arc<Tab>) -> Self {
        tab.clips.send_modify(|clips| clips.open += 1);
        Self {
            engine: Arc::downgrade(engine),
            tab: Arc::clone(tab),
        }
    }
}

impl Drop for Clipping {
    fn drop(&mut self) {
        let (engine, tab) = (Weak::clone(&self.engine), Arc::clone(&self.tab));
        // None while the program ends.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            painted_again(&engine, &tab).await;
            tab.clips.send_modify(|clips| {
                clips.open -= 1;
                clips.over += 1;
            });
        });
    }
}

/// [`Shared::paint`], after the dialog that is open or opens meanwhile: the
/// page does nothing until then.
async fn painted_again(engine: &Weak<Shared>, tab: &Tab) {
    let mut shown = tab.revision.dialog();
    while shown.wait_for(Option::is_none).await.is_ok()
        && let Some(engine) = engine.upgrade()
    {
        if !matches!(
            engine.paint(tab).await,
            Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_))
        ) {
            return;
        }
    }
}

#[derive(Default)]
struct ViewportSizing {
    explicit: Option<Viewport>,
    /// Chromium may have received a change whose reply never came.
    unsure: bool,
    automatic: Option<Scaled>,
    /// Window size before the override, unless a view supplies a newer one.
    initial_css: [f64; 2],
}

/// `device` after `update`: an omitted field stays, `default` clears it.
fn updated_device(device: DeviceEmulation, update: DeviceEmulation) -> DeviceEmulation {
    DeviceEmulation {
        touch: update
            .touch
            .or(device.touch)
            .filter(|value| *value != Touch::Default),
        user_agent: update
            .user_agent
            .or(device.user_agent)
            .filter(|value| *value != UserAgent::Default),
    }
}

/// The `Emulation.setUserAgentOverride` parameters that make the browser
/// `product` (`HeadlessChrome/157.0.1.2`) say it runs on an Android phone: the
/// reduced user agent Chrome sends there, and matching client hints.
fn mobile_user_agent(product: &str) -> Value {
    let version = product.rsplit('/').next().unwrap_or(product);
    let major = version.split('.').next().unwrap_or(version);
    let brands = |version: &str, other: &str| {
        json!([
            { "brand": "Chromium", "version": version },
            { "brand": "Not-A.Brand", "version": other },
        ])
    };
    json!({
        "userAgent": format!(
            "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/{major}.0.0.0 Mobile Safari/537.36"
        ),
        "platform": "Linux armv81",
        "userAgentMetadata": {
            "brands": brands(major, "99"),
            "fullVersionList": brands(version, "99.0.0.0"),
            "platform": "Android",
            "platformVersion": "10.0.0",
            "architecture": "",
            "model": "",
            "mobile": true,
        },
    })
}

/// Whether the page has, or gets after its dialog, the density that `set`
/// asked for ([`Shared::set_density`]).
fn density_taken(set: &Result<()>) -> bool {
    matches!(set, Ok(()) | Err(EngineError::DialogOpened(_)))
}

/// Fails with [`EngineError::DialogOpen`] while the page has a dialog open.
fn refuse_open(shown: &tokio::sync::watch::Receiver<Option<cdp::Shown>>) -> Result<()> {
    match &*shown.borrow() {
        Some(open) => Err(EngineError::DialogOpen(open.dialog.clone())),
        None => Ok(()),
    }
}

/// What a call fails with that needs the page of a tab whose close failed.
fn loads_again() -> EngineError {
    EngineError::Timeout(
        "closing the tab failed and its page has not loaded again; try again, or navigate the \
         tab"
        .into(),
    )
}

const COMPOSE: &str = "Input.imeSetComposition";

const EMULATE_MEDIA: &str = "Emulation.setEmulatedMedia";

/// The parameters of [`EMULATE_MEDIA`], which replaces the full list and
/// clears the features left out of it.
fn emulated(media: MediaFeatures) -> Value {
    let mut features = Vec::new();
    match media.color_scheme {
        Some(ColorScheme::Dark) => {
            features.push(json!({"name": "prefers-color-scheme", "value": "dark"}))
        }
        Some(ColorScheme::Light) => {
            features.push(json!({"name": "prefers-color-scheme", "value": "light"}))
        }
        Some(ColorScheme::Default) | None => {}
    }
    match media.reduced_motion {
        Some(ReducedMotion::Reduce) => {
            features.push(json!({"name": "prefers-reduced-motion", "value": "reduce"}))
        }
        Some(ReducedMotion::NoPreference) => {
            features.push(json!({"name": "prefers-reduced-motion", "value": "no-preference"}))
        }
        Some(ReducedMotion::Default) | None => {}
    }
    json!({ "features": features })
}

/// What a crash between the two answers of a device change leaves.
const ONLY_AGENT_CHANGED: &str = "the page crashed: its user agent changed, but touch did not";

/// What cancels the composition in the page. With none open, Chromium deletes
/// what is selected, and only the page knows that. With a range to replace it
/// first selects that, and this one is empty: the caret moves to the start of
/// the field and no text goes. An open composition ends as without the range.
fn cancel_composition() -> Value {
    json!({
        "text": "", "selectionStart": 0, "selectionEnd": 0,
        "replacementStart": 0, "replacementEnd": 0,
    })
}

/// Resolves with the dialog once the page has one open, at once if it has;
/// never when it does not.
async fn blocked(shown: &mut tokio::sync::watch::Receiver<Option<cdp::Shown>>) -> Dialog {
    if let Ok(open) = shown.wait_for(Option::is_some).await
        && let Some(open) = &*open
    {
        return open.dialog.clone();
    }
    std::future::pending().await
}

/// Runs `send` again for up to `within` while a navigation swaps the page's
/// renderer: Chromium then answers "Not attached to an active page".
async fn past_swap<T, F: Future<Output = Result<T>>>(
    within: Duration,
    send: impl Fn() -> F,
) -> Result<T> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match send().await {
            Err(EngineError::Engine(m))
                if m.contains("Not attached") && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            reply => return reply,
        }
    }
}

/// Sets a flag back to false when dropped.
struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// A close of the tab under way, until dropped.
struct Closing(Arc<Tab>);

impl Closing {
    fn start(tab: &Arc<Tab>) -> Self {
        tab.closing.send_modify(|n| *n += 1);
        Self(tab.clone())
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.closing.send_modify(|n| *n -= 1);
    }
}

/// A running recording: `stop` ends it, `done` finishes its file.
struct Recorder {
    stop: tokio::sync::oneshot::Sender<()>,
    done: tokio::task::JoinHandle<Result<Recording>>,
    restarts: Restarts,
    /// Notified once a picture is in the file.
    pictured: Arc<tokio::sync::Notify>,
}

fn held(log: &std::sync::Mutex<evidence::Log>) -> evidence::Held {
    let log = log.lock().unwrap_or_else(|e| e.into_inner());
    log.passwords.clone()
}

/// What the password fields of a tab held, and those of the tab it came from.
fn held_passwords(log: &std::sync::Mutex<evidence::Log>) -> passwords::Passwords {
    held(log).read()
}

fn lock_held(tab: &Tab) -> std::sync::MutexGuard<'_, Vec<HeldKey>> {
    tab.held.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_frames(tab: &Tab) -> std::sync::MutexGuard<'_, FrameWorlds> {
    tab.frame_worlds.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_rules(rules: &std::sync::Mutex<Rules>) -> std::sync::MutexGuard<'_, Rules> {
    rules.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_setup(
    setup: &std::sync::Mutex<test_setup::Active>,
) -> std::sync::MutexGuard<'_, test_setup::Active> {
    setup.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_button(tab: &Tab) -> std::sync::MutexGuard<'_, pointer::Button> {
    tab.button.lock().unwrap_or_else(|e| e.into_inner())
}

impl Tab {
    fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// The tab's `busy` lock, once the tab [`Self::shows_page`].
    async fn turn(&self) -> Result<OwnedMutexGuard<()>> {
        loop {
            let turn = self.with_page(&self.busy).await?;
            self.forget_refs_owed().await;
            // A close can have started while it waited for the refs.
            if !self.is_closing() && !self.is_returning() {
                self.not_closed()?;
                return Ok(turn);
            }
        }
    }

    /// `lock`, once the tab [`Self::shows_page`]. Does not hold it while it
    /// waits for that: a call that loads another page must get through.
    async fn with_page(&self, lock: &Arc<Mutex<()>>) -> Result<OwnedMutexGuard<()>> {
        loop {
            self.shows_page().await?;
            let guard = lock.clone().lock_owned().await;
            // Nothing is awaited from here on, or a close could start.
            if !self.is_closing() && !self.is_returning() {
                self.not_closed()?;
                return Ok(guard);
            }
        }
    }

    /// [`Self::turn`] of a call that may find the blank page of a close that
    /// failed: it loads another, or lets go of what is held down.
    async fn turn_on_any_page(&self) -> Result<OwnedMutexGuard<()>> {
        let turn = self.busy.clone().lock_owned().await;
        self.still_open().await?;
        self.forget_refs_owed().await;
        Ok(turn)
    }

    async fn forget_refs_owed(&self) {
        let mut refs = self.refs.lock().await;
        if self.forget.swap(false, Ordering::Relaxed) {
            refs.forget();
        }
    }

    /// Waits for a close under way, whose page may be the blank one of
    /// [`Shared::leave_held`], and fails if the tab closed. After a close that
    /// failed the caller goes on: what it lets go of must not stay.
    async fn still_open(&self) -> Result<()> {
        // Fails only without its sender, which the tab holds.
        let _ = self.closing.subscribe().wait_for(|n| *n == 0).await;
        self.not_closed()
    }

    fn not_closed(&self) -> Result<()> {
        if *self.open.lock().unwrap_or_else(|e| e.into_inner()) {
            Ok(())
        } else {
            Err(EngineError::UnknownTab(self.id.0.clone()))
        }
    }

    /// [`Self::still_open`], and after a close that failed also waits until the
    /// page it left shows again: nobody asked for the blank one.
    async fn shows_page(&self) -> Result<()> {
        let mut returning = self.returning.subscribe();
        loop {
            self.still_open().await?;
            if !self.is_returning() {
                return Ok(());
            }
            let ended = returning.wait_for(|now| now.as_ref().is_none_or(|now| now.ended));
            // Dropped at once: what it holds would block the next look at it.
            let late = tokio::time::timeout(NAVIGATION_TIMEOUT, ended)
                .await
                .is_err();
            // A close that started meanwhile ended it too.
            if late || (self.is_returning() && !self.is_closing()) {
                return Err(loads_again());
            }
        }
    }

    /// Whether the tab still shows the blank page of a close that failed, or
    /// the one that replaces it has not loaded yet.
    fn is_returning(&self) -> bool {
        let returning = self.returning.borrow();
        (returning.as_ref()).is_some_and(|now| !now.ended || now.blank == Some(self.revision.get()))
    }

    /// The address of the page it lost, while the tab is [`Self::is_returning`].
    fn lost_url(&self) -> Option<String> {
        let lost = self.is_returning();
        let returning = self.returning.borrow();
        lost.then(|| returning.as_ref().map(|now| now.url.clone()))?
    }

    /// Where to load the tab again, with `named` the address that Chromium
    /// names. That is none, or the blank page, until a first page is there.
    fn address(&self, named: &str) -> String {
        if let Some(lost) = self.lost_url() {
            return lost;
        }
        if !matches!(named, "" | "about:blank") {
            return named.to_owned();
        }
        (self.revision.opening_url()).unwrap_or_else(|| "about:blank".into())
    }

    fn is_closing(&self) -> bool {
        *self.closing.borrow() > 0
    }

    /// Input is about to reach the page. Recorded against the revision
    /// before it, so input that navigates leaves the new page untouched.
    fn mark_input(&self) {
        self.input_at.store(self.revision.get(), Ordering::Relaxed);
    }

    /// Whether the page got input since its last navigation.
    fn touched(&self) -> bool {
        self.input_at.load(Ordering::Relaxed) == self.revision.get()
    }

    fn idle_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(*self.last_used.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// A tab a call is using. Dropping it marks the tab used again, so the
/// time a long call runs never counts as idle.
struct InUse(Arc<Tab>);

impl std::ops::Deref for InUse {
    type Target = Tab;

    fn deref(&self) -> &Tab {
        &self.0
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.0.touch();
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.watcher.abort();
        // A closed tab's recording is discarded with its unfinished file.
        if let Some(r) = self.recording.try_lock().ok().and_then(|mut r| r.take()) {
            r.done.abort();
        }
        if let Some(p) = self
            .picking
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            p.task.abort();
        }
    }
}

/// Refs are scoped to a revision, even when Chromium restores a document
/// from the back-forward cache. Ref numbers never repeat within the tab.
#[derive(Default)]
struct Refs {
    next: u64,
    revision: u64,
    by_ref: HashMap<u64, Element>,
    /// By [`Element::loader`] and node.
    by_node: HashMap<(Option<String>, i64), u64>,
    picked: PickedRefs,
    /// A recording survives a hand back but pins only its original node.
    recording: Option<(String, Element)>,
}

impl Refs {
    fn enter(&mut self, revision: u64) {
        if self.revision != revision {
            self.revision = revision;
            self.forget();
            self.recording = None;
        }
    }

    fn assign(&mut self, element: impl Into<Element>) -> String {
        let element = element.into();
        let key = (element.loader().map(str::to_owned), element.node);
        let n = match self.by_node.get(&key) {
            Some(n) => *n,
            None => {
                self.next += 1;
                self.by_ref.insert(self.next, element);
                self.by_node.insert(key, self.next);
                self.next
            }
        };
        format!("e{n}")
    }

    /// Drops the refs into frame documents that are gone; they stay stale.
    fn retire(&mut self, gone: &HashSet<String>) {
        let kept = |loader: Option<&str>| loader.is_none_or(|l| !gone.contains(l));
        self.by_ref.retain(|_, element| kept(element.loader()));
        self.by_node
            .retain(|(loader, _), _| kept(loader.as_deref()));
    }

    /// Makes every issued ref stale; the counter goes on, so the same
    /// element gets a new number.
    fn forget(&mut self) {
        self.by_ref.clear();
        self.by_node.clear();
        self.picked.clear();
    }

    fn resolve(&self, r: &str) -> Result<Element> {
        let n = r
            .strip_prefix('e')
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| EngineError::UnknownRef(r.to_owned()))?;
        match self.by_ref.get(&n) {
            Some(element) => Ok(element.clone()),
            None if n >= 1 && n <= self.next => Err(EngineError::StaleRef(r.to_owned())),
            None => Err(EngineError::UnknownRef(r.to_owned())),
        }
    }

    fn recording_node(&mut self, r: &str) -> Result<Element> {
        if let Some((reference, node)) = &self.recording
            && reference == r
        {
            return Ok(node.clone());
        }
        let node = in_page(r, self.resolve(r)?)?;
        self.recording = Some((r.to_owned(), node.clone()));
        Ok(node)
    }
}

impl Shared {
    fn emit(&self, tab: &TabId, kind: TabEventKind) {
        let tab = tab.clone();
        let _ = self.events.send(TabEvent { tab, kind });
    }

    /// Unregisters loaded tab `id` if `target` is still its page, after the
    /// browser closed that page on its own (the page closed itself, or a
    /// close that timed out still ran). Sends its one `Closed` and nothing
    /// after it (#682). Called with the `tabs` lock held, as `registry`.
    fn forget_gone(&self, registry: &mut HashMap<String, Slot>, id: &str, target: &str) -> bool {
        if !matches!(registry.get(id), Some(Slot::Live(t)) if t.target == target) {
            return false;
        }
        let Some(Slot::Live(tab)) = registry.remove(id) else {
            unreachable!("checked under the registry lock")
        };
        tab.watcher.abort();
        *tab.open.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let reason = if tab.is_closing() {
            CloseReason::Client
        } else {
            CloseReason::Page
        };
        self.closed_by_browser(id, reason);
        true
    }

    /// Records tab `id`, already unregistered, as closed by the browser and
    /// sends its `Closed`. Called with the `tabs` lock held.
    fn closed_by_browser(&self, id: &str, reason: CloseReason) {
        let mut gone = self.gone.lock().unwrap_or_else(|e| e.into_inner());
        // A client that saw the `Closed` never closes the tab itself: keep
        // only the latest, far more than closes racing the browser's.
        if gone.len() == GONE_KEPT {
            gone.pop_front();
        }
        gone.push_back(id.to_owned());
        drop(gone);
        self.tab_closed(&TabId(id.to_owned()), reason);
    }

    fn tab_closed(&self, tab: &TabId, reason: CloseReason) {
        if let Some(files) = self.files.get() {
            files.close_tab(tab);
        }
        self.openers_lock().remove(&tab.0);
        self.behind_lock().remove(&tab.0);
        // Its trace ends with it.
        self.traced_lock().remove(&tab.0);
        self.lifecycle.emit(tab, TabLifecycleEvent::Closed(reason));
        self.emit(tab, TabEventKind::Closed);
    }

    fn openers_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, TabId>> {
        self.openers.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn behind_lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.behind.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn traced_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<evidence::Held>>> {
        self.traced.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The tab whose page opened `tab`, if a page did.
    fn opener(&self, tab: &TabId) -> Option<TabId> {
        self.openers_lock().get(&tab.0).cloned()
    }

    /// The registered tab showing `target`, if any, with its session.
    async fn tab_of_target(&self, target: &str) -> Option<(TabId, String)> {
        self.tabs
            .lock()
            .await
            .iter()
            .find_map(|(id, slot)| match slot {
                Slot::Live(t) if t.target == target => Some((TabId(id.clone()), t.session.clone())),
                _ => None,
            })
    }

    /// Whether tab `id` was closed by the browser; forgets it, so only the
    /// first client close after succeeds. Called with the `tabs` lock held.
    fn take_gone(&self, id: &str) -> bool {
        let mut gone = self.gone.lock().unwrap_or_else(|e| e.into_inner());
        match gone.iter().position(|g| g == id) {
            Some(i) => gone.remove(i).is_some(),
            None => false,
        }
    }

    /// URL and title of every page target in this context, by target id.
    async fn live_targets(&self) -> Result<HashMap<String, (String, String)>> {
        let reply = self
            .cdp
            .call(
                None,
                "Target.getTargets",
                json!({"filter":[{"type":"page"}]}),
            )
            .await
            .map_err(engine)?;
        // A malformed reply is an error, never evidence that tabs are gone:
        // callers unregister tabs whose target is missing from this map.
        let infos = reply
            .get("targetInfos")
            .and_then(Value::as_array)
            .ok_or_else(|| EngineError::Engine("Target.getTargets without targetInfos".into()))?;
        let mut live = HashMap::new();
        for t in infos {
            if t.get("browserContextId").and_then(Value::as_str) != Some(&self.context) {
                continue;
            }
            let info = (str_field(t, "url")?, str_field(t, "title")?);
            live.insert(str_field(t, "targetId")?, info);
        }
        Ok(live)
    }

    /// The tab's page, loaded again first if it was unloaded.
    async fn tab(self: &Arc<Self>, tab: &TabId) -> Result<InUse> {
        self.loaded(tab, false).await.map(|(tab, _)| tab)
    }

    async fn live_tab(&self, tab: &TabId) -> Result<Option<InUse>> {
        let live = self
            .slot(tab, |s| match s {
                Slot::Live(t) => Some(t.clone()),
                Slot::Unloaded(_) => None,
            })
            .await?;
        match live {
            Some(t) => self.awake(t).await.map(Some),
            None => Ok(None),
        }
    }

    /// [`Self::live_tab`], once an unload under way settled: one that fails puts
    /// the page back as it was.
    async fn settled_tab(&self, tab: &TabId) -> Result<Option<InUse>> {
        let state = |slot: &Slot| match slot {
            Slot::Live(t) => Ok(Some(t.clone())),
            Slot::Unloaded(p) if p.closing => Err(p.restoring.clone()),
            Slot::Unloaded(_) => Ok(None),
        };
        loop {
            match self.slot(tab, state).await? {
                Ok(None) => return Ok(None),
                Ok(Some(live)) => return self.awake(live).await.map(Some),
                Err(unloading) => drop(unloading.lock().await),
            }
        }
    }

    /// The loaded tab in use, woken first if it was frozen.
    async fn awake(&self, tab: Arc<Tab>) -> Result<InUse> {
        let tab = InUse(tab);
        self.thaw(&tab).await?;
        Ok(tab)
    }

    async fn traverse_tab(&self, tab: &TabId, offset: isize) -> Result<()> {
        let tab = self
            .live_tab(tab)
            .await?
            .ok_or_else(|| EngineError::NavigationFailed("no history entry".into()))?;
        let _busy = tab.turn().await?;
        self.traverse(&tab, offset).await
    }

    /// The tab's recorded evidence, loaded or not.
    async fn log(&self, tab: &TabId) -> Result<Arc<std::sync::Mutex<evidence::Log>>> {
        self.slot(tab, |s| match s {
            Slot::Live(t) => t.log.clone(),
            Slot::Unloaded(p) => p.log.clone(),
        })
        .await
    }

    /// The registered tab as it is now, without loading it.
    async fn slot<T>(&self, tab: &TabId, f: impl FnOnce(&Slot) -> T) -> Result<T> {
        self.tabs
            .lock()
            .await
            .get(&tab.0)
            .map(f)
            .ok_or_else(|| EngineError::UnknownTab(tab.0.clone()))
    }

    /// The loaded tab, loaded again first if it had been unloaded (at
    /// `about:blank` when `blank`, else at its last URL); the tab then
    /// reports the reload to the running operation and returns `true`.
    async fn loaded(self: &Arc<Self>, tab: &TabId, blank: bool) -> Result<(InUse, bool)> {
        let state = |slot: &Slot| match slot {
            Slot::Live(t) => Ok(t.clone()),
            Slot::Unloaded(p) => Err(p.restoring.clone()),
        };
        let (restoring, held, parked) = loop {
            let restoring = match self.slot(tab, state).await? {
                // Its page is left for good: another would close unruled.
                Ok(t) if t.is_closing() => {
                    return Err(EngineError::UnknownTab(tab.0.clone()));
                }
                Ok(t) => {
                    t.touch();
                    return self.awake(t).await.map(|t| (t, false));
                }
                Err(lock) => lock,
            };
            // Only calls on this tab wait; other tabs restore in parallel.
            let held = restoring.clone().lock_owned().await;
            let parked = self.slot(tab, |s| match s {
                Slot::Live(_) => None,
                // Parked anew meanwhile, it has another lock to wait for.
                Slot::Unloaded(p) if !Arc::ptr_eq(&p.restoring, &restoring) => None,
                Slot::Unloaded(p) => Some((
                    p.info.clone(),
                    p.log.clone(),
                    p.loading.clone(),
                    p.session_storage.clone(),
                    p.viewport,
                    p.media,
                    p.device,
                    p.network,
                    p.setup.clone(),
                    p.rules.clone(),
                )),
            });
            if let Some(parked) = parked.await? {
                break (restoring, held, parked);
            }
        };
        let (info, log, loading, session_storage, viewport, media, device, network, setup, rules) =
            parked;
        // Registered before the page exists, so a stop during target setup
        // ends the restore's load before it is sent.
        let wait = (!blank).then(|| loading.begin());
        let admission = self.admit(IN_USE_WAIT).await?;
        clast_browser_engine::may_start()?;
        // Closes the new page unless it gets registered, also when this
        // call fails or is cancelled.
        let mut guard = TargetGuard {
            cdp: self.cdp.clone(),
            target: Some(self.create_target().await?),
        };
        let target = guard.target.clone().unwrap_or_default();
        // Its events wait until it replaces the unloaded tab: one closed
        // meanwhile sends none after its `Closed` (Codex review on #673).
        let (registered, gate) = tokio::sync::oneshot::channel();
        let (mut fresh, _) = self
            .attach(tab, &target, log, Some(gate), info.revision + 1, None)
            .await?;
        lock_setup(&setup).agent = None;
        fresh.revision.share_setup(setup);
        fresh.revision.share_rules(rules);
        let fresh = Arc::new(fresh);
        guard.target = None;
        let mut restoring = Restoring {
            context: self.clone(),
            page: Some(fresh.clone()),
            restoring,
            held: Some(held),
            admission,
        };
        if let Some(viewport) = viewport {
            let stays = std::future::pending();
            self.override_viewport(&fresh, Some(viewport), stays)
                .await?;
        }
        if !media.is_empty() {
            self.override_media(&fresh, media).await?;
        }
        let ruled = !fresh.revision.rules().is_empty();
        if ruled {
            self.hold_requests(&fresh).await?;
            self.cdp.settle_hold(&fresh.session);
            self.bypass_workers(&fresh, true).await;
        }
        if !device.is_empty() {
            self.override_device(&fresh, device).await?;
        }
        if !network.is_online() {
            self.change_network(&fresh, network).await?;
        }
        let url = info.url;
        let shown = if blank { "about:blank" } else { url.as_str() };
        // Also for a blank load: the navigation the caller makes next may
        // stay on the origin.
        if let Some(storage) = &session_storage {
            self.restore_session_storage(&fresh, storage).await?;
        }
        self.change_place(&fresh, &Place::default()).await?;
        // After what the tab had, which is written only into empty storage.
        let waiting = fresh.revision.setup().restore();
        for waiting in waiting {
            self.register_setup(&fresh, &waiting.id, &waiting.item)
                .await?;
        }
        // Making the page took a moment. Refused here, the tab stays
        // unloaded with its address.
        clast_browser_engine::may_start()?;
        if let Some(wait) = wait {
            {
                let mut registry = self.tabs.lock().await;
                let Some(Slot::Unloaded(parked)) = registry.get_mut(&tab.0) else {
                    return Err(EngineError::UnknownTab(tab.0.clone()));
                };
                parked.restoring_page = Arc::downgrade(&fresh);
            }
            let navigated = self.navigate_registered(&fresh, &url, wait).await;
            self.restored_session_storage(&fresh).await;
            let mut dialog = false;
            if let Err(e) = navigated {
                // A page that no longer loads (server gone) still comes back
                // as the browser's error page. Unless a page is confirmed to
                // have committed, fail: the tab stays unloaded for a retry.
                // A stopped restore fails even after its commit, as the
                // stop promises.
                // Nor is there a page when its renderer died.
                if navigation::stopped(&e) || navigation::crashed(&e) {
                    return Err(e);
                }
                // A dialog while it loads is a restore that worked, as for
                // `open_tab`: the page is there, with the dialog on it.
                dialog = matches!(e, EngineError::DialogOpened(_) | EngineError::DialogOpen(_));
                if !dialog {
                    let committed = self.main_frame(&fresh).await.is_ok_and(|frame| {
                        str_field(&frame, "url").is_ok_and(|url| url != "about:blank")
                    });
                    if !committed {
                        return Err(e);
                    }
                }
            }
            if !dialog {
                self.forget_initial_blank(&fresh).await?;
            }
        }
        let mut refs = fresh.refs.lock().await;
        let mut registry = self.tabs.lock().await;
        match registry.remove(&tab.0) {
            Some(Slot::Unloaded(parked)) => {
                *refs = parked.refs;
                drop(refs);
                // Idle counts from now, not from before a slow load.
                fresh.touch();
                clast_browser_engine::report_reload(shown.to_owned());
                fresh.revision.setup().restored();
                registry.insert(tab.0.clone(), Slot::Live(fresh.clone()));
                // With the registry locked, so the tab is never counted twice.
                restoring.page = None;
                drop(restoring);
                let _ = registered.send(());
                Ok((InUse(fresh), true))
            }
            other => {
                // Closed while it was loading again: this closes the page.
                if let Some(slot) = other {
                    registry.insert(tab.0.clone(), slot);
                }
                Err(EngineError::UnknownTab(tab.0.clone()))
            }
        }
    }

    /// Closes a page an unloaded tab was loading again in ([`Restoring`]).
    async fn give_up(&self, page: &Tab) {
        if page.revision.setup().writes_storage() {
            // Nothing new starts, and the reply comes after what runs now.
            let ended = async {
                let _ = self.call_any(page, "Page.stopLoading", json!({})).await;
                let nothing = json!({ "expression": "0" });
                let _ = self.call_any(page, "Runtime.evaluate", nothing).await;
            };
            let _ = tokio::time::timeout(GIVE_UP_WITHIN, ended).await;
        }
        self.leave_held(page).await;
        let _ = self.close_page(&page.target).await;
        for _ in 0..100 {
            match self.live_targets().await {
                Ok(live) if live.contains_key(&page.target) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                _ => return,
            }
        }
    }

    /// Unloads one tab if no call uses it. The tab is parked first, with
    /// its restore lock held until the close settles: a call that wants it
    /// meanwhile waits on that lock, never on the whole registry. Returns
    /// whether it unloaded, or `None` when a call used it and nothing was
    /// tried. Runs as its own task: a parked tab is always settled, even when
    /// the call that started the unload is dropped.
    /// `by_timer` spares a touched tab: only the loaded-tab cap unloads one.
    /// With `stuck`, only while the tab still shows that page.
    async fn unload(
        self: &Arc<Self>,
        id: &str,
        target: &str,
        idle: Duration,
        by_timer: bool,
        stuck: Option<&page_script::StuckPage>,
    ) -> Option<bool> {
        let (this, id, target) = (self.clone(), id.to_owned(), target.to_owned());
        let stuck = stuck.cloned();
        tokio::spawn(async move {
            this.unload_now(&id, &target, idle, by_timer, stuck.as_ref())
                .await
        })
        .await
        .unwrap_or(Some(false))
    }

    async fn unload_now(
        &self,
        id: &str,
        target: &str,
        idle: Duration,
        by_timer: bool,
        stuck: Option<&page_script::StuckPage>,
    ) -> Option<bool> {
        let restoring: Arc<Mutex<()>> = Arc::default();
        let _held = restoring.clone().lock_owned().await;
        let parked = self.park(id, target, idle, by_timer, stuck, &restoring);
        let mut tab = parked.await?;
        self.settle_pick_on_unload(&mut tab, &TabId(id.to_owned()))
            .await;
        // Read while no call can change the page: what it shows now.
        let left_stuck = tab.page_script_stuck.get_mut();
        let left_stuck = left_stuck.unwrap_or_else(|e| e.into_inner()).clone();
        let left_stuck = left_stuck.filter(|page| page.revision == tab.revision.get());
        let last = match self.last_info(target, left_stuck.as_ref()).await {
            Ok((named, title)) => {
                let url = tab.address(&named);
                // A page still on its way stored nothing, and does not answer.
                let session_storage = if url == named || tab.is_returning() {
                    self.session_storage(&tab, &url).await
                } else {
                    None
                };
                Some(LastShown {
                    session_storage,
                    url,
                    title,
                    revision: tab.revision.get(),
                })
            }
            Err(_) => None,
        };
        let left = match &last {
            Some(_) => self.leave_held(&tab).await,
            None => None,
        };
        let closed = match &last {
            Some(_) => self.close_page(target).await.is_ok(),
            None => false,
        };
        // A close can take effect although its reply failed.
        let gone = closed
            || self
                .live_targets()
                .await
                .is_ok_and(|l| !l.contains_key(target));
        // Before the registry is locked, for no other tab waits on this one's
        // page; its own calls wait for the restore lock.
        if !gone && let Some(left) = left {
            self.come_back(&tab, left).await;
        }
        Some(self.settle_unload(id, tab, &restoring, last, gone).await)
    }

    /// [`Shared::target_info`] of a tab that unloads. Chromium names no URL
    /// while one document replaces another.
    async fn last_info(
        &self,
        target: &str,
        stuck: Option<&page_script::StuckPage>,
    ) -> Result<(String, String)> {
        let (url, title) = self.target_info(target).await?;
        match stuck {
            Some(page) if url.is_empty() => Ok((page.url.clone(), title)),
            _ => Ok((url, title)),
        }
    }

    /// Takes the tab out of the registry if no call uses it and leaves it
    /// parked there as still closing, until [`Self::settle_unload`].
    async fn park(
        &self,
        id: &str,
        target: &str,
        idle: Duration,
        by_timer: bool,
        stuck: Option<&page_script::StuckPage>,
        restoring: &Arc<Mutex<()>>,
    ) -> Option<Tab> {
        // Shown while it is parked; refreshed once no call can change the
        // page.
        let (url, title) = self.last_info(target, stuck).await.ok()?;
        // Under the registry lock: a person's load, which holds no call, can
        // have left the page meanwhile, or be about to once it crashed.
        let left = |t: &Tab| {
            stuck.is_some_and(|page| {
                t.revision.get() != page.revision
                    || (self.cdp.crashed(&t.session) && t.revision.opening())
            })
        };
        let mut registry = self.tabs.lock().await;
        if !matches!(registry.get(id), Some(Slot::Live(t))
            if t.target == target && unused(t, idle) && !(by_timer && t.touched()) && !left(t))
        {
            return None;
        }
        let Some(Slot::Live(tab)) = registry.remove(id) else {
            return None;
        };
        // One reference, checked under the lock: nobody else holds it.
        let mut tab = match Arc::try_unwrap(tab) {
            Ok(tab) => tab,
            Err(shared) => {
                registry.insert(id.to_owned(), Slot::Live(shared));
                return None;
            }
        };
        let url = tab.address(&url);
        let mut refs = std::mem::take(tab.refs.get_mut());
        if std::mem::take(tab.forget.get_mut()) {
            refs.forget();
        }
        let parked = Parked {
            info: TabInfo {
                url,
                title,
                revision: tab.revision.get(),
                can_go_back: false,
                can_go_forward: false,
                opener: None,
            },
            refs,
            log: tab.log.clone(),
            restoring: restoring.clone(),
            restoring_page: Weak::new(),
            loading: Arc::default(),
            closing: true,
            session_storage: None,
            viewport: tab.sizing.get_mut().explicit,
            media: *tab.media.get_mut().unwrap_or_else(|e| e.into_inner()),
            device: *tab.device.get_mut().unwrap_or_else(|e| e.into_inner()),
            network: tab.revision.network(),
            setup: tab.revision.shared_setup(),
            rules: tab.revision.shared_rules(),
        };
        registry.insert(id.to_owned(), Slot::Unloaded(Box::new(parked)));
        Some(tab)
    }

    /// Ends the unload of a tab that [`Self::park`] took out: it stays
    /// unloaded if its page is `gone`, else it is back as it was. Returns
    /// whether it unloaded.
    async fn settle_unload(
        &self,
        id: &str,
        mut tab: Tab,
        restoring: &Arc<Mutex<()>>,
        last: Option<LastShown>,
        mut gone: bool,
    ) -> bool {
        let mut registry = self.tabs.lock().await;
        // The page can go after the browser was asked about it. Its watcher
        // may have found the tab parked then and never looks again. Without
        // its session a page that was asked to close is of no use, even if it
        // is still there because another inspector took it over.
        if !gone && last.is_some() && tab.revision.detached() {
            let target = json!({ "targetId": tab.target });
            self.cdp.send_and_forget(None, "Target.closeTarget", target);
            gone = true;
        }
        if gone {
            // Its page is gone: its watcher sends nothing more, also not
            // after a close of the parked tab (round 3 on #673), which
            // needs this registry lock.
            *tab.open.lock().unwrap_or_else(|e| e.into_inner()) = false;
        }
        let ours = matches!(registry.get(id), Some(Slot::Unloaded(p)) if Arc::ptr_eq(&p.restoring, restoring));
        match (ours, gone, last) {
            (true, true, Some(last)) => {
                if let Some(Slot::Unloaded(p)) = registry.get_mut(id) {
                    p.info.url = last.url;
                    p.info.title = last.title;
                    p.info.revision = last.revision;
                    p.closing = false;
                    p.session_storage = last.session_storage;
                }
                true
            }
            (true, true, None) => {
                // The page went away on its own before it could be read:
                // nothing to reload, like a page that closed itself.
                registry.remove(id);
                self.closed_by_browser(id, CloseReason::Page);
                false
            }
            (true, false, _) => {
                // Still open: put it back as it was.
                if let Some(Slot::Unloaded(p)) = registry.remove(id) {
                    *tab.refs.get_mut() = p.refs;
                }
                tab.revision.setup().restored();
                registry.insert(id.to_owned(), Slot::Live(Arc::new(tab)));
                false
            }
            (false, _, _) => {
                // Closed by its client meanwhile: its page must go too.
                drop(registry);
                if !gone {
                    self.close_target(&tab.target).await;
                }
                false
            }
        }
    }

    fn budget(&self) -> std::sync::MutexGuard<'_, Budget> {
        self.budget.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Room for one more loaded tab under the budget: while the cap is
    /// reached, unloads the loaded tab no call is using that has been idle
    /// longest. A tab whose page is still closing counts as loaded; with
    /// no other tab to unload, this waits for that close. Fails with
    /// [`EngineError::OverBudget`] when every loaded tab is still in use
    /// after `wait`.
    async fn admit(self: &Arc<Self>, wait: Duration) -> Result<Admission<'_>> {
        let give_up = Instant::now() + wait;
        // Whether each tab tried can be tried again.
        let mut tried: HashMap<String, bool> = HashMap::new();
        let mut reconciled = false;
        loop {
            let (max, victim, closing) = {
                let registry = self.tabs.lock().await;
                let mut budget = self.budget();
                let Some(max) = budget.max else {
                    return Ok(Admission(None));
                };
                let loaded = registry.values().filter(|s| s.holds_page()).count();
                if loaded + budget.loading < max {
                    budget.loading += 1;
                    return Ok(Admission(Some(&self.budget)));
                }
                let now = Instant::now();
                let victim = registry
                    .iter()
                    .filter_map(|(id, slot)| match slot {
                        Slot::Live(t) if !tried.contains_key(id) && unused(t, Duration::ZERO) => {
                            Some((t.idle_for(now), id.clone(), t.target.clone()))
                        }
                        _ => None,
                    })
                    .max_by_key(|(idle, id, _)| (*idle, std::cmp::Reverse(tab_number(id))));
                let closing = registry.values().find_map(|slot| match slot {
                    Slot::Unloaded(p) if p.closing => Some(p.restoring.clone()),
                    _ => None,
                });
                let closing = closing.or_else(|| budget.leaving.first().cloned());
                (max, victim, closing)
            };
            let Some((_, id, target)) = victim else {
                match closing {
                    // Its unload, or the restore given up, holds this lock
                    // until the close settles.
                    Some(lock) => {
                        drop(lock.lock().await);
                        continue;
                    }
                    // A page that went away on its own still has a loaded
                    // registration; forget those once, then count again.
                    None if !reconciled => {
                        reconciled = true;
                        if self.forget_gone_targets().await {
                            tried.clear();
                        }
                        continue;
                    }
                    // A call that took a tab from its unload may be done
                    // with it by then too. A tab whose page did not close is
                    // left alone.
                    None if Instant::now() < give_up => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        tried.retain(|_, again| !*again);
                        continue;
                    }
                    None => return Err(EngineError::OverBudget(max)),
                }
            };
            // Unloaded or not (a call took it meanwhile), another tab is
            // tried first; the count is taken anew.
            let unloaded = self.unload(&id, &target, Duration::ZERO, false, None);
            let in_use = unloaded.await.is_none();
            tried.insert(id, in_use);
        }
    }

    /// Unregisters loaded tabs whose page the browser no longer has (it
    /// closed itself, or a timed-out close still ran), as `list_tabs` does.
    /// Returns whether any went.
    async fn forget_gone_targets(&self) -> bool {
        let known: Vec<(String, String)> = self
            .tabs
            .lock()
            .await
            .iter()
            .filter_map(|(id, slot)| match slot {
                Slot::Live(t) => Some((id.clone(), t.target.clone())),
                Slot::Unloaded(_) => None,
            })
            .collect();
        let Ok(live) = self.live_targets().await else {
            return false;
        };
        let mut registry = self.tabs.lock().await;
        let mut forgot = false;
        for (id, target) in known {
            if !live.contains_key(&target) {
                forgot |= self.forget_gone(&mut registry, &id, &target);
            }
        }
        forgot
    }

    async fn target_info(&self, target: &str) -> Result<(String, String)> {
        let reply = self
            .cdp
            .call(None, "Target.getTargetInfo", json!({ "targetId": target }))
            .await
            .map_err(engine)?;
        let info = reply
            .get("targetInfo")
            .ok_or_else(|| EngineError::Engine("CDP reply without targetInfo".into()))?;
        Ok((str_field(info, "url")?, str_field(info, "title")?))
    }

    /// The sessionStorage of the page's top-level origin, `url`'s, read
    /// through the inspector so no page script can change what is read.
    /// `None` when it is empty or not read within [`SESSION_STORAGE_WITHIN`].
    async fn session_storage(&self, tab: &Tab, url: &str) -> Option<SessionStorage> {
        let origin = site_data::origin(url)?;
        let storage = json!({ "storageId": { "securityOrigin": origin, "isLocalStorage": false } });
        let read = self.call_any(tab, "DOMStorage.getDOMStorageItems", storage);
        let mut reply = tokio::time::timeout(SESSION_STORAGE_WITHIN, read)
            .await
            .ok()?
            .ok()?;
        let items: Vec<(String, String)> =
            serde_json::from_value(reply.get_mut("entries")?.take()).ok()?;
        (!items.is_empty()).then_some((origin, items))
    }

    /// Has the next top-level document of `tab` on the origin of `storage`
    /// write its items back before its own scripts run. Once: the script
    /// goes when that document commits, so a page that takes the items and
    /// redirects within the origin does not get them back (Codex review on
    /// #321), and at the latest with [`Shared::restored_session_storage`].
    async fn restore_session_storage(
        &self,
        tab: &Arc<Tab>,
        storage: &SessionStorage,
    ) -> Result<()> {
        let (origin, items) = storage;
        let source = format!(
            "if (window === top && location.origin === {} && sessionStorage.length === 0) \
             for (const [k, v] of {}) sessionStorage.setItem(k, v);",
            json!(origin),
            json!(items),
        );
        let mut events = self.cdp.subscribe();
        let added = self
            .call_any(
                tab,
                "Page.addScriptToEvaluateOnNewDocument",
                // Not among the page's scripts, which `scripts` shows.
                json!({ "source": source, "worldName": test_setup::WORLD }),
            )
            .await?;
        let script = str_field(&added, "identifier")?;
        *tab.restoring_storage
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(script);
        let (cdp, origin, page) = (self.cdp.clone(), origin.clone(), Arc::downgrade(tab));
        tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                let Some(tab) = page.upgrade() else { return };
                let frame = &event.params["frame"];
                if event.session.as_deref() != Some(&tab.session)
                    || event.method != "Page.frameNavigated"
                    || frame.get("parentId").is_some()
                {
                    continue;
                }
                let at = frame["url"].as_str().and_then(site_data::origin);
                let mut restoring = tab
                    .restoring_storage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if restoring.is_some() && at.as_deref() != Some(origin.as_str()) {
                    continue;
                }
                if let Some(script) = restoring.take() {
                    let script = json!({ "identifier": script });
                    cdp.send_and_forget(
                        Some(&tab.session),
                        "Page.removeScriptToEvaluateOnNewDocument",
                        script,
                    );
                }
                return;
            }
        });
        Ok(())
    }

    /// Ends [`Shared::restore_session_storage`] for `tab`, if it runs.
    async fn restored_session_storage(&self, tab: &Tab) {
        let script = tab
            .restoring_storage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(script) = script {
            let script = json!({ "identifier": script });
            let removed = self.call_any(tab, "Page.removeScriptToEvaluateOnNewDocument", script);
            let _ = removed.await;
        }
    }

    /// A new blank page target in this context. If the reply only comes
    /// after the deadline, what it created is closed: the caller already
    /// got an error.
    async fn create_target(&self) -> Result<String> {
        let cdp = self.cdp.clone();
        let close_late: cdp::Late = Box::new(move |reply| {
            if let Some(target) = reply.get("targetId").and_then(Value::as_str) {
                cdp.send_and_forget(None, "Target.closeTarget", json!({ "targetId": target }));
            }
        });
        let making = MakingPage::new(&self.own_pages);
        let target = self
            .cdp
            .call_creating(
                None,
                "Target.createTarget",
                json!({ "url": "about:blank", "browserContextId": self.context }),
                close_late,
            )
            .await
            .map_err(engine)?;
        let target = str_field(&target, "targetId")?;
        making.made(&target);
        Ok(target)
    }

    /// Has the browser close the page `target`, and sees to it that it does.
    async fn close_page(&self, target: &str) -> std::result::Result<(), CdpError> {
        #[cfg(test)]
        if self.closes_fail.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            return Err(CdpError::new("a test keeps the page"));
        }
        let page = json!({ "targetId": target });
        self.cdp.call(None, "Target.closeTarget", page).await?;
        self.cdp.page_closes(target);
        follow_close(&self.cdp, target.to_owned());
        Ok(())
    }

    /// Closes the page of loaded tab `tab`, and unregisters it.
    async fn close_live(&self, tab: &TabId, entry: &Tab) -> Result<()> {
        let _turn = entry.closes.lock().await;
        let left = self.leave_held(entry).await;
        let closed = self.close_page(&entry.target).await;
        if let Err(e) = closed {
            let live = self.live_targets().await;
            // It can take effect although its reply failed.
            let gone = |live: &HashMap<_, _>| !live.contains_key(&entry.target);
            if !live.as_ref().is_ok_and(gone) {
                if let Some(left) = left {
                    self.come_back(entry, left).await;
                    entry.revision.setup().restored();
                }
                live?;
                return Err(engine(e));
            }
        }
        let mut registry = self.tabs.lock().await;
        if registry.remove(&tab.0).is_some() {
            // A call in flight may hold the tab a while longer; its page
            // sends nothing after the close, not even from a watcher that
            // is sending right now.
            entry.watcher.abort();
            let mut open = entry.open.lock().unwrap_or_else(|e| e.into_inner());
            *open = false;
            self.tab_closed(tab, CloseReason::Client);
        } else {
            // Its detach was seen first and already sent the one `Closed`.
            self.take_gone(&tab.0);
        }
        Ok(())
    }

    /// Leaves the page of a tab with request rules before its target closes, and
    /// returns its address if it had to. Chromium holds no request of a page once that
    /// happens, so what the page sends as it goes (`sendBeacon`) would miss the
    /// rules. A page that will not leave closes as it is.
    async fn leave_held(&self, tab: &Tab) -> Option<Left> {
        // A page that crashed sends nothing more.
        if tab.revision.rules().is_empty() || self.cdp.crashed(&tab.session) {
            return None;
        }
        let (url, shown) = match tab.lost_url() {
            // It shows the blank page of the close before.
            Some(url) => (url, None),
            None => {
                let shown = Some(tab.revision.get());
                (self.target_info(&tab.target).await.ok()?.0, shown)
            }
        };
        // Nobody hears of the blank page.
        tab.leaving.store(true, Ordering::Relaxed);
        let mut scripts = tab.revision.setup().leave();
        let gone = async {
            loop {
                let away = async {
                    // The blank page is none of the tab's: no setup for it.
                    while let Some(script) = scripts.last() {
                        let script = json!({ "identifier": script });
                        let gone = self.call(tab, test_setup::REMOVE, script).await;
                        if let Err(EngineError::DialogOpen(d) | EngineError::DialogOpened(d)) = gone
                        {
                            return Err(EngineError::DialogOpen(d));
                        }
                        scripts.pop();
                    }
                    let blank = json!({ "url": "about:blank" });
                    self.call(tab, "Page.navigate", blank).await
                };
                let (Err(EngineError::DialogOpen(d)) | Err(EngineError::DialogOpened(d))) =
                    away.await
                else {
                    break;
                };
                // The tab closes whatever the page asks.
                let yes = json!({ "accept": true });
                let _ = self.call_any(tab, "Page.handleJavaScriptDialog", yes).await;
                if d.kind == DialogKind::BeforeUnload {
                    break;
                }
            }
            self.documents_arrive(tab).await?;
            tab.revision.expect_probe();
            let (method, params) = request_rules::probe();
            self.call(tab, method, params).await?;
            tab.revision.probed().await;
            Ok::<_, EngineError>(())
        };
        let _ = tokio::time::timeout(LEAVE_TIMEOUT, gone).await;
        let now = Some(tab.revision.get());
        let blank = now.filter(|_| now != shown);
        Some(Left { url, blank })
    }

    /// Brings the page of `left` back to a tab that was left and did not close.
    /// Waits only a while, for an unload that fails holds up others; calls on
    /// the tab wait on ([`Tab::shows_page`]).
    /// What setup it takes is the tab's for good once the caller, who keeps
    /// the page, says [`test_setup::Active::restored`].
    async fn come_back(&self, tab: &Tab, Left { url, blank }: Left) {
        let waiting = tab.revision.setup().restore();
        for waiting in waiting {
            let _ = self.register_setup(tab, &waiting.id, &waiting.item).await;
        }
        tab.leaving.store(false, Ordering::Relaxed);
        let ours = Arc::new(());
        tab.returning.send_replace(Some(Returning {
            load: ours.clone(),
            url: url.clone(),
            blank,
            ended: false,
        }));
        let (cdp, session) = (self.cdp.clone(), tab.session.clone());
        let (settled, tab) = (tab.revision.settled(), tab.returning.clone());
        let page = json!({ "url": url });
        let (answered, answer) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            // Answered once the server has, or another load or the tab's end
            // took its place.
            let _ = cdp
                .call_within(Some(&session), "Page.navigate", page, RETURN_TIMEOUT)
                .await;
            let _ = answered.send(());
            let _ = tokio::time::timeout(LEAVE_TIMEOUT, settled).await;
            tab.send_modify(|now| {
                if let Some(now) = now.as_mut().filter(|now| Arc::ptr_eq(&now.load, &ours)) {
                    now.ended = true;
                }
            });
        });
        let _ = tokio::time::timeout(LEAVE_TIMEOUT, answer).await;
    }

    /// Best effort: a page no client can reach must not stay open.
    async fn close_target(&self, target: &str) {
        let _ = self
            .cdp
            .call(None, "Target.closeTarget", json!({ "targetId": target }))
            .await;
    }

    /// Freezes the page if it is still unused, with the caller holding the
    /// one other reference; returns whether it froze. A running pick waits
    /// for a click, so its page stays awake.
    async fn freeze(&self, tab: &Arc<Tab>, idle: Duration) -> Result<bool> {
        let mut frozen = tab.frozen.lock().await;
        let picking = tab
            .picking
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        // A page that crashed runs nothing to stop.
        let crashed = self.cdp.crashed(&tab.session);
        // It would answer none of this.
        let opening = tab.revision.opens_first_page();
        if *frozen || picking || crashed || opening || !unused_but(tab, idle, 1) {
            return Ok(false);
        }
        // Marked first: a freeze whose reply times out may still reach the
        // page, and waking a page that is awake does no harm.
        *frozen = true;
        // Before the page is hidden: a document on its way would show it.
        tab.revision.show_later(false);
        // The emulation of an earlier wake keeps the page shown, and
        // Chromium freezes only a hidden page, without an error.
        let hidden = json!({ "enabled": false });
        self.call_any(tab, "Emulation.setFocusEmulationEnabled", hidden)
            .await?;
        let state = json!({ "state": "frozen" });
        self.call_any(tab, "Page.setWebLifecycleState", state)
            .await?;
        Ok(true)
    }

    /// Wakes a frozen page before a call uses it. Freezing also hides the
    /// page, and making it active again leaves it hidden, its timers
    /// throttled and no animation frames running; focus emulation shows it
    /// again, as headless pages are shown before any freeze.
    async fn thaw(&self, tab: &Tab) -> Result<()> {
        let mut frozen = tab.frozen.lock().await;
        if !*frozen {
            return Ok(());
        }
        let active = json!({ "state": "active" });
        self.call_any(tab, "Page.setWebLifecycleState", active)
            .await?;
        let (method, params) = cdp::show();
        match self.call_any(tab, method, params).await {
            Ok(_) => {}
            // No page to show. The call that loads one must get through, and
            // that page comes up hidden.
            Err(EngineError::PageCrashed) => tab.revision.show_later(true),
            Err(e) => return Err(e),
        }
        *frozen = false;
        Ok(())
    }

    /// Waits until the tab of the last click with keys held or the middle
    /// button is one, for input that begins or ends another click: Chromium
    /// tells of the link only after it answered the input, and names no opener
    /// for the page. With `opens`, for such a click itself, the turn to hold for
    /// [`Shared::settle_link`].
    async fn press_turn(&self, opens: bool) -> Option<OwnedMutexGuard<()>> {
        self.settling.get()?;
        let turn = self.linking.clone().lock_owned();
        let turn = tokio::time::timeout(LINK_SETTLES_WITHIN, turn).await.ok()?;
        opens.then_some(turn)
    }

    /// Ends `turn` once each page that the click opened is a tab or gone.
    fn settle_link(&self, session: &str, turn: Option<OwnedMutexGuard<()>>) {
        let (Some(turn), Some(settling)) = (turn, self.settling.get().cloned()) else {
            return;
        };
        let (cdp, session) = (self.cdp.clone(), session.to_owned());
        tokio::spawn(async move {
            let settled = async {
                // What a page told before its answer comes before that.
                let sessions = cdp.page_sessions(&session);
                let answers = sessions.iter().map(|session| {
                    let nothing = json!({ "expression": "0" });
                    cdp.call(Some(session), "Runtime.evaluate", nothing)
                });
                join_all(answers).await;
                let (asks, settled) = tokio::sync::oneshot::channel();
                let _ = settling.send(asks);
                let _ = settled.await;
            };
            let _ = tokio::time::timeout(LINK_SETTLES_WITHIN, settled).await;
            drop(turn);
        });
    }

    /// [`cdp::Cdp::call`] on the tab's page for any input ([`Shared::press_turn`]).
    async fn call_input(
        &self,
        tab: &Tab,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, CdpError> {
        let turn = match cdp::Press::of(method, &params) {
            cdp::Press::Neither => None,
            cdp::Press::Begins => self.press_turn(false).await,
            cdp::Press::Opens(method) => {
                // Dropped while it waits, the button or key still comes up.
                let release = Undo::new(&self.cdp, tab, method, params.clone());
                let turn = self.press_turn(true).await;
                release.disarm();
                turn
            }
        };
        let reply = self.cdp.call(Some(&tab.session), method, params).await;
        self.settle_link(&tab.session, turn);
        reply
    }

    /// A call on the tab's page, [`Shared::unless_dialog`].
    async fn call(&self, tab: &Tab, method: &str, params: Value) -> Result<Value> {
        let sent = self.call_input(tab, method, params);
        self.unless_dialog(tab, async { sent.await.map_err(engine) })
            .await
    }

    /// [`Shared::call`] whose [`EngineError::DialogOpened`] also says that
    /// Chromium got the command.
    async fn call_sent(&self, tab: &Tab, method: &'static str, params: Value) -> Result<Value> {
        let mut shown = tab.revision.dialog();
        refuse_open(&shown)?;
        Deferred::new(&self.cdp, tab).flush();
        let sent = self.cdp.ask(&tab.session, (method, params));
        tokio::select! {
            biased;
            dialog = blocked(&mut shown) => match self.cdp.crashed(&tab.session) {
                true => Err(EngineError::PageCrashed),
                false => Err(EngineError::DialogOpened(dialog)),
            },
            reply = cdp::answer(sent, self.cdp.timeout()) => reply.map_err(engine),
        }
    }

    /// A call a dialog does not cut short, as it does [`Shared::call`]: the
    /// answer to the dialog, or cleanup that must go on (a trace's end).
    async fn call_any(&self, tab: &Tab, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call(Some(&tab.session), method, params)
            .await
            .map_err(engine)
    }

    async fn answer_shown(
        &self,
        id: &TabId,
        expected: Option<u64>,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        let none = || EngineError::NoDialog(id.0.clone());
        let tab = self.live_tab(id).await?.ok_or_else(none)?;
        let mut shown = tab.revision.dialog();
        let open = shown.borrow().clone().ok_or_else(none)?;
        if expected.is_some_and(|id| id != open.id) {
            return Err(none());
        }
        let mut params = json!({ "accept": accept });
        // OK on a prompt without text keeps the default it shows, as a
        // person's does; the page's own text, not the display copy.
        let default = (accept && open.dialog.kind == DialogKind::Prompt)
            .then_some(open.default_answer.as_deref())
            .flatten();
        if let Some(text) = text.or(default) {
            params["promptText"] = json!(text);
        }
        // CDP takes no dialog ID. This can only refuse a replacement
        // already reported before the command is sent.
        if expected.is_some_and(|id| {
            shown
                .borrow()
                .as_ref()
                .is_none_or(|current| current.id != id)
        }) {
            return Err(none());
        }
        // Not through `call`: this is the one call a dialog must not stop.
        if let Err(e) = self
            .call_any(&tab, "Page.handleJavaScriptDialog", params)
            .await
        {
            // Closed by the person or the page since the check, and its
            // close event never came: the state was stale.
            return Err(match e {
                EngineError::Engine(m) if m.contains("No dialog") => {
                    tab.revision.forget_dialog(open.id);
                    none()
                }
                e => e,
            });
        }
        // Chromium reports the close right after the answer; a change that
        // follows must not still see the dialog, nor lose a new one the page
        // opens at once (`id` tells them apart). Without the report the
        // answer stands, so the state is dropped here.
        let gone = shown.wait_for(|d| d.as_ref().is_none_or(|d| d.id != open.id));
        if tokio::time::timeout(Duration::from_secs(2), gone)
            .await
            .is_err()
        {
            tab.revision.forget_dialog(open.id);
        }
        Ok(())
    }

    async fn start_screencast(&self, tab: &Tab, max_side: u32) -> Result<()> {
        let start = || self.call(tab, "Page.startScreencast", screencast(max_side));
        past_swap(SCREENCAST_WAIT, start).await.map(drop)
    }

    /// Ends `recorder`, taken from the tab's `slot`. The slot is held until
    /// Chromium has stopped: the stop must not reach a screencast that
    /// starts next.
    async fn stop_recording(
        &self,
        tab: &Tab,
        recorder: Recorder,
        slot: tokio::sync::OwnedMutexGuard<Option<Recorder>>,
    ) -> Result<Recording> {
        // A page that just loaded again after a crash can still owe the
        // recording its only picture.
        let _ = tokio::time::timeout(FIRST_FRAME_WAIT, recorder.pictured.notified()).await;
        recorder.restarts.end().await;
        // Stopped first, so a frame still on its way reaches the route
        // (and the movie) instead of the broadcast every tab reads.
        let _ = self.call_any(tab, "Page.stopScreencast", json!({})).await;
        drop(slot);
        let _ = recorder.stop.send(());
        recorder
            .done
            .await
            .map_err(|e| EngineError::Engine(format!("recording: {e}")))?
    }

    /// A call on the element behind ref `r`, in the session it is in; CDP
    /// errors become element errors.
    async fn on_element(
        &self,
        tab: &Tab,
        r: &str,
        session: &str,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let sent = self.cdp.call(Some(session), method, params);
        self.unless_dialog(tab, async { sent.await.map_err(|e| element_error(r, e)) })
            .await
    }

    /// Runs `work`, which the tab's page must answer: with a dialog open
    /// the page is blocked and `work` would wait until it closes, so this
    /// fails with [`EngineError::DialogOpen`] at once, before `work` is
    /// polled, and with [`EngineError::DialogOpened`] as soon as one opens
    /// while it runs. `work` is dropped then, as a caller's cancellation
    /// would; a call Chromium holds back until the dialog closes finishes
    /// unheard (a late reply finds no waiter).
    async fn unless_dialog<T>(
        &self,
        tab: &Tab,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut shown = tab.revision.dialog();
        refuse_open(&shown)?;
        Deferred::new(&self.cdp, tab).flush();
        tokio::select! {
            biased;
            dialog = blocked(&mut shown) => Err(EngineError::DialogOpened(dialog)),
            done = work => done,
        }
    }

    async fn main_frame(&self, tab: &Tab) -> Result<Value> {
        let mut tree = self.call(tab, "Page.getFrameTree", json!({})).await?;
        tree.pointer_mut("/frameTree/frame")
            .map(Value::take)
            .ok_or_else(|| EngineError::Engine("frame tree without a main frame".into()))
    }

    /// Whether the page of `session` is more than the blank one a new tab
    /// begins with. A target's own address already names one that loads.
    async fn shows_a_page(&self, session: &str) -> bool {
        let tree = self.cdp.call(Some(session), "Page.getFrameTree", json!({}));
        let tree = tree.await.unwrap_or_default();
        let url = tree.pointer("/frameTree/frame/url").and_then(Value::as_str);
        !matches!(url, Some("" | ":" | "about:blank"))
    }

    /// Attaches to a new target for tab `id` and enables the events tabs
    /// rely on. A popup's setup may be unfinished ([`POPUP_SETUP_WAIT`]). Its events wait for `gate`, if given ([`events::watch`]).
    async fn attach(
        self: &Arc<Self>,
        id: &TabId,
        target: &str,
        log: Arc<std::sync::Mutex<evidence::Log>>,
        gate: Option<tokio::sync::oneshot::Receiver<()>>,
        initial_revision: u64,
        paused: Option<Held>,
    ) -> Result<(Tab, Option<Setup>)> {
        // A page the browser holds before its first script is already
        // attached; it runs once the domains are enabled.
        let session = match &paused {
            Some((session, _)) => session.clone(),
            None => {
                let attached = self
                    .cdp
                    .call(
                        None,
                        "Target.attachToTarget",
                        json!({ "targetId": target, "flatten": true }),
                    )
                    .await
                    .map_err(engine)?;
                str_field(&attached, "sessionId")?
            }
        };
        // Tracked before the domains are enabled, so no early event is lost.
        let revision =
            self.cdp
                .track_revision(&session, target, initial_revision, Arc::clone(&log));
        revision.in_context(&self.context);
        if let Some(files) = self.files.get() {
            // A page the browser did not hold may already have shown itself.
            let shown = paused.is_none()
                && (!files.closes_download_tabs() || self.shows_a_page(&session).await);
            files
                .register(&session, target, id, held(&log), shown)
                .await;
            revision.intercept_picker();
        }
        let open = Arc::new(std::sync::Mutex::new(true));
        let leaving = Arc::<AtomicBool>::default();
        let watch = events::watch(
            self.cdp.subscribe(),
            session.clone(),
            target.to_owned(),
            (id.clone(), open.clone(), leaving.clone()),
            self.events.clone(),
            gate,
            revision.ended(),
        );
        // A page the browser closed leaves the registry when it goes, not
        // at the next list (#682). Weak: the tab must not keep its context.
        // A detached session alone is no proof: another inspector can take
        // it over while the page lives on, so the target must be gone too.
        let (this, gone) = (Arc::downgrade(self), (id.0.clone(), target.to_owned()));
        let watcher = tokio::spawn(async move {
            if watch.await
                && let Some(this) = this.upgrade()
                && this
                    .live_targets()
                    .await
                    .is_ok_and(|live| !live.contains_key(&gone.1))
            {
                let mut registry = this.tabs.lock().await;
                this.forget_gone(&mut registry, &gone.0, &gone.1);
            }
        })
        .abort_handle();
        let (answering, ask) =
            certificates::Answering::start(&self.cdp, &self.certificates, &session, &log);
        let tab = Tab {
            id: id.clone(),
            target: target.to_owned(),
            open,
            leaving,
            closing: Default::default(),
            closes: Mutex::default(),
            returning: Default::default(),
            forget: AtomicBool::default(),
            watcher,
            certificates: answering,
            session,
            revision,
            refs: Mutex::default(),
            world: Mutex::default(),
            frame_worlds: std::sync::Mutex::default(),
            busy: Arc::default(),
            page_script: Arc::default(),
            page_script_stuck: std::sync::Mutex::default(),
            page_script_sent: Arc::default(),
            loading: navigation::Loading::default(),
            stops: navigation::Stops::default(),
            log,
            last_used: std::sync::Mutex::new(Instant::now()),
            input_at: AtomicU64::new(u64::MAX),
            frozen: Mutex::default(),
            trace_call: Default::default(),
            tracing: Default::default(),
            traced_from: Default::default(),
            recording: Default::default(),
            streaming: AtomicBool::default(),
            composing: AtomicBool::default(),
            picking: Default::default(),
            pick_gate: Mutex::default(),
            pick_pressed: AtomicU64::default(),
            scripts: Mutex::default(),
            held: Default::default(),
            button: Default::default(),
            after_dialog: Default::default(),
            scaled: std::sync::Mutex::new(None),
            sizing: Mutex::default(),
            media: Default::default(),
            rules_turn: Arc::default(),
            device: Default::default(),
            view_size: std::sync::Mutex::new(None),
            resized: Default::default(),
            clips: Default::default(),
            pressed: AtomicBool::default(),
            captured: AtomicBool::default(),
            capture: Arc::default(),
            drawn: Mutex::default(),
            notes_drawn: Mutex::default(),
            note_watch: std::sync::Mutex::default(),
            restyled: Arc::default(),
            restoring_storage: std::sync::Mutex::default(),
        };
        if let Some(attached) = self
            .attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            let held = held(&tab.log);
            attached.push((target.to_owned(), id.clone(), tab.session.clone(), held));
        }
        let [report_passwords, watch_passwords, mark_passwords] = password_setup();
        let mut setup = vec![
            ("Page.enable", json!({})),
            ("Runtime.enable", json!({})),
            cdp::follow_page(),
            // Title changes for the watcher, from every later document.
            (
                "Runtime.addBinding",
                json!({ "name": events::TITLE_BINDING, "executionContextName": events::TITLE_WORLD }),
            ),
            document_script(events::TITLE_WATCH, events::TITLE_WORLD, false),
            test_setup::location(&Place::default()),
            report_passwords,
            watch_passwords,
            mark_passwords,
            // The element picker's report, from its own isolated world only.
            (
                "Runtime.addBinding",
                json!({ "name": pick::BINDING, "executionContextName": pick::WORLD }),
            ),
            // Chromium keeps bodies for `response_body` within these bounds; a
            // larger one is dropped there, so the daemon never reads it whole.
            (
                "Network.enable",
                json!({
                    "maxResourceBufferSize": MAX_KEPT_BODY,
                    "maxTotalBufferSize": 4 * MAX_KEPT_BODY,
                    "maxPostDataSize": evidence::MAX_SENT_BODY,
                }),
            ),
            ("Page.setLifecycleEventsEnabled", json!({ "enabled": true })),
        ];
        if self.files.get().is_some() {
            setup.push(file_activity::intercept_picker());
        }
        if ask {
            setup.extend(certificates::ask());
        }
        if let Some((_, until)) = paused {
            tab.revision.first_page_later();
            // A page held before its first script answers nothing until it
            // runs, and runs once told to: send everything, resume last. The
            // page of a link without an opener loads already, and Chromium
            // then answers only once its server does: no deadline (#801).
            setup.push(("Runtime.runIfWaitingForDebugger", json!({})));
            let (cdp, session) = (self.cdp.clone(), tab.session.clone());
            let mut answers: Answers = Box::pin(async move {
                let calls = setup.into_iter().map(|(method, params)| {
                    cdp.call_within(Some(&session), method, params, Duration::MAX)
                });
                (futures_util::future::try_join_all(calls).await).map_err(engine)?;
                Ok(())
            });
            let wait = until.saturating_duration_since(Instant::now());
            match tokio::time::timeout(wait, &mut answers).await {
                Ok(answered) => answered?,
                Err(_) => return Ok((tab, Some((answers, ask)))),
            }
        } else {
            for (method, params) in setup {
                self.call(&tab, method, params).await?;
            }
            // One that came before its events did.
            if let Some(files) = self.files.get()
                && files.closes_download_tabs()
                && self.shows_a_page(&tab.session).await
            {
                files.shown(&tab.session);
            }
        }
        if ask {
            tab.certificates.settle(&self.cdp).await.map_err(engine)?;
        }
        Ok((tab, None))
    }

    /// Waits for the rest of the setup of a tab that a page opened, however
    /// long its server takes. The page closes if that fails: nothing would
    /// hide its passwords.
    fn finish_setup(self: &Arc<Self>, tab: &Arc<Tab>, (answers, ask): Setup) {
        // Weak, and without the tab: a silent page keeps neither its context
        // nor its place among the loaded tabs.
        let (this, target) = (Arc::downgrade(self), tab.target.clone());
        tokio::spawn(async move {
            let mut set_up = answers.await;
            let Some(this) = this.upgrade() else { return };
            let live = |slot: &Slot| match slot {
                Slot::Live(tab) if tab.target == target => Some(tab.clone()),
                _ => None,
            };
            if ask && set_up.is_ok() {
                let tab = this.tabs.lock().await.values().find_map(live);
                if let Some(tab) = tab {
                    set_up = tab.certificates.settle(&this.cdp).await.map_err(engine);
                }
            }
            if set_up.is_err() {
                this.close_target(&target).await;
            }
        });
    }

    /// [`Context::upload`]: sends the files to the input's isolated world
    /// in chunks, then builds and sets them there, unless `gone` says its
    /// caller left: then it stops and cleans up without committing.
    async fn upload_now(
        &self,
        tab: &Tab,
        r: &str,
        files: &[UploadFile],
        gone: &AtomicBool,
    ) -> Result<()> {
        let left = || EngineError::Engine("the upload's caller went away".into());
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let mut element = self.element(tab, r).await?;
        if self.hear_stops(tab, element.session(tab)).await? {
            element = self.element(tab, r).await?;
        }
        tab.mark_input();
        static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
        let attempt = ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        // Its own group: a release deferred past a dialog must not free a
        // later upload's element.
        let group = format!("clast-upload-{attempt}");
        // The element whose copy a dialog kept this from dropping (#855).
        let mut stranded = None;
        let reply = async {
            let object = self.isolated_element(tab, r, &element, &group).await?;
            let checked = self
                .on_isolated(tab, &object, UPLOAD_CHECK, json!([{ "value": files.len() }]))
                .await?;
            if checked != "{}" {
                return Ok(checked);
            }
            let sent = async {
                let encoder = &base64::engine::general_purpose::STANDARD;
                for (i, file) in files.iter().enumerate() {
                    for chunk in file.bytes.chunks(UPLOAD_CDP_CHUNK) {
                        if gone.load(Ordering::Relaxed) {
                            return Err(left());
                        }
                        let args = json!([{ "value": attempt }, { "value": i }, { "value": encoder.encode(chunk) }]);
                        self.on_isolated(tab, &object, UPLOAD_CHUNK, args).await?;
                    }
                }
                if self.moved(tab, revision, &element).await? {
                    return Err(EngineError::StaleRef(r.to_owned()));
                }
                // The caller's gate and lease end with it: no commit after.
                if gone.load(Ordering::Relaxed) {
                    return Err(left());
                }
                Ok(())
            }
            .await;
            if let Err(e) = sent {
                // A dialog or a slow call stopped it: free the page's copy.
                let dropped = self
                    .on_isolated(tab, &object, UPLOAD_DROP, json!([{ "value": attempt }]))
                    .await;
                if let Err(EngineError::DialogOpen(_)) = dropped {
                    stranded = Some(object);
                }
                return Err(e);
            }
            let meta: Vec<_> = files
                .iter()
                .map(|f| json!({ "name": f.name, "type": f.mime }))
                .collect();
            let commit = UPLOAD_COMMIT.replace("UPLOAD_CHECK_FN", UPLOAD_CHECK);
            let args = json!([{ "value": attempt }, { "value": meta }]);
            if let Some(files) = self.files.get() {
                let (session, node) = (element.session(tab), element.node);
                files.tell(file_activity::UPLOADING, session, node).await;
            }
            let committed = self.on_isolated(tab, &object, &commit, args).await;
            if let Err(EngineError::DialogOpen(_)) = committed {
                // It may never have run: its copy stays until it is dropped.
                stranded = Some(object);
            }
            committed
        }
        .await;
        let release = (
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": group }),
        );
        // The page's own commands wait in one queue, in order.
        let later = match element.frame {
            None => Deferred::new(&self.cdp, tab),
            Some(_) => Deferred::in_session(&self.cdp, tab, element.session(tab)),
        };
        if let Some(object) = stranded {
            // Under a dialog the page takes neither: both wait for it to go.
            let drop = json!({
                "objectId": object.id,
                "functionDeclaration": UPLOAD_DROP,
                "arguments": [{ "value": attempt }],
                "returnByValue": true,
            });
            later.send(vec![("Runtime.callFunctionOn", drop), release]);
        } else if let Err(EngineError::DialogOpen(_)) = self
            .frame_call(tab, Some(&later.session), release.0, release.1.clone())
            .await
        {
            later.send(vec![release]);
        }
        let reply: Value = from_page_json(&reply?)
            .map_err(|_| EngineError::Engine("could not set the file input".into()))?;
        // A commit that ran succeeded, even if the page's change handler
        // then navigated: a retry would set the files again.
        match reply.get("error").and_then(Value::as_str) {
            Some("detached") => Err(EngineError::StaleRef(r.to_owned())),
            Some(why) => Err(EngineError::NotInteractable(r.to_owned(), why.into())),
            None => {
                if let Some(files) = self.files.get() {
                    let (session, node) = (element.session(tab), element.node);
                    files.tell(file_activity::UPLOADED, session, node).await;
                }
                Ok(())
            }
        }
    }

    /// Changes a loaded tab's rules. A change that fails or is refused has
    /// touched no request: the first rule is there only once every request
    /// it could match is held.
    async fn change_rules(
        &self,
        tab: &Tab,
        change: RuleChange,
    ) -> Result<std::result::Result<RequestRules, String>> {
        let first = tab.revision.rules().is_empty() && matches!(change, RuleChange::Add(_));
        if first {
            if let Err(why) = tab.revision.rules().clone().change(change.clone()) {
                return Ok(Err(why));
            }
            clast_browser_engine::may_start()?;
            let held = self.hold_requests(tab).await;
            if let Err(e) = held.and_then(|()| clast_browser_engine::may_start()) {
                self.cdp.settle_hold(&tab.session);
                return Err(e);
            }
        } else {
            clast_browser_engine::may_start()?;
        }
        let (changed, none) = {
            let mut rules = tab.revision.rules();
            (rules.change(change), rules.is_empty())
        };
        if first || none {
            self.bypass_workers(tab, !none).await;
        }
        self.cdp.settle_hold(&tab.session);
        Ok(changed)
    }

    /// Has the browser hold the requests of the tab's page and frames, those
    /// of their dedicated workers included, for the reader to answer by
    /// [`cdp::Revision::rules`].
    async fn hold_requests(&self, tab: &Tab) -> Result<()> {
        tab.revision.start_hold();
        // Each also when a navigation swaps the page's renderer meanwhile.
        let call = async |method: &'static str, params: Value| {
            let send = || self.call(tab, method, params.clone());
            past_swap(ARRIVAL_TIMEOUT, send).await
        };
        for (method, params) in request_rules::hold(true, true) {
            call(method, params).await?;
        }
        let (method, params) = tab.revision.follow();
        call(method, params).await?;
        // Those attached before.
        for session in tab.revision.frame_sessions() {
            let mut commands = request_rules::hold(true, false).into_iter();
            if let Some((method, params)) = commands.next()
                && let Err(e) = self.cdp.call(Some(&session), method, params).await
                && tab.revision.frame_sessions().contains(&session)
            {
                return Err(engine(e));
            }
            for (method, params) in commands.chain([tab.revision.follow()]) {
                self.cdp.send_and_forget(Some(&session), method, params);
            }
        }
        for session in tab.revision.worker_sessions() {
            for (method, params) in [request_rules::report(), tab.revision.follow()] {
                self.cdp.send_and_forget(Some(&session), method, params);
            }
        }
        // A document about to show has its way to the network already, and
        // takes no other before it does.
        let arrived = async {
            let arrived = tokio::time::timeout(ARRIVAL_TIMEOUT, self.documents_arrive(tab));
            arrived.await.unwrap_or_else(|_| {
                let why = "the page is too busy to show a document that is on its way";
                Err(EngineError::Timeout(why.into()))
            })
        };
        self.unless_dialog(tab, arrived).await?;
        // The browser answers once it has told a renderer, whose own next answer
        // says that it does as told. A frame that hangs asks for nothing.
        let (method, params) = request_rules::hold_all();
        let frames = tab.revision.frame_sessions();
        let held = frames.iter().map(|session| {
            let hold = self.cdp.call(Some(session), method, params.clone());
            async move {
                let held = hold.await;
                let done = self.cdp.call(Some(session), "Page.getFrameTree", json!({}));
                let _ = tokio::time::timeout(FRAME_ANSWER, done).await;
                (session, held)
            }
        });
        for (session, held) in futures_util::future::join_all(held).await {
            if let Err(e) = held
                && tab.revision.frame_sessions().contains(session)
            {
                return Err(engine(e));
            }
        }
        call(method, params).await?;
        call("Page.getFrameTree", json!({})).await?;
        Ok(())
    }

    /// Puts a loaded tab on `conditions`, whose turn the caller has.
    async fn change_network(&self, tab: &Tab, conditions: NetworkConditions) -> Result<()> {
        refuse_open(&tab.revision.dialog())?;
        // Chromium drops the commands of a page that crashed.
        if self.found_crashed(tab).await {
            return Err(EngineError::PageCrashed);
        }
        refuse_open(&tab.revision.dialog())?;
        clast_browser_engine::may_start()?;
        let before = tab.revision.network();
        // From here on a dialog that opens ends the wait, not the change.
        let told = self.cdp.change_network(&tab.session, conditions);
        let mut told = told.map_err(engine)?;
        if let Some(follows) = told.follows {
            let answer = cdp::answer(follows, self.cdp.timeout()).await;
            answer.map_err(engine)?;
        }
        if !told.own.is_empty() {
            let page = self.cdp.tell_navigator(&tab.session, conditions);
            told.own.push(page);
        }
        let own = told.own.into_iter().map(|asked| async {
            let method = asked.0;
            let answer = async {
                let answer = cdp::answer(asked, self.cdp.timeout()).await;
                answer.map_err(engine)
            };
            match self.unless_dialog(tab, answer).await {
                // A navigation swapped the page's renderer meanwhile.
                Err(EngineError::Engine(m)) if m.contains("Not attached") => {
                    let (method, params) = match method {
                        network_conditions::REQUESTS => network_conditions::requests(conditions),
                        _ => network_conditions::navigator(conditions),
                    };
                    let send = || self.call(tab, method, params.clone());
                    past_swap(ARRIVAL_TIMEOUT, send).await
                }
                answer => answer,
            }
        });
        // A frame that hangs answers late, and a crashed one asks for nothing.
        let parts = told.parts.into_iter().map(|(session, asked)| async move {
            match cdp::answer(asked, FRAME_ANSWER).await {
                Err(e)
                    if !(e.timed_out || e.crashed || e.detached)
                        && tab.revision.part_sessions().contains(&session) =>
                {
                    Err(engine(e))
                }
                _ => Ok(()),
            }
        });
        let (own, parts) = tokio::join!(join_all(own), join_all(parts));
        let own = own.into_iter().map(|answer| answer.map(drop));
        match own.chain(parts).collect() {
            Err(EngineError::PageCrashed) => {
                self.cdp.take_back_network(&tab.session, before);
                Err(EngineError::PageCrashed)
            }
            Err(EngineError::DialogOpen(dialog)) => Err(EngineError::DialogOpened(dialog)),
            // One that failed otherwise may have changed all the same, and the
            // same call again settles it.
            changed => changed,
        }
    }

    /// Waits until the browser knows as shown every document that may be about to
    /// show in one of the tab's frames now.
    async fn documents_arrive(&self, tab: &Tab) -> Result<()> {
        let documents = tab.revision.coming();
        loop {
            let shown = tab.revision.shown(&documents).await;
            let Some((loader, session)) = shown.first() else {
                return Ok(());
            };
            // A renderer says that it shows a document just before it tells the
            // browser, in order with its answers: one to a later call comes
            // when the browser knows.
            let answer = self.cdp.call(Some(session), "Page.getFrameTree", json!({}));
            let answer = tokio::select! {
                answer = answer => answer,
                _ = tab.revision.is_known(loader) => continue,
            };
            let ours = *session == tab.session || tab.revision.frame_sessions().contains(session);
            match answer {
                // The answer of a renderer that a new one replaces.
                Err(e) if e.message.contains("Not attached") => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) if ours => return Err(engine(e)),
                _ => tab.revision.known(loader),
            }
        }
    }

    /// Has the tab's requests pass its service workers by, or reach them
    /// again. A page a dialog blocks takes it once that is gone.
    async fn bypass_workers(&self, tab: &Tab, on: bool) {
        let (method, params) = request_rules::bypass(on);
        let sessions = tab.revision.frame_sessions().into_iter();
        for session in sessions.chain(tab.revision.worker_sessions()) {
            self.cdp
                .send_and_forget(Some(&session), method, params.clone());
        }
        let mut shown = tab.revision.dialog();
        let sent = tokio::select! {
            biased;
            sent = self.cdp.call(Some(&tab.session), method, params.clone()) => sent,
            _ = blocked(&mut shown) => return,
        };
        // A page that crashed takes nothing. The browser needs it before it
        // loads the next one, which starts as the last one was and is told once
        // it is there.
        if sent.is_err_and(|e| e.crashed) {
            tab.revision.bypass_later();
            self.cdp.send_and_forget(Some(&tab.session), method, params);
        }
    }

    /// Reads a CDP stream whole, at most [`MAX_TRACE`] bytes of it.
    /// Ends the tab's trace, reads its data, closes its stream and saves
    /// the kept part to `out`.
    async fn collect_trace(&self, tab: &Tab, out: &Path) -> Result<TraceSummary> {
        if tab.revision.get() != tab.traced_from.load(Ordering::Relaxed) {
            tokio::time::sleep(TRACE_JOIN_WAIT).await;
        }
        let mut events = self.cdp.subscribe();
        let asked = Instant::now();
        let ended = self.call_any(tab, "Tracing.end", json!({})).await;
        tab.tracing.store(false, Ordering::Relaxed);
        ended?;
        let traced = self.traced_lock().remove(&tab.id.0);
        // A lagged channel may have dropped the completion event; tracing has
        // stopped either way, so a new trace can start after this timeout.
        let stream = tokio::time::timeout(
            NAVIGATION_TIMEOUT,
            trace_complete(&mut events, &tab.session),
        )
        .await
        .map_err(|_| EngineError::Timeout("trace data; the trace is lost".into()))??;
        let took = asked.elapsed();
        let raw = self.read_stream(tab, &stream).await;
        let _ = self
            .call_any(tab, "IO.close", json!({ "handle": stream }))
            .await;
        let raw = raw?;
        let out = out.to_owned();
        tokio::task::spawn_blocking(move || {
            let (kept, mut summary) = trace::process(&raw).map_err(EngineError::Engine)?;
            summary.passwords = traced.map(|tabs| {
                let values = tabs.iter().flat_map(|tab| tab.read().values());
                let values: std::collections::BTreeSet<_> = values.collect();
                values
                    .into_iter()
                    .map(clast_browser_engine::SecretValue)
                    .collect()
            });
            summary.slow_end_ms = (took >= TRACE_END_WAIT).then_some(took.as_secs_f64() * 1000.0);
            write_private(&out, kept.as_bytes())
                .map_err(|e| EngineError::Engine(format!("trace file {}: {e}", out.display())))?;
            Ok(summary)
        })
        .await
        .map_err(|e| EngineError::Engine(format!("trace summary: {e}")))?
    }

    async fn read_stream(&self, tab: &Tab, handle: &str) -> Result<String> {
        let mut raw = Vec::new();
        loop {
            let chunk = self
                .call_any(tab, "IO.read", json!({ "handle": handle, "size": 1 << 20 }))
                .await?;
            let data = str_field(&chunk, "data")?;
            if chunk.get("base64Encoded").and_then(Value::as_bool) == Some(true) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|e| EngineError::Engine(format!("trace data: {e}")))?;
                raw.extend_from_slice(&bytes);
            } else {
                raw.extend_from_slice(data.as_bytes());
            }
            if raw.len() as u64 > MAX_TRACE {
                return Err(EngineError::Engine(format!(
                    "trace larger than {} MiB; trace a shorter action",
                    MAX_TRACE >> 20
                )));
            }
            if chunk.get("eof").and_then(Value::as_bool) == Some(true) {
                break;
            }
        }
        String::from_utf8(raw).map_err(|e| EngineError::Engine(format!("trace data: {e}")))
    }

    /// Presses and releases `key` in the tab's focused element, as
    /// [`Self::press_events`] does.
    async fn press_keys(
        self: &Arc<Self>,
        tab: &Tab,
        key: &Chord,
        busy: OwnedMutexGuard<()>,
        driven: bool,
        within: Option<(Arc<Tab>, String, Element)>,
    ) -> Result<()> {
        let held = keys::modifiers(&lock_held(tab));
        let events = keys::events(key, cfg!(target_os = "macos"), held);
        self.press_events(tab, events, busy, driven, within).await
    }

    /// Sends the key `events` of a press to the tab's focused element.
    /// The events run to the end in their own task, holding the tab's lock
    /// `busy`, even when the caller stops waiting; every key that went down
    /// is released after a failed event. No request leaves a key held, and
    /// no other call runs between a chord's events.
    /// A person's key (`driven`) stops waiting for replies once the page
    /// waits for another document, which would hold them, and the lock,
    /// until its server answers.
    async fn press_events(
        self: &Arc<Self>,
        tab: &Tab,
        events: Vec<Value>,
        busy: OwnedMutexGuard<()>,
        driven: bool,
        within: Option<(Arc<Tab>, String, Element)>,
    ) -> Result<()> {
        let method = "Input.dispatchKeyEvent";
        let opens = |event: &Value| matches!(cdp::Press::of(method, event), cdp::Press::Opens(_));
        let mut turn = self.press_turn(events.iter().any(opens)).await;
        let mut shown = tab.revision.dialog();
        // Before anything is sent: a key a blocked page took would act when
        // the dialog is answered, after the caller was told it did not run.
        refuse_open(&shown)?;
        let (cdp, session) = (self.cdp.clone(), tab.session.clone());
        let opened = driven.then(|| tab.revision.opened());
        let releases = Deferred::new(&self.cdp, tab);
        let this = self.clone();
        let task = tokio::spawn(async move {
            let mut busy = Some(busy);
            let mut first = true;
            let mut failed = None;
            let mut leaving = false;
            let opened = async {
                match opened {
                    Some(opened) => opened.await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(opened);
            // Keys whose press was held back: they get no release either.
            let mut unpressed = HashSet::new();
            for event in events {
                let code = event["code"].as_str().unwrap_or_default().to_owned();
                if event["type"] == "keyUp" {
                    if unpressed.contains(&code) {
                        continue;
                    }
                } else if failed.is_some() || leaving {
                    unpressed.insert(code);
                    continue;
                }
                if leaving {
                    releases.send(vec![("Input.dispatchKeyEvent", event)]);
                    continue;
                }
                // A handler of the key before can have moved the focus to
                // another document. The caller checked it for the first key.
                if !std::mem::take(&mut first)
                    && event["type"] != "keyUp"
                    && let Some((tab, r, element)) = &within
                    && let Err(e) = this.focus_reaches(tab, r, element).await
                {
                    failed = Some(e);
                    unpressed.insert(code);
                    continue;
                }
                let sent = cdp.call(Some(&session), method, event);
                tokio::pin!(sent);
                // An event that opens a dialog is answered when it closes.
                // The tab is free for reads and the answer meanwhile. The
                // remaining releases wait for the dialog to close, not for
                // the reply, which can time out first: Chromium drops input
                // sent behind a blocked page, leaving the keys down.
                let reply = tokio::select! {
                    // The event goes out before the others are looked at.
                    biased;
                    reply = &mut sent => reply,
                    _ = blocked(&mut shown) => {
                        busy.take();
                        // Nor do other tabs wait for the dialog.
                        turn.take();
                        let closed = async {
                            // The watch's borrow is not `Send`; drop it here.
                            let _ = shown.wait_for(Option::is_none).await;
                        };
                        tokio::join!(sent, closed).0
                    }
                    () = &mut opened => {
                        leaving = true;
                        continue;
                    }
                };
                if let Err(e) = reply {
                    failed.get_or_insert(engine(e));
                }
            }
            this.settle_link(&session, turn);
            failed.map_or(Ok(()), Err)
        });
        self.unless_dialog(tab, async {
            task.await
                .map_err(|e| EngineError::Engine(format!("key events: {e}")))?
        })
        .await
    }

    async fn dispatch_key(&self, tab: &Tab, event: Value) -> Result<()> {
        self.call(tab, "Input.dispatchKeyEvent", event).await?;
        Ok(())
    }

    /// Sends `method` once the tab's dialog is gone, from a task that holds
    /// no lock and is not waited for. For a teardown the page cannot take
    /// under a dialog (Chromium drops input queued behind a blocked page),
    /// and that must still happen.
    fn after_dialog(&self, tab: &Tab, method: &'static str, params: Value) {
        self.after_dialog_all(tab, vec![(method, params)]);
    }

    /// [`Shared::after_dialog`] for several commands, sent in order.
    fn after_dialog_all(&self, tab: &Tab, commands: Vec<(&'static str, Value)>) {
        Deferred::new(&self.cdp, tab).send(commands);
    }

    /// A release of held input. Forgetting it under a dialog would leave
    /// the key or button down in the browser with no record: it is sent once
    /// the dialog is gone ([`Shared::after_dialog`]).
    async fn release_input(&self, tab: &Tab, method: &'static str, event: Value) -> Result<()> {
        match self.call(tab, method, event.clone()).await {
            Err(EngineError::DialogOpen(_)) => {
                self.after_dialog(tab, method, event);
                Ok(())
            }
            released => released.map(drop),
        }
    }

    /// Keeps screenshots of the tab away while input goes to a point in it.
    /// For one at another density or with a clip, Chromium draws the page
    /// larger or moved, and takes the point for one on that: at density 2 a
    /// click landed at half its coordinates (#850). `None` under a dialog,
    /// which refuses the input too.
    async fn aim<'a>(&self, tab: &'a Tab) -> Option<MutexGuard<'a, ()>> {
        let free = self.unless_dialog(tab, async { Ok(tab.capture.lock().await) });
        let free = free.await.ok()?;
        // Chromium answers before the page is drawn as it was, and a dialog
        // cuts the wait for the answer short.
        if tab.captured.load(Ordering::Relaxed) {
            let mut clips = tab.clips.subscribe();
            let restored = async {
                let _ = clips.wait_for(|clips| clips.open == 0).await;
                self.until_frame(tab, "requestAnimationFrame(done)").await
            };
            // Else the next input waits again.
            if let Ok(Ok(_)) = tokio::time::timeout(FRAME_WAIT, restored).await {
                tab.captured.store(false, Ordering::Relaxed);
            }
        }
        Some(free)
    }

    /// Lets the page hear of a wheel before the next screenshot at another
    /// density: Chromium answers one earlier.
    async fn wheel_lands(&self, tab: &Tab) {
        if tab.is_scaled() {
            let frame = self.until_frame(tab, "requestAnimationFrame(done)");
            let _ = tokio::time::timeout(FRAME_WAIT, frame).await;
        }
    }

    /// Releases a held pointer button where the pointer is.
    async fn release_button(&self, tab: &Tab) -> Result<()> {
        let button = {
            let mut button = lock_button(tab);
            std::mem::take(&mut button.down).then_some((button.at, button.touch))
        };
        let Some(([x, y], finger)) = button else {
            return Ok(());
        };
        if finger {
            let lift = touch::event("touchEnd", None, keys::modifiers(&lock_held(tab)));
            return self.release_input(tab, touch::METHOD, lift).await;
        }
        let release = json!({
            "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0,
            "clickCount": 1, "modifiers": keys::modifiers(&lock_held(tab)),
        });
        self.release_input(tab, "Input.dispatchMouseEvent", release)
            .await
    }

    async fn release_key(&self, tab: &Tab, event: Value) -> Result<()> {
        self.release_input(tab, "Input.dispatchKeyEvent", event)
            .await
    }

    /// Calls `function` on the element in the isolated click world.
    async fn on_isolated(
        &self,
        tab: &Tab,
        object: &Object,
        function: &str,
        args: Value,
    ) -> Result<String> {
        let reply = self
            .frame_call(
                tab,
                Some(&object.session),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object.id,
                    "functionDeclaration": function,
                    "arguments": args,
                    "returnByValue": true,
                }),
            )
            .await?;
        Ok(reply
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    /// The isolated world of the main frame's current document: its
    /// execution context id. The page's own scripts cannot reach or patch it.
    async fn isolated_world(&self, tab: &Tab) -> Result<i64> {
        let tree = self.call(tab, "Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame")
            .ok_or_else(|| EngineError::Engine("frame tree without a main frame".into()))?;
        let (id, loader) = (str_field(frame, "id")?, str_field(frame, "loaderId")?);
        let mut cached = tab.world.lock().await;
        if let Some((l, context)) = cached.as_ref()
            && *l == loader
        {
            return Ok(*context);
        }
        let world = self
            .call(
                tab,
                "Page.createIsolatedWorld",
                json!({ "frameId": id, "worldName": INPUT_WORLD }),
            )
            .await?;
        let context = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| EngineError::Engine("isolated world without a context".into()))?;
        *cached = Some((loader, context));
        *lock_frames(tab) = FrameWorlds::default();
        Ok(context)
    }

    /// After a call into the isolated world failed: the world may be gone
    /// without a new document, so the next check makes another.
    async fn forget_world(&self, tab: &Tab) {
        *tab.world.lock().await = None;
    }

    /// Sizes the tab's window, which is its viewport without an override.
    async fn size_window(&self, tab: &Tab, css: [f64; 2]) -> Result<()> {
        let target = json!({ "targetId": tab.target });
        let window = self.cdp.call(None, "Browser.getWindowForTarget", target);
        let window = window.await.map_err(engine)?["windowId"].clone();
        let bounds = json!({
            "windowId": window,
            "bounds": { "width": css[0], "height": css[1] },
        });
        let set = self.cdp.call(None, "Browser.setWindowBounds", bounds);
        set.await.map_err(engine).map(drop)
    }

    /// Waits for the page to take a new size, which it does a frame or two
    /// after the call that set it, so the next frame and the next input use
    /// the new layout. It gives up after [`VIEW_WAIT`].
    async fn viewport_becomes(&self, tab: &Tab, css: [f64; 2]) -> Result<()> {
        let deadline = tokio::time::Instant::now() + VIEW_WAIT;
        while tokio::time::Instant::now() < deadline {
            let [width, height, ..] = self.viewport_sample(tab).await?;
            if [width, height] == css {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// Renders the tab at `scaled`'s density, or at its own for `None`
    /// ([`DriveInput::Scale`]). The override names the viewport's own CSS
    /// size, so only the density changes (a size of 0, which also keeps
    /// it, left the page's pointer events dead after an HTML5 drag).
    ///
    /// It waits for a screenshot still being taken: Chromium puts back the
    /// override it had when that screenshot started once it is done, so a
    /// change sent meanwhile was undone (the page stayed at 2x after a
    /// hand back).
    ///
    /// After [`EngineError::DialogOpened`] the page has the density, or gets
    /// it once the dialog is gone.
    async fn set_density(
        &self,
        tab: &Tab,
        scaled: Option<Scaled>,
        defer_clear: bool,
    ) -> Result<()> {
        let capture = tab.capture.lock().await;
        self.set_density_in(&capture, tab, scaled, defer_clear)
            .await
    }

    /// [`Self::set_density`] with the tab's `capture` held.
    async fn set_density_in(
        &self,
        _capture: &MutexGuard<'_, ()>,
        tab: &Tab,
        scaled: Option<Scaled>,
        defer_clear: bool,
    ) -> Result<()> {
        if !defer_clear {
            clast_browser_engine::may_start()?;
        }
        let cut = match scaled {
            Some(Scaled {
                scale,
                css: [width, height],
            }) => {
                let metrics = json!({
                    "width": width, "height": height,
                    "deviceScaleFactor": scale, "mobile": false,
                });
                // Published first: a screencast frame the override paints
                // has its device size, which the stream must not take for
                // the CSS size. A failed override puts the old one back.
                let was = std::mem::replace(
                    &mut *tab.scaled.lock().unwrap_or_else(|e| e.into_inner()),
                    scaled,
                );
                let set = self.call_sent(tab, "Emulation.setDeviceMetricsOverride", metrics);
                match set.await {
                    Err(e @ EngineError::DialogOpened(_)) => Err(e),
                    Err(e) => {
                        *tab.scaled.lock().unwrap_or_else(|e| e.into_inner()) = was;
                        return Err(e);
                    }
                    Ok(_) => Ok(()),
                }
            }
            None => {
                // Under a dialog it is sent once the dialog closes, so a
                // hand back leaves the tab at its own density regardless.
                let method = "Emulation.clearDeviceMetricsOverride";
                let cut = match self.call_sent(tab, method, json!({})).await {
                    Err(EngineError::DialogOpen(_)) if defer_clear => {
                        self.after_dialog(tab, method, json!({}));
                        Ok(())
                    }
                    Err(e @ EngineError::DialogOpened(_)) => Err(e),
                    Err(e) => return Err(e),
                    Ok(_) => Ok(()),
                };
                let view = *tab.view_size.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(css) = view {
                    self.size_window(tab, css).await?;
                }
                cut
            }
        };
        *tab.scaled.lock().unwrap_or_else(|e| e.into_inner()) = scaled;
        tab.restyled.notify_one();
        cut
    }

    /// Gives up once the caller is `gone`, unless Chromium has the size by
    /// then: a page that is stuck, or a screenshot of one that never shows,
    /// can keep it waiting. After [`EngineError::DialogOpened`] the tab has the
    /// size, and after [`EngineError::DialogOpen`] the one it had.
    async fn override_viewport(
        &self,
        tab: &Tab,
        explicit: Option<Viewport>,
        gone: impl Future<Output = ()>,
    ) -> Result<()> {
        let ready = async {
            let mut sizing = tab.sizing.lock().await;
            if sizing.explicit == explicit && !sizing.unsure {
                return Ok(None);
            }
            if sizing.explicit.is_none() && !sizing.unsure {
                let [width, height, ..] = self.viewport_sample(tab).await?;
                sizing.initial_css = [width, height];
            }
            // A screenshot waits for the answer to a dialog.
            let free = self.unless_dialog(tab, async { Ok(tab.capture.lock().await) });
            Ok(Some((sizing, free.await?)))
        };
        let ready = tokio::select! {
            biased;
            () = gone => {
                return Err(EngineError::Engine("nobody waits for the viewport".into()));
            }
            ready = ready => ready.map_err(|e| match e {
                EngineError::DialogOpened(dialog) => EngineError::DialogOpen(dialog),
                e => e,
            })?,
        };
        let Some((mut sizing, capture)) = ready else {
            return Ok(());
        };
        let scaled = explicit
            .map(|view| Scaled {
                css: [f64::from(view.width), f64::from(view.height)],
                scale: view.scale,
            })
            .or(sizing.automatic);
        let view = *tab.view_size.lock().unwrap_or_else(|e| e.into_inner());
        let css = scaled
            .map(|scaled| scaled.css)
            .or(view)
            .unwrap_or(sizing.initial_css);
        sizing.unsure = true;
        let set = self.set_density_in(&capture, tab, scaled, false).await;
        drop(capture);
        if !density_taken(&set) {
            return set;
        }
        sizing.explicit = explicit;
        sizing.unsure = false;
        let shown = async {
            set?;
            self.viewport_becomes(tab, css).await?;
            match scaled {
                Some(scaled) => Ok(scaled.scale),
                None => self.viewport_sample(tab).await.map(|sample| sample[4]),
            }
        }
        .await;
        if scaled.is_none() {
            // Under a dialog the page cannot say.
            let scale = *shown.as_ref().unwrap_or(&self.cdp.scale());
            tab.owe_picture(Scaled { scale, css });
        }
        shown.map(drop).map_err(|e| match e {
            EngineError::DialogOpen(dialog) => EngineError::DialogOpened(dialog),
            e => e,
        })
    }

    /// Sends both overrides once it may start: neither waits for anything but
    /// Chromium's reply, so a person who takes the tab finds all or nothing.
    ///
    /// A page that crashes meanwhile leaves the tab the device it had. What the
    /// page answered cannot be undone before the next one, so both are sent at
    /// once, and an error says so if it still took only the user agent.
    async fn override_device(&self, tab: &Tab, update: DeviceEmulation) -> Result<()> {
        let touch = update.touch.map(|touch| match touch {
            Touch::On => json!({ "enabled": true, "maxTouchPoints": 5 }),
            Touch::Default => json!({ "enabled": false }),
        });
        let had = *tab.device.lock().unwrap_or_else(|e| e.into_inner());
        let agents = match update.user_agent {
            Some(_) => {
                let language = tab.revision.setup().setup.place().language;
                let next = self.agent(update, language.as_deref()).await?;
                Some((next, self.agent(had, language.as_deref()).await?))
            }
            None => None,
        };
        refuse_open(&tab.revision.dialog())?;
        // A crashed page takes neither, and must not get them once it is back.
        self.cdp.page_gone(&tab.session).map_err(engine)?;
        clast_browser_engine::may_start()?;
        // Both are kept before the calls, as `media` is.
        let keep = |device| *tab.device.lock().unwrap_or_else(|e| e.into_inner()) = device;
        let next = updated_device(had, update);
        keep(next);
        // Whether the page has a language, whose frames and workers hear of
        // the agent too.
        let know = |agent: &Value| {
            let mut setup = tab.revision.setup();
            let known = setup.agent.as_mut();
            known.map(|known| known.clone_from(agent)).is_some()
        };
        let speaks = async {
            let Some((agent, before)) = agents else {
                return Ok(());
            };
            let had_language = know(&agent);
            let told = self.call_any(tab, test_setup::AGENT, agent).await;
            if matches!(told, Err(EngineError::PageCrashed)) {
                // Chromium has it for the next page all the same.
                know(&before);
                let session = Some(tab.session.as_str());
                self.cdp.send_and_forget(session, test_setup::AGENT, before);
            }
            if had_language {
                self.cdp.tell_place(&tab.session);
            }
            told.map(drop)
        };
        let touches = async {
            let Some(touch) = touch else {
                return Ok(());
            };
            let method = "Emulation.setTouchEmulationEnabled";
            self.call_any(tab, method, touch).await.map(drop)
        };
        let (spoke, touched) = tokio::join!(biased; speaks, touches);
        let crashed = |told: &Result<()>| matches!(told, Err(EngineError::PageCrashed));
        keep(DeviceEmulation {
            touch: if crashed(&touched) {
                had.touch
            } else {
                next.touch
            },
            user_agent: if crashed(&spoke) {
                had.user_agent
            } else {
                next.user_agent
            },
        });
        if next.user_agent != had.user_agent && spoke.is_ok() && crashed(&touched) {
            return Err(EngineError::Engine(ONLY_AGENT_CHANGED.into()));
        }
        spoke.and(touched)
    }

    /// The parameters that make the browser the one of `device`, set to
    /// `language`: one command has both.
    async fn agent(&self, device: DeviceEmulation, language: Option<&str>) -> Result<Value> {
        let mut agent = match device.user_agent {
            Some(UserAgent::Mobile) => {
                let version = self.cdp.call(None, "Browser.getVersion", json!({})).await;
                let version = version.map_err(engine)?;
                mobile_user_agent(&str_field(&version, "product")?)
            }
            // Empty is the browser's own, client hints included.
            Some(UserAgent::Default) | None => json!({ "userAgent": "" }),
        };
        if let Some(language) = language {
            test_setup::speak(&mut agent, language);
        }
        Ok(agent)
    }

    /// What tells the page's session where its setup says it is, where that
    /// is not as in `before`.
    async fn place_commands(
        &self,
        tab: &Tab,
        before: &Place,
    ) -> Result<Vec<(&'static str, Value)>> {
        let now = tab.revision.setup().setup.place();
        let mut commands = Vec::new();
        if now.language != before.language {
            let device = *tab.device.lock().unwrap_or_else(|e| e.into_inner());
            let agent = self.agent(device, now.language.as_deref()).await?;
            tab.revision.setup().agent = Some(agent.clone());
            commands.extend([test_setup::locale(&now), (test_setup::AGENT, agent)]);
        }
        if now.timezone != before.timezone {
            commands.push(test_setup::timezone(&now));
        }
        if now.location != before.location {
            commands.push(test_setup::location(&now));
        }
        Ok(commands)
    }

    /// Has the page be where its setup says, after it was at `before`. The
    /// browser gets every one of these commands, also when one fails.
    async fn change_place(&self, tab: &Tab, before: &Place) -> Result<()> {
        let commands = self.place_commands(tab, before).await?;
        if commands.is_empty() {
            return Ok(());
        }
        let told = commands.into_iter().map(async |(method, params)| {
            let send = || self.call_any(tab, method, params.clone());
            past_swap(ARRIVAL_TIMEOUT, send).await.map(drop)
        });
        let told = join_all(told).await.into_iter().collect();
        self.cdp.tell_place(&tab.session);
        told
    }

    /// [`Context::set_viewport`] on a loaded tab whose `busy` lock the caller
    /// holds. A page that crashes leaves the tab at the size it had.
    async fn change_viewport(
        &self,
        tab: &Tab,
        size: Option<Viewport>,
        gone: impl Future<Output = ()>,
    ) -> Result<()> {
        tokio::pin!(gone);
        let was = tokio::select! {
            biased;
            () = &mut gone => {
                return Err(EngineError::Engine("nobody waits for the viewport".into()));
            }
            was = tab.recorded_size() => was,
        };
        if was == (size, false) {
            return Ok(());
        }
        refuse_open(&tab.revision.dialog())?;
        // Chromium would take the size for the page that comes back.
        self.cdp.page_gone(&tab.session).map_err(engine)?;
        let changed = self.override_viewport(tab, size, gone).await;
        if let Err(e) = &changed
            && !matches!(e, EngineError::DialogOpen(_) | EngineError::DialogOpened(_))
        {
            let (explicit, unsure) = tab.recorded_size().await;
            if explicit == size || unsure {
                self.undo_size_of_crashed(tab, was.0).await;
            }
        }
        changed
    }

    /// [`Context::emulate_device`] on a loaded tab whose `busy` lock the
    /// caller holds.
    async fn become_device(
        &self,
        tab: &Tab,
        size: Option<Viewport>,
        device: DeviceEmulation,
        gone: impl Future<Output = ()>,
    ) -> Result<()> {
        tokio::pin!(gone);
        if size.is_none() {
            return self.override_device(tab, device).await;
        }
        let was = tokio::select! {
            biased;
            () = &mut gone => {
                return Err(EngineError::Engine("nobody waits for the device".into()));
            }
            was = tab.recorded_size() => was,
        };
        if was == (size, false) {
            return self.override_device(tab, device).await;
        }
        let has_device = || *tab.device.lock().unwrap_or_else(|e| e.into_inner());
        let had = has_device();
        refuse_open(&tab.revision.dialog())?;
        let rest = match self.change_viewport(tab, size, gone).await {
            // It began, so it goes on: a preset is one change.
            Ok(()) => {
                let rest = self.override_device(tab, device);
                clast_browser_engine::checking_start(|| Ok(()), rest).await
            }
            Err(e @ EngineError::DialogOpened(_)) => Err(e),
            Err(e) => return Err(e),
        };
        let Err(e) = rest else {
            return Ok(());
        };
        let said = match self.undo_size_of_crashed(tab, was.0).await {
            true if had == has_device() => return Err(e),
            true if matches!(&e, EngineError::Engine(part) if part == ONLY_AGENT_CHANGED) => {
                let said = format!("{ONLY_AGENT_CHANGED}, and the page keeps its size");
                return Err(EngineError::Engine(said));
            }
            true => "the page keeps its size, but touch and the user agent may have changed",
            false => "the size changed, but touch and the user agent may not have",
        };
        Err(EngineError::Engine(format!("{said}: {e}")))
    }

    /// Puts the size back to `was` if the page crashed: Chromium takes a size
    /// without the page and would give it to the one that comes back. Whether
    /// it did.
    async fn undo_size_of_crashed(&self, tab: &Tab, was: Option<Viewport>) -> bool {
        if !self.found_crashed(tab).await {
            return false;
        }
        // Its dialog went with it, which is on record a moment later. Until
        // then a size would be refused.
        let _ = tab.revision.dialog().wait_for(Option::is_none).await;
        let back = async {
            // No page says how large it is: `initial_css` still does.
            tab.sizing.lock().await.unsure = true;
            if was.is_none() {
                // Without a page to size, the end of an override leaves its
                // size: this one leaves the right one.
                let sizing = tab.sizing.lock().await;
                let view = *tab.view_size.lock().unwrap_or_else(|e| e.into_inner());
                let own = Scaled {
                    scale: 1.0,
                    css: view.unwrap_or(sizing.initial_css),
                };
                self.set_density(tab, Some(own), false).await?;
            }
            self.override_viewport(tab, was, std::future::pending())
                .await
        };
        // It ends with the crash, once Chromium has the size.
        let _ = clast_browser_engine::checking_start(|| Ok(()), back).await;
        tab.recorded_size().await == (was, false)
    }

    async fn override_media(&self, tab: &Tab, update: MediaFeatures) -> Result<()> {
        let current = *tab.media.lock().unwrap_or_else(|e| e.into_inner());
        let next = MediaFeatures {
            color_scheme: update
                .color_scheme
                .or(current.color_scheme)
                .filter(|value| *value != ColorScheme::Default),
            reduced_motion: update
                .reduced_motion
                .or(current.reduced_motion)
                .filter(|value| *value != ReducedMotion::Default),
        };
        refuse_open(&tab.revision.dialog())?;
        clast_browser_engine::may_start()?;
        // Kept before the call: a reply lost after Chromium applied it must
        // not leave the old values for the next call or a restore to send.
        // Every call sends the whole list, so a retry converges on this.
        let keep = |media| *tab.media.lock().unwrap_or_else(|e| e.into_inner()) = media;
        keep(next);
        let told = self.call_any(tab, EMULATE_MEDIA, emulated(next)).await;
        if matches!(told, Err(EngineError::PageCrashed)) {
            keep(current);
            // The next page is without the change, but Chromium has it for the
            // client hints of the requests.
            let session = Some(tab.session.as_str());
            self.cdp
                .send_and_forget(session, EMULATE_MEDIA, emulated(current));
        }
        told.map(drop)
    }

    /// Whether the page crashed, also when Chromium has yet to report it: a
    /// call the page must answer waits for that report. A page too busy to
    /// answer in time did not.
    async fn found_crashed(&self, tab: &Tab) -> bool {
        let asked = json!({ "expression": "0" });
        let session = Some(tab.session.as_str());
        let alive = self
            .cdp
            .call_within(session, "Runtime.evaluate", asked, CRASH_REPORT_WAIT);
        alive.await.is_err_and(|e| e.crashed)
    }

    /// [`Context::change_setup`] on a loaded tab.
    async fn apply_setup(
        &self,
        tab: &Tab,
        change: SetupChange,
    ) -> Result<std::result::Result<TestSetup, String>> {
        refuse_open(&tab.revision.dialog())?;
        // Chromium drops the commands of a page that crashed, but still runs
        // its scripts in the next one: the state must not change either.
        if self.found_crashed(tab).await {
            return Err(EngineError::PageCrashed);
        }
        // Asked after that wait: a person can have taken the tab meanwhile.
        refuse_open(&tab.revision.dialog())?;
        clast_browser_engine::may_start()?;
        if let Some(done) = self.apply_place(tab, &change).await? {
            return Ok(done);
        }
        // The state changes first: the page can report an item before the
        // browser's reply, and a lost reply must not bring one back.
        let changed = tab.revision.setup().change(&change);
        let (listed, gone) = match changed {
            Ok(changed) => changed,
            Err(why) => return Ok(Err(why)),
        };
        if let (SetupChange::Add(item), Some(id)) = (&change, &listed.added)
            && let Err(e) = self.register_setup(tab, id, item).await
        {
            let scripts = tab.revision.setup().remove(id);
            self.stop_scripts(tab, scripts).await?;
            return Err(e);
        }
        self.stop_scripts(tab, gone).await?;
        Ok(Ok(listed))
    }

    /// Makes the part of `change` that is about the page's place. Answers the
    /// setup after it when there is nothing else to change. A page that does
    /// not take it keeps the place it had.
    async fn apply_place(
        &self,
        tab: &Tab,
        change: &SetupChange,
    ) -> Result<Option<std::result::Result<TestSetup, String>>> {
        let before = tab.revision.setup().setup.clone();
        let mut next = before.clone();
        let done = match change {
            SetupChange::Add(item) if in_place(item) => match next.add(item.clone()) {
                Ok(id) => Some(Some(id)),
                Err(why) => return Ok(Some(Err(why))),
            },
            SetupChange::Remove(id) => {
                next.leave_place(id.as_deref());
                let one = id.is_some() && next.items().len() < before.items().len();
                one.then_some(None)
            }
            _ => None,
        };
        tab.revision.setup().setup.take_place(&next);
        if let Err(e) = self.change_place(tab, &before.place()).await {
            tab.revision.setup().setup.take_place(&before);
            // Not waited for: a page that crashed answers none, and the
            // browser would still give some of it to the next page.
            for (method, params) in self.place_commands(tab, &next.place()).await? {
                self.cdp.send_and_forget(Some(&tab.session), method, params);
            }
            self.cdp.tell_place(&tab.session);
            return Err(e);
        }
        let listed = tab.revision.setup().setup.list();
        Ok(done.map(|added| Ok(TestSetup { added, ..listed })))
    }

    /// The browser gets every one of these commands, also when one times out.
    async fn stop_scripts(&self, tab: &Tab, scripts: Vec<String>) -> Result<()> {
        let stopped = scripts.into_iter().map(|script| {
            let script = json!({ "identifier": script });
            self.call_any(tab, test_setup::REMOVE, script)
        });
        for stopped in join_all(stopped).await {
            stopped?;
        }
        Ok(())
    }

    /// Has the browser run `item` in the tab's next documents.
    async fn register_setup(&self, tab: &Tab, id: &str, item: &SetupItem) -> Result<()> {
        let commands = tab.revision.setup().commands(id, item);
        for (method, params) in commands {
            if method != test_setup::ADD {
                self.call_any(tab, method, params).await?;
                continue;
            }
            let (cdp, session) = (self.cdp.clone(), tab.session.clone());
            let remove = move |added: Value| {
                let script = json!({ "identifier": added["identifier"] });
                cdp.send_and_forget(Some(&session), test_setup::REMOVE, script);
            };
            let added = self
                .cdp
                .call_creating(Some(&tab.session), method, params, Box::new(remove.clone()))
                .await
                .map_err(engine)?;
            let script = str_field(&added, "identifier")?;
            if !tab.revision.setup().registered(id, &script) {
                remove(added);
            }
        }
        Ok(())
    }

    /// The CSS cursor under `at` ([`CURSOR_AT`]). A page that cannot be
    /// read (between documents, a dialog) shows the arrow: a hover never
    /// fails for it.
    async fn cursor_at(&self, tab: &Tab, at: [f64; 2]) -> Result<String> {
        let read = async {
            let context = self.isolated_world(tab).await?;
            let reply = self
                .call(
                    tab,
                    "Runtime.evaluate",
                    json!({
                        "expression": format!("({CURSOR_AT})({}, {})", at[0], at[1]),
                        "contextId": context,
                        "returnByValue": true,
                    }),
                )
                .await;
            if reply.is_err() {
                self.forget_world(tab).await;
            }
            reply
        };
        let cursor = read
            .await
            .ok()
            .and_then(|reply| reply.pointer("/result/value")?.as_str().map(str::to_owned));
        Ok(cursor.unwrap_or_else(|| "default".into()))
    }

    /// The value `expression` evaluates to in the isolated world.
    async fn in_world(&self, tab: &Tab, expression: &str) -> Result<Value> {
        let context = self.isolated_world(tab).await?;
        let params = json!({
            "expression": expression,
            "contextId": context,
            "returnByValue": true,
        });
        match self.call(tab, "Runtime.evaluate", params).await {
            Ok(reply) => Ok(reply.pointer("/result/value").cloned().unwrap_or_default()),
            Err(e) => {
                self.forget_world(tab).await;
                Err(e)
            }
        }
    }

    /// The value `expression` evaluates to in `world`.
    async fn in_frame(&self, tab: &Tab, world: &FrameWorld, expression: &str) -> Result<Value> {
        let params = json!({
            "expression": expression,
            "contextId": world.context,
            "returnByValue": true,
        });
        let reply = self.frame_call(tab, Some(&world.session), "Runtime.evaluate", params);
        Ok(reply
            .await?
            .pointer("/result/value")
            .cloned()
            .unwrap_or_default())
    }

    /// Runs the [`popup::ARM`] call `arm` in `world`. The guard is there
    /// before the call is sent and its command runs after it, so a page that
    /// takes the call late, when nobody waits for it, is disarmed too.
    async fn arm_world(&self, tab: &Tab, world: &FrameWorld, arm: &str) -> Result<(Undo, Value)> {
        let disarm = json!({ "expression": popup::DISARM, "contextId": world.context });
        let undo = Undo {
            deferred: Deferred::in_session(&self.cdp, tab, &world.session),
            command: Some(("Runtime.evaluate", disarm)),
        };
        let answer = self.in_frame(tab, world, arm).await?;
        Ok((undo, answer))
    }

    /// [`Self::arm_world`] in the frame [`popup::ARM`] found in `parent`.
    async fn arm_found_frame(
        &self,
        tab: &Tab,
        parent: &FrameWorld,
        arm: &str,
    ) -> Result<(Arc<FrameWorld>, (Undo, Value))> {
        let session = Some(parent.session.as_str());
        let group = json!({ "objectGroup": FRAME_GROUP });
        let release = "Runtime.releaseObjectGroup";
        // What a call dropped part way left.
        self.cdp.send_and_forget(session, release, group.clone());
        let found = json!({
            "expression": popup::FRAME,
            "contextId": parent.context,
            "objectGroup": FRAME_GROUP,
        });
        let found = self
            .frame_call(tab, session, "Runtime.evaluate", found)
            .await?;
        let node = json!({ "objectId": found["result"]["objectId"] });
        let node = self
            .frame_call(tab, session, "DOM.describeNode", node)
            .await;
        self.cdp.send_and_forget(session, release, group);
        let frame = str_field(&node?["node"], "frameId")?;
        let known = lock_frames(tab).worlds.get(&frame).cloned();
        if let Some(world) = known
            && let Ok(armed) = self.arm_world(tab, &world, arm).await
        {
            return Ok((world, armed));
        }
        // Not seen before, or it shows another document now.
        let world = Arc::new(self.frame_world(tab, parent, &frame).await?);
        lock_frames(tab).worlds.insert(frame, world.clone());
        let armed = self.arm_world(tab, &world, arm).await?;
        Ok((world, armed))
    }

    /// A new isolated world in `frame`, a frame of `parent`'s document. A
    /// frame of another site has a target of its own, which stays attached as
    /// long as the world is kept.
    async fn frame_world(&self, tab: &Tab, parent: &FrameWorld, frame: &str) -> Result<FrameWorld> {
        let method = "Page.createIsolatedWorld";
        let params = json!({ "frameId": frame, "worldName": INPUT_WORLD });
        let mut world = FrameWorld {
            cdp: self.cdp.clone(),
            session: parent.session.clone(),
            attached: false,
            context: 0,
        };
        let created = self
            .frame_call(tab, Some(&parent.session), method, params.clone())
            .await;
        let created = match created {
            Err(EngineError::Engine(_)) => {
                let target = json!({ "targetId": frame, "flatten": true });
                let attached = self
                    .frame_call(tab, None, "Target.attachToTarget", target)
                    .await?;
                world.session = str_field(&attached, "sessionId")?;
                world.attached = true;
                self.frame_call(tab, Some(&world.session), method, params)
                    .await?
            }
            created => created?,
        };
        world.context = created["executionContextId"]
            .as_i64()
            .ok_or_else(|| EngineError::Engine("isolated world without a context".into()))?;
        Ok(world)
    }

    async fn frame_call(
        &self,
        tab: &Tab,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let sent = self.cdp.call(session, method, params);
        self.unless_dialog(tab, async { sent.await.map_err(engine) })
            .await
    }

    /// With `popups`, keeps the popups the person's next input would open
    /// closed ([`popup::ARM`]) until [`Shared::taken`]; `at` is where a press
    /// or release goes, and a press closes the popup of the one before. The
    /// guards disarm should the input be dropped first. A page that cannot be
    /// read now has no popup to keep closed.
    async fn arm(
        &self,
        tab: &Tab,
        popups: bool,
        fresh: bool,
        at: Option<[f64; 2]>,
    ) -> Option<Armed> {
        if !popups {
            return None;
        }
        if fresh {
            lock_frames(tab).popup = None;
        }
        let id = popup::next_id();
        let arm = |place: popup::Place| {
            format!(
                "({})({id}, {fresh}, {}, {})",
                popup::ARM,
                json!(popup::MENU_KEYS),
                json!(at.map(|at| place.point(at))),
            )
        };
        let mut world = Arc::new(FrameWorld {
            cdp: self.cdp.clone(),
            session: tab.session.clone(),
            attached: false,
            context: self.isolated_world(tab).await.ok()?,
        });
        let mut place = popup::Place::TAB;
        let Ok((mut undo, mut frame)) = self.arm_world(tab, &world, &arm(place)).await else {
            self.forget_world(tab).await;
            return None;
        };
        let mut armed = Armed::new();
        loop {
            armed.push((undo, world.clone(), place));
            // The input goes to a frame of another origin.
            let Ok(at) = serde_json::from_value::<[f64; 4]>(frame) else {
                break;
            };
            place = place.inner(at);
            if armed.len() == MAX_FRAME_DEPTH {
                break;
            }
            let next = arm(place);
            let next = self.arm_found_frame(tab, &world, &next);
            match tokio::time::timeout(FRAME_WITHIN, next).await {
                Ok(Ok(next)) => (world, (undo, frame)) = next,
                _ => break,
            }
        }
        Some(armed)
    }

    /// Disarms what [`Shared::arm`] armed: the popup the input `sent`
    /// kept closed ([`popup::TAKE`]), else what `sent` answered. A page
    /// that cannot be read opened none that this could tell.
    async fn taken(&self, tab: &Tab, armed: Option<Armed>, sent: Result<()>) -> Result<Driven> {
        let mut opened = None;
        for (undo, world, place) in armed.into_iter().flatten() {
            // The guard disarms, once a dialog in the way has closed.
            let Ok(taken) = self.in_frame(tab, &world, popup::TAKE).await else {
                continue;
            };
            undo.disarm();
            if let Some(popup) = popup::parse(&taken, place) {
                lock_frames(tab).popup = Some(world);
                opened = Some(popup);
            }
        }
        sent?;
        Ok(opened.map_or(Driven::Done, Driven::Popup))
    }

    /// Sets the person's pick in the popup `id`, the one the last press
    /// answered.
    async fn pick(&self, tab: &Tab, kind: &str, id: u64, wanted: Value) -> Result<Driven> {
        let call = format!("({})({}, {id}, {wanted})", popup::PICK, json!(kind));
        let world = lock_frames(tab).popup.clone();
        let session = world.as_ref().map_or(&tab.session, |w| &w.session);
        self.hear_stops(tab, session).await?;
        let why = match world {
            Some(world) => self.in_frame(tab, &world, &call).await?,
            None => self.in_world(tab, &call).await?,
        };
        match why.as_str() {
            Some("") => Ok(Driven::Done),
            why => Err(EngineError::NotInteractable(
                if kind == "select" {
                    "the menu"
                } else {
                    "the color picker"
                }
                .into(),
                why.unwrap_or("it could not be read").to_owned(),
            )),
        }
    }

    /// Types `text` into a focused date or time field key by key, as it
    /// ignores inserted text ([`popup::TEMPORAL_FOCUS`]); false, sending
    /// nothing, when the focus is no such field.
    async fn type_temporal(&self, tab: &Tab, text: &str) -> Result<bool> {
        if self.in_world(tab, popup::TEMPORAL_FOCUS).await.ok() != Some(Value::Bool(true)) {
            return Ok(false);
        }
        let method = "Input.dispatchKeyEvent";
        for key in text.chars().map(String::from) {
            let down = json!({ "type": "keyDown", "key": key, "text": key, "unmodifiedText": key });
            let up = json!({ "type": "keyUp", "key": key });
            // A key down is always released: should the press open a
            // dialog or be dropped, once the dialog closes.
            let release = Undo::new(&self.cdp, tab, method, up.clone());
            self.dispatch_key(tab, down).await?;
            release.disarm();
            self.dispatch_key(tab, up).await?;
        }
        Ok(true)
    }

    /// The element `expression` evaluates to in the isolated world, as a
    /// ref, or a status when it evaluates to no element. A string result
    /// carries the anchor lookup status. Once it found an element, the
    /// boolean expression `more`, evaluated in the same world, says whether
    /// another element matches too. A thrown expression fails with
    /// `thrown()`.
    async fn locate_by(
        self: &Arc<Self>,
        tab: &TabId,
        expression: &str,
        more: Option<&str>,
        thrown: impl FnOnce() -> EngineError,
    ) -> Result<LocateMatch<Located>> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let group = "clast-locate";
        let found = async {
            let context = self.isolated_world(&tab).await?;
            let found = self
                .call(
                    &tab,
                    "Runtime.evaluate",
                    json!({
                        "expression": expression,
                        "contextId": context,
                        "objectGroup": group,
                    }),
                )
                .await;
            if found.is_err() {
                self.forget_world(&tab).await;
            }
            let found = found?;
            if found.get("exceptionDetails").is_some() {
                return Err(thrown());
            }
            let Some(object) = found.pointer("/result/objectId").and_then(Value::as_str) else {
                return match found.pointer("/result/value").and_then(Value::as_str) {
                    Some("ambiguous") => Ok(LocateMatch::Ambiguous),
                    Some("invalid") => Err(EngineError::InvalidAnchor),
                    Some("unreadable") => Err(EngineError::Engine(
                        "could not read the anchor's matches".into(),
                    )),
                    _ => Ok(LocateMatch::Missing),
                };
            };
            let node = self
                .call(&tab, "DOM.describeNode", json!({ "objectId": object }))
                .await?;
            let node = node
                .pointer("/node/backendNodeId")
                .and_then(Value::as_i64)
                .ok_or_else(|| EngineError::Engine("node without a backend id".into()))?;
            let Some(more) = more else {
                return Ok(LocateMatch::Found((node, false)));
            };
            let counted = self
                .call(
                    &tab,
                    "Runtime.evaluate",
                    json!({ "expression": more, "contextId": context, "returnByValue": true }),
                )
                .await?;
            let more = counted.pointer("/result/value").and_then(Value::as_bool);
            more.map(|more| LocateMatch::Found((node, more)))
                .ok_or_else(|| EngineError::Engine("could not count the matches".into()))
        }
        .await;
        let _ = self
            .call(
                &tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": group }),
            )
            .await;
        // As for a snapshot: a navigation meanwhile would pair the ref with
        // the wrong document, and a commit can destroy the isolated world or
        // the found object mid-call, failing it.
        if tab.revision.get() != revision && !matches!(found, Err(EngineError::InvalidSelector(_)))
        {
            return Err(EngineError::StaleRevision(
                "page navigated while locating; retry".into(),
            ));
        }
        let (node, more) = match found? {
            LocateMatch::Found(node) => node,
            LocateMatch::Ambiguous => return Ok(LocateMatch::Ambiguous),
            LocateMatch::Missing => return Ok(LocateMatch::Missing),
        };
        let mut refs = tab.refs.lock().await;
        refs.enter(revision);
        Ok(LocateMatch::Found(Located {
            r#ref: refs.assign(node),
            more,
        }))
    }

    /// The element as an object in the isolated world of its document.
    async fn isolated_element(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
        group: &str,
    ) -> Result<Object> {
        let resolved = async {
            let context = self.world_of(tab, element).await?;
            self.on_element(
                tab,
                r,
                element.session(tab),
                "DOM.resolveNode",
                json!({ "backendNodeId": element.node, "executionContextId": context, "objectGroup": group }),
            )
            .await
        }
        .await;
        match element.frame {
            // The frame's next document can have an element with this id.
            Some(_) if self.moved(tab, tab.revision.get(), element).await? => {
                return Err(EngineError::StaleRef(r.to_owned()));
            }
            Some(_) => {}
            None if resolved.is_err() => self.forget_world(tab).await,
            None => {}
        }
        let id = resolved?
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))?;
        Ok(Object {
            session: element.session(tab).to_owned(),
            id,
        })
    }

    /// Marks the target on both sides of focus. A closed shadow root can
    /// retarget the focus event to its host before our listener sees it.
    async fn focus_for_input(&self, tab: &Tab, r: &str, element: &Element) -> Result<()> {
        let group = "clast-focus";
        let focused = async {
            let object = self.isolated_element(tab, r, element, group).await?;
            self.on_isolated(tab, &object, MARK_PASSWORD, json!([]))
                .await?;
            self.focus(tab, r, &object).await?;
            self.on_isolated(tab, &object, MARK_PASSWORD, json!([]))
                .await?;
            self.focus_reaches(tab, r, element).await
        }
        .await;
        self.release(tab, element, group).await;
        focused?;
        self.element(tab, r).await.map(drop)
    }

    /// Types `text` where the focus is in the document of `element`: a handler
    /// can have moved it to another one. Without a ref, wherever it is.
    async fn insert_text(
        &self,
        tab: &Tab,
        r: Option<&str>,
        element: &Element,
        text: &str,
    ) -> Result<()> {
        if let Some(r) = r {
            self.focus_reaches(tab, r, element).await?;
        }
        let session = Some(element.session(tab));
        self.frame_call(tab, session, "Input.insertText", json!({ "text": text }))
            .await
            .map(drop)
    }

    async fn focus(&self, tab: &Tab, r: &str, object: &Object) -> Result<()> {
        let target = json!({ "objectId": object.id });
        self.on_element(tab, r, &object.session, "DOM.focus", target)
            .await
            .map(drop)
    }

    /// What [`HIT_CHECK`] says of `object` and a point in its document.
    async fn hit_check(&self, tab: &Tab, object: &Object, [x, y]: [f64; 2]) -> Result<String> {
        let at = json!([{ "value": x }, { "value": y }]);
        self.on_isolated(tab, object, &script(HIT_CHECK), at).await
    }

    /// Checks the element (see [`HIT_CHECK`]), then presses and releases at
    /// (x, y).
    async fn checked_click(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
        x: f64,
        y: f64,
    ) -> Result<()> {
        let group = "clast-click";
        let object = self.isolated_element(tab, r, element, group).await?;
        let checked = self.hit_check(tab, &object, [x, y]).await;
        self.release(tab, element, group).await;
        verdict(r, &checked?, "ok")?;
        self.element(tab, r).await?;
        self.press_at(tab, [x, y]).await
    }

    /// Presses and releases the left button where the pointer is, or taps
    /// there in a tab with touch.
    async fn press_at(&self, tab: &Tab, [x, y]: [f64; 2]) -> Result<()> {
        let held = keys::modifiers(&lock_held(tab));
        let mouse = |kind| json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1, "modifiers": held });
        let (method, press, release, undo) = if tab.has_touch() {
            (
                touch::METHOD,
                touch::event("touchStart", Some([x, y]), held),
                touch::event("touchEnd", None, held),
                touch::event("touchCancel", None, held),
            )
        } else {
            (
                "Input.dispatchMouseEvent",
                mouse("mousePressed"),
                mouse("mouseReleased"),
                mouse("mouseReleased"),
            )
        };
        // A press is always followed by a release, so a dropped click never
        // leaves the button down in the page, nor does one whose release a
        // dialog keeps from being sent.
        let undo = Undo::new(&self.cdp, tab, method, undo);
        // A page that closes itself on the click detaches its session, and
        // Chromium may drop the input's reply: the click was delivered (#705).
        // A detach alone is no proof (another inspector can take the session
        // over), so the target must be gone too. Returns whether it is.
        let input = |event| async move {
            let Err(e) = self.call_input(tab, method, event).await else {
                return Ok(false);
            };
            if e.detached
                && self
                    .live_targets()
                    .await
                    .is_ok_and(|live| !live.contains_key(&tab.target))
            {
                return Ok(true);
            }
            Err(engine(e))
        };
        if self.unless_dialog(tab, input(press)).await? {
            undo.disarm();
            return Ok(());
        }
        self.unless_dialog(tab, async move {
            undo.disarm();
            input(release).await
        })
        .await
        .map(drop)
    }

    /// The accessibility tree of the tab's page, or of the subtree of the
    /// element behind `root`, and the passwords it hides inside any text.
    async fn snapshot_at(
        self: &Arc<Self>,
        tab: &TabId,
        root: Option<&str>,
        show_revealed_passwords: bool,
    ) -> Result<(PageSnapshot, Vec<String>)> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let root = match root {
            Some(r) => Some((r, self.element(&tab, r).await?)),
            None => None,
        };
        let url = str_field(&self.main_frame(&tab).await?, "url")?;
        let (read, gone) = tokio::join!(
            self.documents(&tab, show_revealed_passwords),
            self.gone_documents(&tab),
        );
        let (mut documents, frames, left) = read?;
        // A navigation between these calls would pair refs with the wrong
        // document; refuse rather than hand out refs that point nowhere.
        if tab.revision.get() != revision {
            return Err(EngineError::Engine(
                "page navigated during snapshot; retry".into(),
            ));
        }
        // A frame that crashed alone is left out; without the page's own
        // renderer what was read is gone as well.
        if self.cdp.crashed(&tab.session) {
            return Err(EngineError::PageCrashed);
        }
        let mut values = Hidden::default();
        if !show_revealed_passwords {
            // Read after the documents: a value the page copied was reported
            // before it.
            let held = held_passwords(&tab.log).values();
            values = snapshot::redact_copied_password_values(&mut documents, &held);
        }
        let mut hidden = false;
        let within = match &root {
            None => None,
            Some((r, element)) => {
                let document = |of: &Element| {
                    let same = |frame: &Option<Arc<FrameDocument>>| {
                        frame.as_ref().map(|f| f.loader()) == of.loader()
                    };
                    frames.iter().position(same)
                };
                let through = element.outwards();
                let left = |e: &&Element| document(e).is_some_and(|i| left.contains(&i));
                let read = document(element);
                // The frame elements around it whose document was read, the
                // innermost first: that document leaves out a frame it hides.
                let mut around = through[1..].iter().filter_map(|frame| {
                    let around = &documents[document(frame)?];
                    Some(around.frames.get(&frame.node))
                });
                let shown = match read {
                    Some(_) => around.find(|shown| *shown == Some(&None)).flatten(),
                    None => around.next().flatten(),
                };
                // Without its own document, what is shown is another one.
                if matches!(shown, Some(Some(_))) || through.iter().any(left) {
                    return Err(EngineError::StaleRef(r.to_string()));
                }
                if shown.is_some() {
                    return Err(EngineError::Engine(format!(
                        "the frame of {r} could not be read; retry"
                    )));
                }
                hidden = read.is_none();
                read.map(|document| (document, element.node))
            }
        };
        let rendered = {
            let mut refs = tab.refs.lock().await;
            refs.enter(revision);
            refs.retire(&gone);
            let assign = |document: usize, node| {
                refs.assign(Element {
                    node,
                    frame: frames[document].clone(),
                })
            };
            (!hidden)
                .then(|| snapshot::render(&documents, &values, within, assign))
                .flatten()
        };
        let text = match (rendered, root) {
            (Some(text), _) => text,
            (None, None) => String::new(),
            // No node in the tree: a removed element is stale, as in WebKit;
            // a live one that is hidden shows nothing.
            (None, Some((r, element))) => {
                let group = "clast-root";
                let state = async {
                    let object = self.isolated_element(&tab, r, &element, group).await?;
                    self.on_isolated(&tab, &object, CONNECTED_CHECK, json!([]))
                        .await
                }
                .await;
                self.release(&tab, &element, group).await;
                if state? != "connected" || tab.revision.get() != revision {
                    return Err(EngineError::StaleRef(r.to_owned()));
                }
                String::new()
            }
        };
        let snapshot = PageSnapshot {
            held: None,
            url,
            text,
            revision,
        };
        Ok((snapshot, values.into_inside()))
    }

    /// AX details of draggables and the backend IDs of password fields to hide.
    async fn snapshot_elements(
        &self,
        tab: &Tab,
        within: &Element,
        show_revealed_passwords: bool,
    ) -> Result<(HashMap<i64, Value>, HashSet<i64>)> {
        enum Found {
            Password(i64),
            Draggable(i64, Value),
        }
        // Documents of one renderer are read at once: each frees its own.
        let group = format!("clast-snapshot-{}", within.loader().unwrap_or_default());
        let session = Some(within.session(tab));
        let context = self.world_of(tab, within).await?;
        let expression = format!("({SNAPSHOT_ELEMENTS})({show_revealed_passwords})");
        let found = self
            .frame_call(
                tab,
                session,
                "Runtime.evaluate",
                json!({ "expression": expression, "contextId": context, "objectGroup": group }),
            )
            .await;
        if found.is_err() && within.frame.is_none() {
            self.forget_world(tab).await;
        }
        let elements = async {
            let found = found?;
            if let Some(thrown) = found.get("exceptionDetails") {
                let why = thrown.pointer("/exception/description");
                let why = why.and_then(Value::as_str).unwrap_or("no reason given");
                return Err(EngineError::Engine(format!(
                    "the snapshot script failed: {why}"
                )));
            }
            if found["result"]["subtype"] == "null" {
                return Ok((HashMap::new(), HashSet::new()));
            }
            let object = str_field(&found["result"], "objectId")?;
            let properties = self
                .frame_call(
                    tab,
                    session,
                    "Runtime.getProperties",
                    json!({ "objectId": object, "ownProperties": true }),
                )
                .await?;
            let objects = properties["result"].as_array().ok_or_else(|| {
                EngineError::Engine("snapshot elements without properties".into())
            })?;
            let nodes = objects.iter().map(|property| async {
                let name = str_field(property, "name")?;
                let object = str_field(&property["value"], "objectId")?;
                if name.starts_with("password") {
                    let node = self
                        .frame_call(
                            tab,
                            session,
                            "DOM.describeNode",
                            json!({ "objectId": object, "depth": 0 }),
                        )
                        .await?;
                    let backend = node["node"]["backendNodeId"].as_i64().ok_or_else(|| {
                        EngineError::Engine("password field without a backend node".into())
                    })?;
                    Ok(Some(Found::Password(backend)))
                } else {
                    // DescribeNode would send an inline image's whole source.
                    let tree = self
                        .frame_call(
                            tab,
                            session,
                            "Accessibility.getPartialAXTree",
                            json!({ "objectId": object, "fetchRelatives": false }),
                        )
                        .await;
                    Ok(tree.ok().and_then(|mut tree| {
                        let node = tree.pointer_mut("/nodes/0")?;
                        let backend = node["backendDOMNodeId"].as_i64()?;
                        snapshot::draggable_in_ax(node)
                            .then(|| Found::Draggable(backend, node.take()))
                    }))
                }
            });
            let (mut draggables, mut passwords) = (HashMap::new(), HashSet::new());
            for node in join_all(nodes).await {
                match node? {
                    Some(Found::Password(backend)) => {
                        passwords.insert(backend);
                    }
                    Some(Found::Draggable(backend, node)) => {
                        draggables.insert(backend, node);
                    }
                    None => {}
                }
            }
            Ok((draggables, passwords))
        }
        .await;
        self.release(tab, within, &group).await;
        elements
    }

    /// The element behind `r`, checked against the tab's current revision
    /// and the document its frame shows.
    async fn element(&self, tab: &Tab, r: &str) -> Result<Element> {
        let revision = tab.revision.get();
        let element = {
            let mut refs = tab.refs.lock().await;
            refs.enter(revision);
            refs.resolve(r)?
        };
        if element.frame.is_some() && self.moved(tab, revision, &element).await? {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        Ok(element)
    }

    /// [`Shared::element`] for input, which waits for stops first
    /// ([`Shared::hear_stops`]).
    async fn input_element(&self, tab: &Tab, r: &str) -> Result<Element> {
        let mut element = self.element(tab, r).await;
        if let Ok(found) = &element {
            let asked = self.hear_stops(tab, found.session(tab)).await;
            // The page can have changed meanwhile: a frame that went away
            // answers with an error of its session, and its ref is stale.
            if matches!(asked, Ok(true) | Err(EngineError::Engine(_))) {
                element = self.element(tab, r).await;
            }
            if element.is_ok() {
                asked?;
            }
        }
        element.map_err(EngineError::before_input)
    }

    /// [`Shared::element`] for work in the page's own coordinates.
    async fn page_element(&self, tab: &Tab, r: &str) -> Result<Element> {
        in_page(r, self.element(tab, r).await?)
    }

    /// Lets the page paint what it was told before.
    async fn paint(&self, tab: &Tab) -> Result<Value> {
        self.until_frame(
            tab,
            "requestAnimationFrame(() => requestAnimationFrame(done))",
        )
        .await
    }

    /// Waits until `script` calls `done` from a frame of the page. One that
    /// paints nothing gets a quarter of a second.
    async fn until_frame(&self, tab: &Tab, script: &str) -> Result<Value> {
        let context = self.isolated_world(tab).await?;
        let painted = format!("new Promise((done) => {{ {script}; setTimeout(done, 250); }})");
        let painted = json!({ "expression": painted, "contextId": context, "awaitPromise": true });
        self.call(tab, "Runtime.evaluate", painted).await
    }

    async fn viewport_sample(&self, tab: &Tab) -> Result<[f64; 6]> {
        // innerWidth counts the scrollbar shown in the PNG. The isolated
        // world's reads are the page's, out of its scripts' reach.
        let context = self.isolated_world(tab).await?;
        let reply = self
            .call(
                tab,
                "Runtime.evaluate",
                json!({
                    "expression": "[innerWidth, innerHeight, scrollX, scrollY, devicePixelRatio, visualViewport?.scale ?? 1]",
                    "contextId": context,
                    "returnByValue": true,
                }),
            )
            .await;
        if reply.is_err() {
            self.forget_world(tab).await;
        }
        serde_json::from_value(reply?["result"]["value"].take())
            .map_err(|_| EngineError::Engine("the viewport size could not be read".into()))
    }
}

/// `input` as a running pick takes it: only the left button picks.
fn picked_by(input: &DriveInput, press: Press) -> std::borrow::Cow<'_, DriveInput> {
    match input {
        DriveInput::Click { at, .. } if press.middle => {
            std::borrow::Cow::Owned(DriveInput::RightClick { at: *at })
        }
        input => std::borrow::Cow::Borrowed(input),
    }
}

/// The keys held with `press`, as CDP's `modifiers`.
fn keys_of(press: Press) -> u8 {
    let platform = match (press.platform, cfg!(target_os = "macos")) {
        (false, _) => 0,
        (true, true) => META,
        (true, false) => CONTROL,
    };
    platform | if press.shift { SHIFT } else { 0 }
}

/// How long adoption remembers a new popup until a scan decides on it
/// ([`ChromiumContext::adopt_popups`]); the scan follows within
/// milliseconds.
const POPUP_HEARD_FOR: Duration = Duration::from_secs(2);

/// How long a scan waits for the session the browser attached to a popup
/// it holds, when the popup is listed before that event came. Past it the
/// popup is attached to as any other page, which is right for one the
/// browser never held.
const POPUP_SESSION_WAIT: Duration = Duration::from_secs(1);

/// How long the setup of the popups of one scan may take before they are tabs
/// all the same (#801). A tab whose server is quick then shows its page once
/// it is listed.
const POPUP_SETUP_WAIT: Duration = Duration::from_millis(250);

/// The pause before [`ChromiumContext::adopt_popups`] scans again.
const POPUP_RESCAN_AFTER: Duration = Duration::from_millis(100);

/// The same while a link waits for its page, which comes at once if at all.
const LINK_RESCAN_AFTER: Duration = Duration::from_millis(20);

/// How long a link waits for its page, which Chromium makes at once unless it
/// blocks it.
const LINK_HEARD_FOR: Duration = Duration::from_millis(500);

/// How long the next click may wait for the tab of the last one
/// ([`Shared::press_turn`]). By then a link without a page is forgotten: with
/// one of another tab, nothing would say whose page the next one is.
const LINK_SETTLES_WITHIN: Duration = Duration::from_secs(1);
const _: () = assert!(LINK_HEARD_FOR.as_millis() < LINK_SETTLES_WITHIN.as_millis());

/// How long adoption remembers a tab that was live, so a popup whose
/// opener closed right after opening it still names that opener.
const OPENER_KNOWN_FOR: Duration = Duration::from_secs(10);

/// The session a popup is held for before its first script, and until when to
/// wait for its setup.
type Held = (String, Instant);

type Answers = std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// The replies still to come to the setup of a tab that a page opened, and
/// whether it asked for certificate errors ([`Shared::finish_setup`]).
type Setup = (Answers, bool);

/// The pages this service makes itself. Like one that a click with Ctrl held
/// opens, the browser names no opener for them.
#[derive(Default)]
struct OwnPages {
    /// Calls under way, whose page may be there already.
    making: usize,
    made: Vec<(String, Instant)>,
}

/// One call of [`OwnPages::making`], also when it is dropped midway.
struct MakingPage<'a>(&'a std::sync::Mutex<OwnPages>);

impl<'a> MakingPage<'a> {
    fn new(own: &'a std::sync::Mutex<OwnPages>) -> Self {
        own.lock().unwrap_or_else(|e| e.into_inner()).making += 1;
        Self(own)
    }

    fn made(&self, target: &str) {
        let mut own = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Nobody takes an older one for a link's any more.
        own.made.retain(|(_, at)| at.elapsed() < POPUP_HEARD_FOR);
        own.made.push((target.to_owned(), Instant::now()));
    }
}

impl Drop for MakingPage<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).making -= 1;
    }
}

/// A tab attached since adoption last looked: its target, id, session and
/// passwords.
type Attached = (String, TabId, String, evidence::Held);

/// A popup heard being made ([`Opens::created`]).
type Created = (u64, String, String, Instant, Option<Option<TabId>>);

/// What [`ChromiumContext::adopt_popups`] heard, in the order the browser
/// sent it.
#[derive(Default)]
struct Opens {
    /// The number of the next event heard.
    next: u64,
    /// The popups to open behind the shown tab.
    behind: HashSet<String>,
    /// The ones that a link opened, for which Chromium names no opener, each
    /// with the number of the click.
    linked: HashMap<String, u64>,
    /// Each `Page.windowOpen`: its number, the opener's session, and
    /// whether a click or key allowed it, and then behind the shown tab.
    opens: Vec<(u64, String, Option<bool>, Instant)>,
    /// Each popup a page made: its number, its target, its opener's, when
    /// it was heard, and its opener once decided (`Some(None)`: refused).
    /// Kept until the scan's decision holds or the browser stops listing
    /// it, since the browser may list it with no opener by then.
    created: Vec<Created>,
    /// Each refused popup not yet reported, by target: the tab that made
    /// it. Kept until the popup is known to be gone.
    refused: HashMap<String, TabId>,
    /// Tabs seen live, by target: their id, session and passwords.
    known: HashMap<String, (TabId, String, evidence::Held, Instant)>,
    /// The context whose pages [`Opens::paused`] and [`Opens::unwanted`]
    /// hold; other contexts' pages are theirs to resume.
    context: String,
    /// Each popup of the context the browser holds before its first
    /// script, by target: the session it attached for, and when.
    paused: HashMap<String, (String, Instant)>,
    /// Sessions the browser attached for pages that are no popup, and
    /// popups nobody decided on, by target: they wait to be resumed.
    unwanted: Vec<(String, String)>,
    /// Each link that asked for a new tab or window ([`cdp::LINK_OPENS`]) and
    /// got none yet: its page's session, whether a click or key allowed it, and
    /// then behind the shown tab, its number, and when.
    links: Vec<(String, Option<bool>, u64, Instant)>,
    /// The pages of the context made with no opener: such a link's, or one of
    /// [`OwnPages`].
    lone: Vec<(u64, String, Instant)>,
    /// The ones of them held before their first script, as in `paused`.
    lone_paused: HashMap<String, (String, Instant)>,
}

impl Opens {
    fn new(context: &str) -> Self {
        Self {
            context: context.to_owned(),
            ..Self::default()
        }
    }

    /// Takes in `e`; true when it made a popup, which a scan decides on,
    /// or left a page waiting that a scan must resume.
    fn hear(&mut self, e: &cdp::Event) -> bool {
        let allowed =
            |params: &Value| (params["userGesture"] == true).then(|| params["behind"] == true);
        self.next += 1;
        match (e.method.as_str(), &e.session) {
            ("Target.attachedToTarget", None) => {
                let info = &e.params["targetInfo"];
                let waiting = e.params["waitingForDebugger"] == true;
                let (Some(session), Some(target)) =
                    (e.params["sessionId"].as_str(), info["targetId"].as_str())
                else {
                    return false;
                };
                // Sessions this service attached itself, and other
                // contexts' pages, are not waiting on this scan.
                if !waiting || info["browserContextId"].as_str() != Some(&self.context) {
                    return false;
                }
                let paused = (session.to_owned(), Instant::now());
                // Its link may have been matched before this event came.
                if info["openerId"].is_string() || self.heard(target) {
                    (self.paused).insert(target.to_owned(), paused);
                } else if !self.links.is_empty() {
                    // The event that it was made can be lost, but not this one.
                    self.note_lone(target);
                    (self.lone_paused).insert(target.to_owned(), paused);
                } else {
                    (self.unwanted).push((target.to_owned(), session.to_owned()));
                }
                true
            }
            // A refused popup is gone: a scan reports it.
            ("Target.targetDestroyed", None) => {
                let gone = e.params["targetId"].as_str().unwrap_or_default();
                self.lone.retain(|(_, target, _)| target != gone);
                self.lone_paused.remove(gone);
                self.refused.contains_key(gone)
            }
            ("Page.windowOpen", Some(session)) => {
                let allowed = allowed(&e.params);
                (self.opens).push((self.next, session.clone(), allowed, Instant::now()));
                false
            }
            ("Target.targetCreated", None) => {
                let info = &e.params["targetInfo"];
                if let (Some(target), Some(opener)) =
                    (info["targetId"].as_str(), info["openerId"].as_str())
                {
                    (self.created).push((
                        self.next,
                        target.to_owned(),
                        opener.to_owned(),
                        Instant::now(),
                        None,
                    ));
                } else if let Some(target) = info["targetId"].as_str()
                    && info["type"] == "page"
                    && info["browserContextId"].as_str() == Some(&self.context)
                    // One made before anybody listened has an address.
                    && info["url"] == ""
                {
                    self.note_lone(target);
                }
                true
            }
            (cdp::LINK_OPENS, Some(session)) => {
                let allowed = allowed(&e.params);
                let link = e.params["link"].as_u64().unwrap_or_default();
                (self.links).push((session.clone(), allowed, link, Instant::now()));
                true
            }
            _ => false,
        }
    }

    fn note_lone(&mut self, target: &str) {
        let noted = self.lone.iter().any(|(_, lone, _)| lone == target);
        if !noted && !self.known.contains_key(target) && !self.heard(target) {
            (self.lone).push((self.next, target.to_owned(), Instant::now()));
        }
    }

    /// Lets go of the pages this service made.
    fn leave_own(&mut self, own: &OwnPages) {
        self.lone
            .retain(|(_, target, _)| own.made.iter().all(|(made, _)| made != target));
        for (made, _) in &own.made {
            let paused = self.lone_paused.remove(made);
            (self.unwanted).extend(paused.map(|(session, _)| (made.clone(), session)));
        }
    }

    /// Makes a popup of each page that a link opened with no opener, for the
    /// tab with the link. True when another scan must tell.
    fn match_links(&mut self, own: &OwnPages) -> bool {
        self.leave_own(own);
        self.forget_old_links();
        // Each context hears of every link. The tabs of this one are known by
        // now, and so are those that closed a moment ago.
        let known = |session: &str| self.known.values().any(|(_, known, ..)| known == session);
        let (links, _) = std::mem::take(&mut self.links)
            .into_iter()
            .partition(|(session, ..)| known(session));
        self.links = links;
        if self.links.is_empty() {
            let paused = std::mem::take(&mut self.lone_paused).into_iter();
            (self.unwanted).extend(paused.map(|(target, (session, _))| (target, session)));
            return false;
        }
        if self.lone.is_empty() || own.making > 0 {
            return true;
        }
        // Links of two tabs at once: nothing says which page is whose.
        let first = self.links[0].0.clone();
        if self.links.iter().any(|(session, ..)| *session != first) {
            self.links
                .iter_mut()
                .for_each(|(_, allowed, ..)| *allowed = None);
        }
        let pages = self.links.len().min(self.lone.len());
        for ((session, allowed, link, _), (n, target, at)) in
            self.links.drain(..pages).zip(self.lone.drain(..pages))
        {
            let opener = self
                .known
                .iter()
                .find(|(_, (_, known, ..))| *known == session);
            let (opener, id) = opener.map_or_else(Default::default, |(target, (id, ..))| {
                (target.clone(), Some(id.clone()))
            });
            let paused = self.lone_paused.remove_entry(&target);
            self.paused.extend(paused);
            let decided = Some(id.filter(|_| allowed.is_some()));
            if allowed == Some(true) {
                self.behind.insert(target.clone());
            }
            self.linked.insert(target.clone(), link);
            self.created.push((n, target, opener, at, decided));
        }
        !self.links.is_empty() || !self.lone_paused.is_empty()
    }

    /// Notes tab `id` live on `target` with `session`, and what its password
    /// fields hold.
    fn live(&mut self, target: &str, id: TabId, session: String, held: evidence::Held) {
        (self.known).insert(target.to_owned(), (id, session, held, Instant::now()));
    }

    /// What tab `id` held, also once it closed.
    fn held(&self, id: &TabId) -> evidence::Held {
        let mut known = self.known.values();
        known
            .find(|(known, ..)| known == id)
            .map(|(_, _, held, _)| held.clone())
            .unwrap_or_default()
    }

    /// Whether popup `target` was heard being made.
    fn heard(&self, target: &str) -> bool {
        (self.created.iter()).any(|(_, created, ..)| created == target)
    }

    /// Whether popup `target`, heard being made, may still be given the
    /// session the browser attached to hold it: attaching to it any other
    /// way would wait for a page that only that session can resume.
    fn awaits_session(&self, target: &str) -> bool {
        (self.created.iter())
            .any(|(_, created, _, at, _)| created == target && at.elapsed() < POPUP_SESSION_WAIT)
    }

    /// Forgets popup `target` once its decision holds: adopted, or closed.
    fn settle(&mut self, target: &str) {
        self.created.retain(|(_, created, ..)| created != target);
        self.behind.remove(target);
        self.linked.remove(target);
        self.paused.remove(target);
    }

    /// The popups of `context` a `Target.getTargets` `reply` lists that are
    /// not `seen`; `seen` keeps only targets still listed.
    fn undecided(
        &mut self,
        reply: &Value,
        context: &str,
        seen: &mut HashSet<String>,
    ) -> Result<Vec<String>> {
        let infos = reply["targetInfos"]
            .as_array()
            .ok_or_else(|| EngineError::Engine("Target.getTargets without targetInfos".into()))?;
        let mut present = HashSet::new();
        let mut popups = Vec::new();
        for info in infos {
            if info["browserContextId"].as_str() != Some(context) || info["subtype"].is_string() {
                continue;
            }
            let target = str_field(info, "targetId")?;
            // Once its opener closed, the browser names the opener's opener
            // or none: a popup heard being made is one all the same.
            let popup = info["openerId"].is_string() || self.heard(&target);
            if popup && !seen.contains(&target) {
                popups.push(target.clone());
            }
            present.insert(target);
        }
        seen.retain(|target| present.contains(target));
        // One heard after this reply is listed by the next.
        let now = Instant::now();
        self.created.retain(|(_, target, _, at, _)| {
            present.contains(target) || now.duration_since(*at) < POPUP_HEARD_FOR
        });
        Ok(popups)
    }

    /// Where `target` came among the popups heard; last when not heard.
    fn order(&self, target: &str) -> u64 {
        (self.created.iter())
            .find(|(_, created, ..)| created == target)
            .map_or(u64::MAX, |(n, ..)| *n)
    }

    /// The opener of popup `target` when a click or key allowed it. Chromium
    /// sends a popup's `Page.windowOpen` on its opener's session before the
    /// popup's `Target.targetCreated`, and one page's opens come in order,
    /// so the popup takes its opener's last open before it. An open no
    /// popup followed is never the last before a later popup's own. A popup
    /// not heard (after a lag) or whose opener was never seen live is not
    /// allowed. Asked again, as after a failed close, it answers the same.
    fn allowed(&mut self, target: &str) -> Option<TabId> {
        let i = (self.created.iter()).position(|(_, created, ..)| created == target)?;
        if let Some(decided) = &self.created[i].4 {
            return decided.clone();
        }
        let paired = self.pair(self.created[i].0, &self.created[i].2.clone());
        if matches!(paired, Some((_, true))) {
            self.behind.insert(target.to_owned());
        }
        let decided = paired.map(|(opener, _)| opener);
        self.created[i].4 = Some(decided.clone());
        decided
    }

    /// Notes that popup `target` is refused, for the tab that made it: the
    /// opener heard with it, or for one not heard (after a lag) the one the
    /// `Target.getTargets` `reply` names. An opener never seen live gets no
    /// report. The first one found holds: later the browser may name the
    /// opener's opener.
    fn refuse(&mut self, target: &str, reply: &Value) {
        let opener = match (self.created.iter()).find(|(_, t, ..)| t == target) {
            Some((_, _, opener, _, _)) => Some(opener.as_str()),
            None => (reply["targetInfos"].as_array().into_iter().flatten())
                .find(|info| info["targetId"] == target)
                .and_then(|info| info["openerId"].as_str()),
        };
        if let Some((id, ..)) = opener.and_then(|opener| self.known.get(opener)) {
            (self.refused.entry(target.to_owned())).or_insert_with(|| id.clone());
        }
    }

    /// The tabs to report to for the refused popups a `Target.getTargets`
    /// `reply` no longer lists, each once.
    fn refused_gone(&mut self, reply: &Value) -> Vec<TabId> {
        let listed: HashSet<&str> = (reply["targetInfos"].as_array().into_iter().flatten())
            .filter_map(|info| info["targetId"].as_str())
            .collect();
        (self.refused)
            .extract_if(|target, _| !listed.contains(target.as_str()))
            .map(|(_, opener)| opener)
            .collect()
    }

    /// The opener `opener` of a popup heard as event `n`, if the open
    /// before it was allowed, and whether the popup stays behind it.
    fn pair(&mut self, n: u64, opener: &str) -> Option<(TabId, bool)> {
        let (id, session, ..) = self.known.get(opener)?.clone();
        let (j, _) = (self.opens.iter().enumerate())
            .filter(|(_, (m, from, _, _))| *from == session && *m < n)
            .max_by_key(|(_, (m, _, _, _))| *m)?;
        let (_, _, allowed, _) = self.opens.remove(j);
        Some((id, allowed?))
    }

    fn forget_old_links(&mut self) {
        self.links.retain(|(.., at)| at.elapsed() < LINK_HEARD_FOR);
        self.lone.retain(|(.., at)| at.elapsed() < POPUP_HEARD_FOR);
    }

    fn forget_old(&mut self) {
        self.forget_old_links();
        let now = Instant::now();
        let fresh = |at: &Instant, within| now.duration_since(*at) < within;
        // A popup no decision came for must not wait for ever.
        let unwanted = &mut self.unwanted;
        self.paused.retain(|target, (session, at)| {
            let keep = fresh(at, POPUP_HEARD_FOR);
            if !keep {
                unwanted.push((target.clone(), std::mem::take(session)));
            }
            keep
        });
        self.lone_paused.retain(|target, (session, at)| {
            let keep = fresh(at, POPUP_HEARD_FOR);
            if !keep {
                unwanted.push((target.clone(), std::mem::take(session)));
            }
            keep
        });
        self.opens
            .retain(|(_, _, _, at)| fresh(at, POPUP_HEARD_FOR));
        self.known.retain(|_, (.., at)| fresh(at, OPENER_KNOWN_FOR));
    }
}

/// The events [`ChromiumContext::adopt_popups`] reads, and the popups it
/// decided on.
struct PageDiscovery {
    events: tokio::sync::broadcast::Receiver<cdp::Event>,
    held: tokio::sync::mpsc::UnboundedReceiver<cdp::Event>,
    seen: HashSet<String>,
}

impl ChromiumContext {
    /// The OpenSearch description the page links to; none for a tab that is
    /// not loaded.
    pub async fn search_link(&self, tab: &TabId) -> Result<Option<SearchLink>> {
        let Some(tab) = self.live_tab(tab).await? else {
            return Ok(None);
        };
        let context = self.isolated_world(&tab).await?;
        let found = self
            .call(
                &tab,
                "Runtime.evaluate",
                json!({ "expression": SearchLink::SCRIPT, "contextId": context }),
            )
            .await;
        if found.is_err() {
            self.forget_world(&tab).await;
        }
        let found = found?;
        Ok(found["result"]["value"]
            .as_str()
            .and_then(SearchLink::parse))
    }

    /// Lays `tab` out for the view that shows it (#397): a viewport of
    /// `css` CSS pixels at `scale` pixels each, instead of the launch size
    /// stretched over the view. It stays until the next call.
    pub async fn set_view(&self, tab: &TabId, css: [f64; 2], scale: f64) -> Result<()> {
        let tab = self.tab(tab).await?;
        let mut sizing = tab.sizing.lock().await;
        let css = css.map(|side| side.round().max(1.0));
        *tab.view_size.lock().unwrap_or_else(|e| e.into_inner()) = Some(css);
        // An override names the viewport's size too, and the window keeps
        // its own under it: it takes this one when the override ends.
        let scaled = (scale != 1.0).then_some(Scaled { scale, css });
        if sizing.explicit.is_some() {
            sizing.automatic = scaled;
            return Ok(());
        }
        let was = *tab.scaled.lock().unwrap_or_else(|e| e.into_inner());
        let set = match (was, scaled) {
            // As in `set_density`: Chromium puts back the size it had when a
            // screenshot started.
            (None, None) => {
                let _capture = tab.capture.lock().await;
                self.size_window(&tab, css).await
            }
            _ if was == scaled => return Ok(()),
            _ => self.set_density(&tab, scaled, true).await,
        };
        if !density_taken(&set) {
            return set;
        }
        sizing.automatic = scaled;
        let shown = async {
            set?;
            self.viewport_becomes(&tab, css).await
        }
        .await;
        if scaled.is_none() {
            let scale = self.cdp.scale();
            tab.owe_picture(Scaled { scale, css });
        }
        shown
    }

    /// [`Context::screenshot`] with the frame of the element it maps onto,
    /// for a host that sends both on.
    pub async fn screenshot_with_frame(
        &self,
        tab: &TabId,
        area: &Area,
    ) -> Result<(Screenshot, Option<Frame>)> {
        self.capture(tab, area, false).await
    }

    async fn discover_pages(&self) -> Result<PageDiscovery> {
        let events = self.cdp.subscribe();
        let held = self.cdp.subscribe_held_pages();
        let (method, params) = cdp::discover(true);
        self.cdp.call(None, method, params).await.map_err(engine)?;
        Ok(PageDiscovery {
            events,
            held,
            seen: HashSet::new(),
        })
    }

    /// From now on a new tab closes once it turns out to be a download only.
    /// For a window, where it would stay as an empty tab. To be called after
    /// [`Context::set_app_requests`].
    pub fn close_download_tabs(&self) {
        if let Some(files) = self.files.get() {
            files.close_download_tabs();
        }
    }

    /// Other limits than the usual ones for a download that waits for its
    /// answer: below `reserve` free bytes it stops once it has more than
    /// `small`. For tests, after [`Context::set_app_requests`].
    #[doc(hidden)]
    pub fn keep_free(&self, reserve: u64, small: u64) {
        if let Some(files) = self.files.get() {
            let least = 0;
            files.keep_free(file_activity::Keep {
                reserve,
                small,
                least,
            });
        }
    }

    /// `tab` is no such tab: somebody uses the page in it, which its opener
    /// may have filled without loading one.
    pub fn keep_tab(&self, tab: &TabId) {
        if let Some(files) = self.files.get() {
            files.keep_tab(tab);
        }
    }

    /// Makes a tab of each popup this context's pages open, until the
    /// context goes ([`LaunchOptions::adopt_popups`]). Only adopts: closes
    /// stay with the tab's own watcher, so it can run beside opens.
    ///
    /// `chrome-headless-shell` has no popup blocker, so the click rule is
    /// kept here: Chromium reports each `window.open` or link to a new
    /// window on the opener's session (`Page.windowOpen`) right before the
    /// popup exists, saying whether a click or key allowed it. Blink takes
    /// that allowance with the first popup, so one input opens at most one.
    /// Every other popup is closed and reported on its opener
    /// ([`TabEventKind::PopupRefused`]).
    async fn adopt_popups(&self) -> Result<()> {
        let mut discovery = self.discover_pages().await?;
        *self.attached.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
        let (settling, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let _ = self.settling.set(settling);
        let context = Arc::downgrade(&self.0);
        let context_id = self.context.clone();
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            let mut opens = Opens::new(&context_id);
            loop {
                let mut waiting = None;
                tokio::select! {
                    heard = discovery.events.recv() => match heard {
                        Ok(e) if opens.hear(&e) => {}
                        Ok(_) => continue,
                        // A missed popup is found by this scan.
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => return,
                    },
                    Some(e) = discovery.held.recv() => if !opens.hear(&e) {
                        continue;
                    },
                    asks = asked.recv() => match asks {
                        Some(asks) => waiting = Some(asks),
                        // The context is gone.
                        None => return,
                    },
                }
                let Some(shared) = context.upgrade() else {
                    return;
                };
                // Dropped before the next wait, so the context can go.
                let live = ChromiumContext(shared);
                // A failed scan is made up by the next; a popup that may
                // have come meanwhile, or failed to close, by another soon.
                let scanned = loop {
                    match live.adopt_new_popups(&mut discovery, &mut opens).await {
                        Ok(true) if opens.links.is_empty() => {
                            tokio::time::sleep(POPUP_RESCAN_AFTER).await;
                        }
                        Ok(true) => tokio::time::sleep(LINK_RESCAN_AFTER).await,
                        done => break done,
                    }
                };
                if let (Some(waiting), Ok(_)) = (waiting, scanned) {
                    let _ = waiting.send(());
                }
            }
        });
        Ok(())
    }

    /// One scan of [`ChromiumContext::adopt_popups`]. The discovery's
    /// `seen` holds the popups already adopted or closed, so a closing one
    /// stays gone. True when a popup may have come after the scan.
    async fn adopt_new_popups(
        &self,
        discovery: &mut PageDiscovery,
        opens: &mut Opens,
    ) -> Result<bool> {
        use tokio::sync::broadcast::error::TryRecvError;
        // A tab being opened waits for this before its first script.
        opens.leave_own(&self.own_pages());
        self.let_go(opens).await;
        let reply = self
            .cdp
            .call(
                None,
                "Target.getTargets",
                json!({"filter":[{"type":"page"}]}),
            )
            .await
            .map_err(engine)?;
        // The pipe sent each listed popup's events before this reply: take
        // the ones still queued, or a popup made during the scan would be
        // refused as not heard.
        let mut again = false;
        loop {
            match discovery.events.try_recv() {
                Ok(e) => again |= opens.hear(&e),
                Err(TryRecvError::Lagged(_)) => again = true,
                Err(_) => break,
            }
        }
        while let Ok(e) = discovery.held.try_recv() {
            again |= opens.hear(&e);
        }
        opens.leave_own(&self.own_pages());
        self.let_go(opens).await;
        self.note_live(opens).await;
        again |= opens.match_links(&self.own_pages());
        let seen = &mut discovery.seen;
        let mut popups = opens.undecided(&reply, &self.context, seen)?;
        // A close that timed out, or a failed open's own, may have run.
        for opener in opens.refused_gone(&reply) {
            self.report_refused(&opener).await;
        }
        // In the order they were made: a popup's opener that is a popup
        // itself is a tab before its own popup is decided.
        popups.sort_by_key(|target| opens.order(target));
        // One wait for all: many silent ones must not add up.
        let until = Instant::now() + POPUP_SETUP_WAIT;
        for target in popups {
            if self.tab_of_target(&target).await.is_some() {
                opens.refused.remove(&target);
                opens.settle(&target);
                seen.insert(target);
                continue;
            }
            let paused = opens.paused.remove(&target).map(|(session, _)| session);
            let allowed = opens.allowed(&target);
            if allowed.is_some() && paused.is_none() && opens.awaits_session(&target) {
                // Its held session is still on its way: the next scan.
                again = true;
                continue;
            }
            let registered = match allowed {
                // Without a wait: its opener, in use by the click that
                // opened it, must not be the tab that makes room.
                Some(opener) => match self.admit(Duration::ZERO).await {
                    Ok(admission) => {
                        if let Some(files) = self.files.get()
                            && let Some(link) = opens.linked.get(&target)
                        {
                            files.linked(&target, *link);
                        }
                        match self
                            .register_target(
                                target.clone(),
                                admission,
                                Some((opener.clone(), opens.held(&opener))),
                                opens.behind.contains(&target),
                                paused.clone().map(|session| (session, until)),
                            )
                            .await
                        {
                            Ok((id, tab)) => {
                                opens.live(&target, id, tab.session.clone(), held(&tab.log));
                                true
                            }
                            Err(_) => false,
                        }
                    }
                    Err(_) => false,
                },
                None => false,
            };
            // Not allowed, no room for it, or gone already: no page stays
            // unlisted. One whose close failed is tried again next scan.
            // A page held before its first script is let go first, or its
            // opener may wait for it.
            if !registered {
                opens.refuse(&target, &reply);
                (opens.unwanted).extend(paused.map(|session| (target.clone(), session)));
                self.let_go(opens).await;
            }
            let closed = registered || self.close_page(&target).await.is_ok();
            if closed {
                // A retry that registered it took the refusal back.
                if let Some(opener) = opens.refused.remove(&target)
                    && !registered
                {
                    self.report_refused(&opener).await;
                }
                opens.settle(&target);
                seen.insert(target);
            } else {
                again = true;
            }
        }
        opens.forget_old();
        self.let_go(opens).await;
        Ok(again)
    }

    fn own_pages(&self) -> std::sync::MutexGuard<'_, OwnPages> {
        self.own_pages.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tells `opens` of the tabs there are and were since the last call.
    async fn note_live(&self, opens: &mut Opens) {
        let attached = (self.attached.lock().unwrap_or_else(|e| e.into_inner()))
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        for (target, id, session, held) in attached {
            opens.live(&target, id, session, held);
        }
        for (id, slot) in self.tabs.lock().await.iter() {
            if let Slot::Live(t) = slot {
                opens.live(
                    &t.target,
                    TabId(id.clone()),
                    t.session.clone(),
                    held(&t.log),
                );
            }
        }
    }

    async fn report_refused(&self, opener: &TabId) {
        // Under the lock: nothing follows the opener's `Closed`.
        let registry = self.tabs.lock().await;
        if registry.contains_key(&opener.0) {
            self.emit(opener, TabEventKind::PopupRefused);
        }
    }

    /// Resumes the pages the browser holds before their first script that
    /// no tab is made of. None is waited for: it may answer only once its
    /// server does. Their sessions stay until the pages go: the end of one
    /// that set a location, here to none, would give the page the computer's.
    async fn let_go(&self, opens: &mut Opens) {
        for (target, session) in std::mem::take(&mut opens.unwanted) {
            let resume = "Runtime.runIfWaitingForDebugger";
            // A tab's own session says where it is, and may have by now.
            let tab = self.tab_of_target(&target).await.is_some();
            if !tab
                && self
                    .own_pages()
                    .made
                    .iter()
                    .all(|(made, _)| *made != target)
            {
                let (method, nowhere) = test_setup::location(&Place::default());
                (self.cdp).send_and_forget(Some(&session), method, nowhere);
            }
            (self.cdp).send_and_forget(Some(&session), resume, json!({}));
        }
    }

    /// Resolves once each popup there is now is a tab or refused. Fails for
    /// a context that adopts none, or when the browser does not list them.
    pub async fn settle_popups(&self) -> Result<()> {
        let unknown = || EngineError::Engine("the popups are not known".into());
        let (asks, settled) = tokio::sync::oneshot::channel();
        let settling = self.settling.get().ok_or_else(unknown)?;
        let _ = settling.send(asks);
        settled.await.map_err(|_| unknown())
    }

    /// The tabs there are now, without asking the browser.
    pub async fn tab_ids(&self) -> HashSet<TabId> {
        self.tabs.lock().await.keys().cloned().map(TabId).collect()
    }

    async fn register_target(
        &self,
        target_id: String,
        admission: Admission<'_>,
        opener: Option<(TabId, evidence::Held)>,
        behind: bool,
        paused: Option<Held>,
    ) -> Result<(TabId, Arc<Tab>)> {
        // A cancelled open must not leave a page behind either.
        let mut guard = TargetGuard {
            cdp: self.cdp.clone(),
            target: Some(target_id.clone()),
        };
        let id = TabId(format!(
            "{}t{}",
            self.tab_prefix,
            self.next_tab.fetch_add(1, Ordering::Relaxed)
        ));
        // Its events wait until it is announced.
        let (announced, gate) = tokio::sync::oneshot::channel();
        let log = Arc::default();
        if let Some((_, from)) = &opener {
            held(&log).opened_by(from);
        }
        let (tab, setup) = match self
            .attach(&id, &target_id, log, Some(gate), 1, paused)
            .await
        {
            Ok((tab, setup)) => (Arc::new(tab), setup),
            Err(e) => {
                // The client never gets an id for it, so nobody else could
                // close it: a failed open must not leave a tab behind.
                guard.target = None;
                self.close_target(&target_id).await;
                return Err(e);
            }
        };
        tab.touch();
        // Registered and announced before its first load, so a subscriber
        // can list, use or close it while a slow page loads.
        // Announced under the registry lock: no close can come first.
        let mut registry = self.tabs.lock().await;
        registry.insert(id.0.clone(), Slot::Live(tab.clone()));
        for tabs in self.traced_lock().values_mut() {
            tabs.push(held(&tab.log));
        }
        if let Some((opener, _)) = opener {
            self.openers_lock().insert(id.0.clone(), opener);
        }
        if behind {
            self.behind_lock().insert(id.0.clone());
        }
        self.lifecycle.emit(&id, TabLifecycleEvent::Opened);
        self.emit(&id, TabEventKind::Opened);
        // Inside the registry lock, so no admission counts the tab twice.
        drop(admission);
        drop(registry);
        guard.target = None;
        let _ = announced.send(());
        if let Some(setup) = setup {
            self.finish_setup(&tab, setup);
        }
        Ok((id, tab))
    }

    /// [`Context::drive`], or with `popups` [`Context::drive_popups`].
    ///
    /// While the main frame waits for another document, Chromium holds back
    /// input to the page until the server answers, and its reply with it:
    /// the tab's turn, and every input or hand back after, would wait as
    /// long. So input to the page is dropped then, a release is sent without
    /// waiting, and input already on its way stops waiting once the load
    /// starts.
    async fn drive_input(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        use DriveInput as D;
        if matches!(
            input,
            D::Back | D::Forward | D::Navigate(_) | D::Reload | D::Stop | D::Scale(_)
        ) {
            return self.send_input(tab, input, press, popups).await;
        }
        let live = self.tab(tab).await?;
        if self.pick_takes(&live, &picked_by(input, press)).await? {
            return Ok(Driven::Done);
        }
        // Without waiting, a hover answers the plain arrow.
        let unanswered = || match input {
            D::Move { pressed: false, .. } => Driven::Text("default".into()),
            D::Copy { .. } => Driven::Text(String::new()),
            _ => Driven::Done,
        };
        // A release, unlike other input, must reach the page: its button or
        // composition would stay down there. Text that commits a composition
        // is dropped, so the composition is cancelled.
        let composing = live.composing.load(Ordering::Relaxed);
        let cancel = || (COMPOSE, cancel_composition());
        let release = match input {
            D::Up { at: [x, y], count } => Some((
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased", "x": x, "y": y,
                    "button": "left", "buttons": 0, "clickCount": count,
                    "modifiers": keys_of(press),
                }),
            )),
            // Cancelling with none open would move the caret.
            D::Compose { text, .. } if composing && text.is_empty() => Some(cancel()),
            D::Text(_) if composing => Some(cancel()),
            _ => None,
        };
        if !live.revision.opening() {
            if matches!(input, D::Copy { .. }) {
                // Chromium holds back no copy, and a cut that deleted the
                // selection must say its text. The key that deletes stops
                // waiting by itself.
                return self.send_input(tab, input, press, popups).await;
            }
            let opened = live.revision.opened();
            tokio::select! {
                driven = self.send_input(tab, input, press, popups) => return driven,
                () = opened => {}
            }
        }
        if let Some((method, params)) = release {
            // Behind any input before it, which Chromium delivers in order.
            // Sent again if the one on its way had gone out: a second
            // release of a button that is up does nothing. A page that asks
            // before leaving gets it once that is answered.
            let _busy = live.turn_on_any_page().await?;
            self.after_dialog(&live, method, params);
            match input {
                D::Up { .. } => live.pressed.store(false, Ordering::Relaxed),
                _ => live.composing.store(false, Ordering::Relaxed),
            }
        }
        Ok(unanswered())
    }

    /// [`Context::paste`], with the tab's turn held.
    async fn paste_in(&self, tab: &Tab, r: Option<&str>, text: &str) -> Result<()> {
        let revision = tab.revision.get();
        // The document that has the focus as it hears of the paste.
        let mut shown = None;
        let (element, focus) = match r {
            Some(r) => {
                let element = self.input_element(tab, r).await?;
                self.focus_for_input(tab, r, &element).await?;
                let focus = match element.frame {
                    // Text for a frame of the page is for what it shows.
                    None => self.text_focus_now(tab).await,
                    Some(_) => Focus {
                        document: self.focus_beside(tab, r, &element).await,
                        foreign: false,
                    },
                };
                (element, focus)
            }
            // Any node of the page: the focus says where.
            None => {
                self.hear_stops(tab, &tab.session).await?;
                (Element::from(0), self.text_focus_now(tab).await)
            }
        };
        tab.mark_input();
        if element.frame.is_none() {
            shown = focus.document.as_ref().ok().map(|f| f.document.clone());
        }
        let answer = match focus.foreign {
            true => "insert".to_owned(),
            false => {
                let focus = focus.document?;
                self.send_paste(tab, revision, &element, &focus, text)
                    .await?
            }
        };
        if answer.is_empty() {
            return Err(EngineError::Engine("could not send the paste event".into()));
        }
        // A paste the page handled itself inserts nothing more, as in a
        // browser; neither does one with nothing in it, or without a field.
        let insert = answer == "insert" && !text.is_empty();
        let focus = match insert {
            true => self.text_focus_now(tab).await.document.ok(),
            false => None,
        };
        let takes = insert && focus.as_ref().is_none_or(|focus| focus.takes_text);
        let elsewhere = matches!((&shown, &focus), (Some(was), Some(now)) if *was != now.document);
        // A handler that replaced the document gets no text: it would land
        // in a page the caller never saw. The same for a frame's document, and
        // for a field in another frame, where no browser pastes.
        if answer == "elsewhere"
            || (takes && elsewhere)
            || self.moved(tab, revision, &element).await?
        {
            return Err(match r {
                Some(r) => EngineError::StaleRef(r.to_owned()),
                None => EngineError::Engine("the page changed during the paste".into()),
            });
        }
        if takes {
            self.insert_text(tab, r, &element, text).await?;
        }
        if insert {
            // Inserted text commits a composition, and so did leaving its
            // field; a cancelled paste leaves it open.
            tab.composing.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn send_input(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        if let DriveInput::Paste(text) = input {
            let tab = self.tab(tab).await?;
            let _busy = tab.turn_on_any_page().await?;
            if tab.is_returning() {
                return Err(loads_again());
            }
            let pasted = self.paste_in(&tab, None, text).await;
            return pasted.map(|()| Driven::Done);
        }
        if let DriveInput::Scale(scale) = input {
            let tab = self.tab(tab).await?;
            let mut sizing = tab.sizing.lock().await;
            let view = *tab.view_size.lock().unwrap_or_else(|e| e.into_inner());
            if sizing.explicit.is_some() {
                sizing.automatic = (*scale != 1.0).then_some(Scaled {
                    scale: *scale,
                    css: view.unwrap_or(sizing.initial_css),
                });
                return Ok(Driven::Done);
            }
            let scaled = match scale {
                1.0 => None,
                _ => Some(Scaled {
                    scale: *scale,
                    css: {
                        let [width, height, ..] = self.viewport_sample(&tab).await?;
                        [width, height]
                    },
                }),
            };
            let set = self.set_density(&tab, scaled, true).await;
            if density_taken(&set) {
                sizing.automatic = scaled;
            }
            set?;
            if let (None, Some(css)) = (scaled, view) {
                // A dialog may be open: the density still ends after it.
                let _ = self.viewport_becomes(&tab, css).await;
            }
            return Ok(Driven::Done);
        }
        let tab = self.tab(tab).await?;
        let busy = tab.turn_on_any_page().await?;
        // The rest means the page the person saw. It does not wait for that
        // one: their input to other tabs would wait too.
        let any_page = match input {
            DriveInput::Navigate(_) | DriveInput::Stop => true,
            DriveInput::Move { .. } | DriveInput::Up { .. } => true,
            DriveInput::Compose { text, .. } => text.is_empty(),
            _ => false,
        };
        if !any_page && tab.is_returning() {
            return Err(loads_again());
        }
        // One that started since `drive_input` asked.
        if self.pick_takes_now(&tab, &picked_by(input, press)).await? {
            return Ok(Driven::Done);
        }
        let loads = match input {
            DriveInput::Click { .. }
            | DriveInput::Down { .. }
            | DriveInput::Text(_)
            | DriveInput::Key(_) => true,
            // An empty one cancels, which must get through like a release.
            DriveInput::Compose { text, .. } => !text.is_empty(),
            // A choice in a popup waits in `pick`.
            _ => false,
        };
        if loads {
            self.hear_stops(&tab, &tab.session).await?;
        }
        tab.mark_input();
        if matches!(input, DriveInput::Down { .. }) {
            tab.pressed.store(true, Ordering::Relaxed);
            // Ends the stream's idle wait.
            tab.restyled.notify_one();
        }
        let _aimed = match input {
            DriveInput::Click { .. }
            | DriveInput::RightClick { .. }
            | DriveInput::Wheel(..)
            | DriveInput::Down { .. } => self.aim(&tab).await,
            // A hand back sends these to let go of the button. A screenshot
            // that takes long must not keep the tab from the agent.
            DriveInput::Move { .. } | DriveInput::Up { .. } => {
                let aimed = tokio::time::timeout(RELEASE_WAIT, self.aim(&tab));
                aimed.await.ok().flatten()
            }
            _ => None,
        };
        let mouse = "Input.dispatchMouseEvent";
        let modifiers = keys_of(press);
        match input {
            DriveInput::Click {
                at: [x, y], count, ..
            } => {
                let name = if press.middle { "middle" } else { "left" };
                let button = |kind| {
                    json!({
                        "type": kind, "x": x, "y": y,
                        "button": name, "clickCount": count, "modifiers": modifiers,
                    })
                };
                self.call(&tab, mouse, json!({ "type": "mouseMoved", "x": x, "y": y }))
                    .await?;
                // The middle button opens no menu.
                let popups = popups && !press.middle;
                let armed = self.arm(&tab, popups, true, Some([*x, *y])).await;
                let clicked = async {
                    // A press is always followed by a release, so a dropped
                    // click never leaves the button down in the page.
                    let release = Undo::new(&self.cdp, &tab, mouse, button("mouseReleased"));
                    self.call(&tab, mouse, button("mousePressed")).await?;
                    release.disarm();
                    self.call(&tab, mouse, button("mouseReleased")).await?;
                    // A click commits a composition, as in a browser.
                    tab.composing.store(false, Ordering::Relaxed);
                    Ok(())
                };
                let clicked = clicked.await;
                return self.taken(&tab, armed, clicked).await;
            }
            DriveInput::RightClick { at: [x, y] } => {
                self.call(&tab, mouse, json!({ "type": "mouseMoved", "x": x, "y": y }))
                    .await?;
                let button = |kind, buttons| {
                    json!({
                        "type": kind, "x": x, "y": y,
                        "button": "right", "buttons": buttons, "clickCount": 1,
                    })
                };
                let released = button("mouseReleased", 0);
                let undo = Undo::new(&self.cdp, &tab, mouse, released.clone());
                let pressed = self.call(&tab, mouse, button("mousePressed", 2)).await;
                if matches!(pressed, Ok(_) | Err(EngineError::DialogOpened(_))) {
                    tab.composing.store(false, Ordering::Relaxed);
                }
                // A dialog opened by the press defers its release via Undo.
                // If a dialog was already open, there was no press to undo.
                if let Err(error @ EngineError::DialogOpen(_)) = pressed {
                    undo.disarm();
                    return Err(error);
                }
                pressed?;
                undo.disarm();
                self.release_input(&tab, mouse, released).await?;
            }
            DriveInput::Wheel([x, y], [dx, dy]) => {
                let wheel =
                    json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy });
                self.call(&tab, mouse, wheel).await?;
                self.wheel_lands(&tab).await;
            }
            DriveInput::Down { at: [x, y], count } => {
                // Over the point first, so :hover and enter events precede
                // the press as a pointer's travel does.
                self.call(&tab, mouse, json!({ "type": "mouseMoved", "x": x, "y": y }))
                    .await?;
                let armed = self.arm(&tab, popups, true, Some([*x, *y])).await;
                let press = json!({
                    "type": "mousePressed", "x": x, "y": y,
                    "button": "left", "buttons": 1, "clickCount": count,
                    "modifiers": modifiers,
                });
                let pressed = self.call(&tab, mouse, press).await.map(drop);
                if pressed.is_ok() {
                    tab.composing.store(false, Ordering::Relaxed);
                }
                return self.taken(&tab, armed, pressed).await;
            }
            DriveInput::Move {
                at: [x, y],
                pressed,
            } => {
                let (button, buttons) = if *pressed { ("left", 1) } else { ("none", 0) };
                let moved = json!({
                    "type": "mouseMoved", "x": x, "y": y,
                    "button": button, "buttons": buttons,
                });
                self.call(&tab, mouse, moved).await?;
                if !pressed {
                    return self.cursor_at(&tab, [*x, *y]).await.map(Driven::Text);
                }
            }
            DriveInput::Up { at: [x, y], count } => {
                let release = json!({
                    "type": "mouseReleased", "x": x, "y": y,
                    "button": "left", "buttons": 0, "clickCount": count,
                    "modifiers": modifiers,
                });
                // A color input opens its picker on the click; the menu a
                // press answered stays open.
                let armed = self.arm(&tab, popups, false, Some([*x, *y])).await;
                // Under a dialog the release is sent once it closes, never
                // dropped: the button would stay down in the page.
                let released = self.release_input(&tab, mouse, release).await;
                // Nor does a page that crashed hold it.
                if matches!(
                    released,
                    Ok(()) | Err(EngineError::DialogOpened(_) | EngineError::PageCrashed)
                ) {
                    tab.pressed.store(false, Ordering::Relaxed);
                    tab.restyled.notify_one();
                }
                return self.taken(&tab, armed, released).await;
            }
            DriveInput::Text(text) => {
                // Only inserted text commits a composition.
                if press.key
                    && !tab.composing.load(Ordering::Relaxed)
                    && let Ok(typed) = text.parse()
                {
                    let events = keys::typing(typed, press.shift);
                    self.press_events(&tab, events, busy, true, None).await?;
                    return Ok(Driven::Done);
                }
                if !self.type_temporal(&tab, text).await? {
                    if !self.focus_takes_text(&tab).await {
                        // Leaving its field ended the composition.
                        tab.composing.store(false, Ordering::Relaxed);
                        // One character can still be a key for the page. No
                        // space: it would press the button.
                        if let Ok(typed) = text.parse::<char>()
                            && !typed.is_control()
                            && !typed.is_whitespace()
                        {
                            let events = keys::typing(typed, press.shift);
                            self.press_events(&tab, events, busy, true, None).await?;
                        }
                        return Ok(Driven::Done);
                    }
                    let insert = json!({ "text": text });
                    match self.call_sent(&tab, "Input.insertText", insert).await {
                        // Chromium has it, and commits once the dialog closes.
                        Err(EngineError::DialogOpened(dialog)) => {
                            tab.composing.store(false, Ordering::Relaxed);
                            return Err(EngineError::DialogOpened(dialog));
                        }
                        inserted => inserted.map(drop)?,
                    }
                }
                tab.composing.store(false, Ordering::Relaxed);
            }
            DriveInput::Key(chord) => {
                let code = chord.key.code.as_str();
                let opens = popup::MENU_KEYS.contains(&code) || popup::CLICK_KEYS.contains(&code);
                let armed = self.arm(&tab, popups && opens, false, None).await;
                let pressed = self.press_keys(&tab, chord, busy, true, None).await;
                return self.taken(&tab, armed, pressed).await;
            }
            DriveInput::Choose { popup, index } => {
                return self.pick(&tab, "select", *popup, json!(index)).await;
            }
            DriveInput::Color { popup, value } => {
                return self.pick(&tab, "color", *popup, json!(value)).await;
            }
            DriveInput::Compose { text, selection } => {
                // Cancelling with none open would move the caret.
                if text.is_empty() && !tab.composing.load(Ordering::Relaxed) {
                    return Ok(Driven::Done);
                }
                if !self.focus_takes_text(&tab).await {
                    // Leaving its field ended the one before.
                    tab.composing.store(false, Ordering::Relaxed);
                    return Ok(Driven::Done);
                }
                // The input method's segment, in UTF-16 units; else the
                // caret at the composition's end.
                let end = text.encode_utf16().count();
                let [start, end] = selection.unwrap_or([end, end]);
                let compose = match text.is_empty() {
                    true => cancel_composition(),
                    false => json!({ "text": text, "selectionStart": start, "selectionEnd": end }),
                };
                // Once it is on its way, a hand back must cancel it, also when
                // nobody waits for the answer.
                let before = tab.composing.load(Ordering::Relaxed);
                tab.composing
                    .store(before || !text.is_empty(), Ordering::Relaxed);
                match self.call_sent(&tab, COMPOSE, compose.clone()).await {
                    // A cancel is teardown (a hand back): under a dialog it
                    // is sent once the dialog closes, never dropped.
                    Err(EngineError::DialogOpen(_)) if text.is_empty() => {
                        self.after_dialog(&tab, COMPOSE, compose);
                    }
                    // The page's dialog opened first or during it. Chromium has
                    // it and applies it, at the latest once the dialog closes.
                    Err(EngineError::DialogOpened(dialog)) => {
                        tab.composing.store(!text.is_empty(), Ordering::Relaxed);
                        return Err(EngineError::DialogOpened(dialog));
                    }
                    // It can still be applied: a hand back cancels it.
                    Err(late @ EngineError::Timeout(_)) => return Err(late),
                    Err(error) => {
                        // Nor does a page that crashed hold it.
                        let open = before && !matches!(error, EngineError::PageCrashed);
                        tab.composing.store(open, Ordering::Relaxed);
                        return Err(error);
                    }
                    Ok(_) => {}
                }
                tab.composing.store(!text.is_empty(), Ordering::Relaxed);
            }
            DriveInput::Back | DriveInput::Forward => {
                let offset = match input {
                    DriveInput::Back => -1,
                    _ => 1,
                };
                let step = self.step_history(&tab, offset);
                self.leave_freed(&tab, step).await?;
            }
            DriveInput::Navigate(url) => {
                self.leave_freed(&tab, self.start_load(&tab, url)).await?;
            }
            DriveInput::Reload => {
                let reload = self.leave_page(&tab, "Page.reload", json!({}));
                self.leave_freed(&tab, async { reload.await.map(drop) })
                    .await?;
            }
            DriveInput::Stop => self.stop_tab(Some(&tab), &tab.loading).await?,
            DriveInput::Paste(_) | DriveInput::Scale(_) => unreachable!("sent above"),
            DriveInput::Copy { cut } => {
                let context = self.isolated_world(&tab).await?;
                let reply = self
                    .call(
                        &tab,
                        "Runtime.evaluate",
                        json!({
                            "expression": format!("({COPY_SELECTION})({cut})"),
                            "contextId": context,
                            "returnByValue": true,
                        }),
                    )
                    .await;
                if reply.is_err() {
                    self.forget_world(&tab).await;
                }
                let reply = reply?;
                let value = |i: usize| reply.pointer(&format!("/result/value/{i}")).cloned();
                let (Some(Value::String(text)), Some(Value::Bool(editable))) = (value(0), value(1))
                else {
                    return Err(EngineError::Engine(
                        "the selection could not be read".into(),
                    ));
                };
                if *cut && editable && !text.is_empty() {
                    let delete = "Backspace".parse().expect("a named key");
                    match self.press_keys(&tab, &delete, busy, true, None).await {
                        // The selection is gone: its text must still reach
                        // the clipboard. The dialog shows on the next input.
                        Ok(()) | Err(EngineError::DialogOpened(_)) => {}
                        Err(error) => return Err(error),
                    }
                }
                return Ok(Driven::Text(text));
            }
        }
        Ok(Driven::Done)
    }

    /// PNG of `area`. Only a frame for the person watching has their `notes`.
    /// The screenshot, and the frame of the element it maps onto.
    async fn capture(
        &self,
        tab: &TabId,
        area: &Area,
        notes: bool,
    ) -> Result<(Screenshot, Option<Frame>)> {
        use clast_browser_engine::CaptureGeometry;

        let tab = self.tab(tab).await?;
        let mut params = json!({ "format": "png" });
        // Measuring and capturing as one step: another client's navigation
        // in between would move the box.
        let _busy = match area {
            Area::Viewport => None,
            _ => Some(tab.turn().await?),
        };
        // A clipped screenshot temporarily changes the compositor's origin,
        // and one of an element what parts of the page show. Never sample the
        // viewport during that or a live drag.
        let mut capturing = match area {
            Area::Viewport => {
                let guard = tab.with_page(&tab.capture).await?;
                if tab.pressed.load(Ordering::Relaxed) || lock_button(&tab).down {
                    return Err(EngineError::CannotCapture("pointer button held".into()));
                }
                let left = tokio::time::timeout(VIEW_WAIT, tab.leave_clips(&self.cdp));
                let left = async { Ok(left.await.is_ok()) };
                self.unless_dialog(&tab, left).await?;
                Some(Capturing::from(guard))
            }
            Area::Element(_) => {
                let mut capturing = Capturing::from(tab.capture.clone().lock_owned().await);
                capturing.clipping = Some(Clipping::new(&self.0, &tab.0));
                Some(capturing)
            }
            _ => None,
        };
        let revision = tab.revision.get();
        // A clip is in document CSS pixels; captureBeyondViewport renders
        // what lies outside the viewport instead of leaving it blank.
        let clip = match area {
            Area::Viewport => None,
            Area::FullPage => {
                let metrics = self.call(&tab, "Page.getLayoutMetrics", json!({})).await?;
                let size = |key| {
                    metrics
                        .pointer(&format!("/cssContentSize/{key}"))
                        .and_then(Value::as_f64)
                        .ok_or_else(|| {
                            EngineError::Engine("layout metrics without a content size".into())
                        })
                };
                Some([0.0, 0.0, size("width")?, size("height")?])
            }
            Area::Element(r) => {
                let (found, undo) = self.revealed_box(&tab, r).await?;
                if let Some(capturing) = &mut capturing {
                    capturing.put_back = undo;
                }
                Some(found)
            }
            Area::Recording(r) => {
                let shot = self.recording_frame(&tab, r, revision).await?;
                return Ok((shot, None));
            }
        };
        // An element is captured at CSS scale, so its pixels line up with
        // the points `pointer` takes; the page and viewport at device scale.
        let observed = match area {
            Area::Element(r) => Some(self.observe(&tab, r).await?),
            _ => None,
        };
        let mut geometry = None;
        let scale = observed.as_ref().map_or(1.0, |o| 1.0 / o.dpr.max(0.1));
        let mut cut = [0.0, 0.0];
        if let Some([x, y, width, height]) = clip {
            if let Some(o) = observed.as_ref().filter(|o| !o.transformed) {
                // Measured a moment apart: a resize in between would give
                // an image of one size with the mapping of another.
                let [w, h] = o.size();
                if (w - width).abs() > 0.5 || (h - height).abs() > 0.5 {
                    return Err(EngineError::Engine(
                        "the element changed during the screenshot; retry".into(),
                    ));
                }
            }
            let (width, height) = (width.min(MAX_CAPTURE), height.min(MAX_CAPTURE));
            cut = [width, height];
            params["clip"] =
                json!({ "x": x, "y": y, "width": width, "height": height, "scale": scale });
            params["captureBeyondViewport"] = json!(true);
        }
        let left = || tab.revision.get() != revision;
        // Chromium changes the page's view for a clip and then puts back what
        // it found: a size set meanwhile, or the view of another capture. So
        // the lock stays until it answers, also when the caller has gone.
        let capturing = match capturing {
            Some(capturing) => capturing,
            None => {
                let mut capturing = Capturing::from(tab.capture.clone().lock_owned().await);
                capturing.clipping = Some(Clipping::new(&self.0, &tab.0));
                capturing
            }
        };
        let gone = || match area {
            Area::Element(r) => EngineError::StaleRef(r.clone()),
            _ => EngineError::Engine("page navigated during screenshot; retry".into()),
        };
        let settle = async {
            // The element the person's pointer is on keeps its color for an
            // agent and in a note's picture.
            let highlight = match notes {
                true => None,
                false => self.hide_highlight(&tab).await?,
            };
            Ok((self.settle_notes(&tab, notes).await?, highlight))
        };
        let (settled, highlight) = match unless_left(left, settle).await {
            _ if left() => return Err(gone()),
            None => return Err(gone()),
            Some(Err(EngineError::Engine(_))) if self.found_crashed(&tab).await => {
                return Err(EngineError::PageCrashed);
            }
            Some(settled) => settled?,
        };
        let (engine, captured) = (self.0.clone(), Arc::clone(&tab.0));
        let (done, shot) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut capturing: Capturing = capturing;
            let left = || captured.revision.get() != revision;
            let method = "Page.captureScreenshot";
            captured.captured.store(true, Ordering::Relaxed);
            let cdp = Arc::clone(&engine.cdp);
            let sent = cdp.call_within(Some(&captured.session), method, params, CLIP_ANSWER);
            let mut sent = std::pin::pin!(sent);
            let within = cdp.timeout();
            let answer = async {
                match tokio::time::timeout(within, &mut sent).await {
                    Ok(shot) => shot.map_err(self::engine),
                    Err(_) => Err(EngineError::Timeout(format!(
                        "{method}: no reply within {within:?}"
                    ))),
                }
            };
            let shot = unless_left(left, engine.unless_dialog(&captured, answer)).await;
            // Chromium goes on with it once the dialog is gone, and only then
            // puts the view back.
            let cut = matches!(shot, Some(Err(EngineError::DialogOpened(_))));
            let clipping = capturing.clipping.take_if(|_| cut);
            // Not before the picture is taken, also when the caller has gone.
            let _ = done.send((shot, capturing, highlight));
            // The workspace can end before the dialog does.
            drop(engine);
            if clipping.is_some() {
                let mut shown = captured.revision.dialog();
                tokio::select! {
                    _ = unless_left(left, sent) => {}
                    () = async {
                        let _ = shown.wait_for(Option::is_none).await;
                        tokio::time::sleep(within).await;
                    } => {}
                }
            }
        });
        let (shot, _capturing, highlight) = shot
            .await
            .map_err(|error| EngineError::Engine(error.to_string()))?;
        drop((settled, highlight));
        if left() {
            return Err(gone());
        }
        let shot = match shot.expect("the page is still the one captured") {
            // A capture can fail just before Chromium reports the crash that
            // ended it.
            Err(EngineError::Engine(_)) if self.found_crashed(&tab).await => {
                return Err(EngineError::PageCrashed);
            }
            shot => shot?,
        };
        let png = base64::engine::general_purpose::STANDARD
            .decode(str_field(&shot, "data")?)
            .map_err(|e| EngineError::Engine(format!("screenshot data: {e}")))?;
        let mut frame = None;
        let element = match (area, observed) {
            // A turned or scaled element's image is the box around it, not
            // its frame: no mapping to hand out.
            (Area::Element(r), Some(before)) if !before.transformed => {
                let observation = before.observation(&tab, r);
                // A frame that changed during the capture would hand out an
                // observation the image does not show.
                // And one that moved would leave the clip on its old place:
                // the image would be shifted off the frame the observation
                // names. The observation itself ignores position.
                let [x0, y0, w0, h0] = clip.expect("an element has a clip");
                let [x1, y1, w1, h1] = self.element_box(&tab, r).await?;
                let moved = [(x0, x1), (y0, y1), (w0, w1), (h0, h1)]
                    .iter()
                    .any(|(a, b)| (a - b).abs() > 0.5);
                // A transform that keeps the box (a flip, a 180° turn) is
                // not in the observation: check it on its own.
                let after = self.observe(&tab, r).await?;
                if moved || after.transformed || after.observation(&tab, r) != observation {
                    return Err(EngineError::Engine(
                        "the element changed during the screenshot; retry".into(),
                    ));
                }
                // One image pixel per CSS pixel, as requested; the image's
                // size is the box's rounded to whole pixels. A box cut at
                // MAX_CAPTURE keeps its content box inside the image.
                let [x, y, width, height] = before.content;
                let [cut_w, cut_h] = cut;
                if before.viewport == after.viewport
                    && before.dpr == after.dpr
                    && before.zoom == 1.0
                    && after.zoom == 1.0
                {
                    geometry = Some(CaptureGeometry {
                        viewport: before.viewport,
                        crop: [x0, y0, cut_w, cut_h],
                        scale: before.dpr / before.dpr.max(0.1),
                    });
                }
                frame = Some(before.frame);
                Some(ElementShot {
                    pointer: None,
                    scale: 1.0,
                    content: [
                        x.min(cut_w),
                        y.min(cut_h),
                        width.min((cut_w - x).max(0.0)),
                        height.min((cut_h - y).max(0.0)),
                    ],
                    observation,
                })
            }
            _ => None,
        };
        let shot = Screenshot {
            png,
            revision,
            element,
            geometry,
        };
        Ok((shot, frame))
    }
}

impl Context for ChromiumContext {
    fn set_app_requests(&self, apps: Arc<dyn clast_browser_engine::AppRequests>) {
        self.files.get_or_init(|| {
            file_activity::Files::start(
                self.cdp.clone(),
                self.context.clone(),
                self.profile.clone(),
                self.saves.clone(),
                apps,
            )
        });
    }

    fn downloads_pending(&self) -> bool {
        self.files
            .get()
            .is_some_and(file_activity::Files::downloading)
    }

    async fn freeze_idle(&self, idle: Duration) -> Result<Vec<TabId>> {
        let mut idle_tabs: Vec<String> = self
            .tabs
            .lock()
            .await
            .iter()
            .filter_map(|(id, slot)| match slot {
                Slot::Live(t) if unused(t, idle) => Some(id.clone()),
                _ => None,
            })
            .collect();
        idle_tabs.sort_by_key(|id| tab_number(id));
        let mut frozen = Vec::new();
        for id in idle_tabs {
            // One reference at a time: a tab this pass holds cannot be
            // unloaded for the loaded-tab cap meanwhile.
            let tab = TabId(id);
            let live = |s: &Slot| match s {
                Slot::Live(t) => Some(t.clone()),
                Slot::Unloaded(_) => None,
            };
            let Ok(Some(live)) = self.slot(&tab, live).await else {
                continue;
            };
            // A tab that closed meanwhile fails its freeze; the rest go on.
            if self.freeze(&live, idle).await.unwrap_or(false) {
                frozen.push(tab);
            }
        }
        Ok(frozen)
    }

    async fn wake(&self, tab: &TabId) -> Result<()> {
        self.live_tab(tab).await.map(drop)
    }

    async fn unload_idle(&self, idle: Duration) -> Result<Vec<TabId>> {
        let mut idle_tabs: Vec<(String, String)> = self
            .tabs
            .lock()
            .await
            .iter()
            .filter_map(|(id, slot)| match slot {
                Slot::Live(t) if unused(t, idle) && !t.touched() => {
                    Some((id.clone(), t.target.clone()))
                }
                _ => None,
            })
            .collect();
        idle_tabs.sort_by_key(|(id, _)| tab_number(id));
        let mut unloaded = Vec::new();
        for (id, target) in idle_tabs {
            if self.unload(&id, &target, idle, true, None).await == Some(true) {
                unloaded.push(TabId(id));
            }
        }
        Ok(unloaded)
    }

    fn set_max_loaded_tabs(&self, max: Option<usize>) -> Result<()> {
        self.budget.lock().unwrap_or_else(|e| e.into_inner()).max = max;
        Ok(())
    }

    async fn usage(&self) -> Result<Usage> {
        let registry = self.tabs.lock().await;
        let loaded_tabs = registry.values().filter(|s| s.holds_page()).count();
        let max_loaded_tabs = self.budget.lock().unwrap_or_else(|e| e.into_inner()).max;
        Ok(Usage {
            loaded_tabs,
            unloaded_tabs: registry.len() - loaded_tabs,
            max_loaded_tabs,
        })
    }

    async fn tab_stats(&self) -> Result<Vec<(TabId, TabStats)>> {
        // Session ids only: a held `Arc<Tab>` would keep the budget from
        // unloading that tab while the reads run (`unused_but`).
        let mut tabs: Vec<(String, Option<String>)> = (self.tabs.lock().await.iter())
            .map(|(id, slot)| match slot {
                Slot::Live(t) => (id.clone(), Some(t.session.clone())),
                Slot::Unloaded(_) => (id.clone(), None),
            })
            .collect();
        tabs.sort_by_key(|(id, _)| tab_number(id));
        // All at once, each with a short deadline: a renderer busy in a
        // script answers nothing until it is done (council on #63).
        let reads: Vec<_> = (tabs.iter())
            .map(|(_, session)| {
                let (cdp, session) = (self.cdp.clone(), session.clone()?);
                Some(tokio::spawn(async move {
                    // Not an `InUse`: reading the heap is no use of the tab.
                    let read = cdp.call(Some(&session), "Runtime.getHeapUsage", json!({}));
                    tokio::time::timeout(HEAP_READ_TIMEOUT, read)
                        .await
                        .ok()?
                        .ok()
                }))
            })
            .collect();
        let mut stats = Vec::with_capacity(tabs.len());
        for ((id, session), read) in tabs.into_iter().zip(reads) {
            let heap = match read {
                Some(read) => read.await.ok().flatten(),
                None => None,
            };
            let size = |key| {
                heap.as_ref()
                    .and_then(|h| h.get(key))
                    .and_then(Value::as_u64)
            };
            stats.push((
                TabId(id),
                TabStats {
                    loaded: session.is_some(),
                    js_heap_used_bytes: size("usedSize"),
                    js_heap_total_bytes: size("totalSize"),
                },
            ));
        }
        Ok(stats)
    }

    async fn carry(&self) -> Result<Carried> {
        let listed = self.list_tabs().await?;
        let registry = self.tabs.lock().await;
        let mut tabs = Vec::with_capacity(listed.len());
        let mut session_storage = Vec::new();
        let mut viewports = Vec::new();
        let mut media = Vec::new();
        let mut devices = Vec::new();
        let mut networks = Vec::new();
        let mut setups = Vec::new();
        let mut request_rules = Vec::new();
        let mut passwords = Vec::new();
        for (id, info) in listed {
            let (next_ref, viewport, overrides, device, network, setup, rules, log) =
                match registry.get(&id.0) {
                    Some(Slot::Unloaded(p)) => {
                        if let Some((origin, items)) = &p.session_storage {
                            session_storage.push((id.clone(), origin.clone(), items.clone()));
                        }
                        let setup = lock_setup(&p.setup).setup.clone();
                        (
                            p.refs.next,
                            p.viewport,
                            p.media,
                            p.device,
                            p.network,
                            setup,
                            lock_rules(&p.rules).clone(),
                            &p.log,
                        )
                    }
                    Some(Slot::Live(t)) => {
                        let next_ref = t.refs.lock().await.next;
                        let viewport = t.sizing.lock().await.explicit;
                        let overrides = *t.media.lock().unwrap_or_else(|e| e.into_inner());
                        let device = *t.device.lock().unwrap_or_else(|e| e.into_inner());
                        let setup = t.revision.setup().setup.clone();
                        let rules = t.revision.rules().clone();
                        let network = t.revision.network();
                        (
                            next_ref, viewport, overrides, device, network, setup, rules, &t.log,
                        )
                    }
                    None => continue,
                };
            if let Some(viewport) = viewport {
                viewports.push((id.clone(), viewport));
            }
            if !overrides.is_empty() {
                media.push((id.clone(), overrides));
            }
            if !device.is_empty() {
                devices.push((id.clone(), device));
            }
            if !network.is_online() {
                networks.push((id.clone(), network));
            }
            // Also when nothing waits: ids count on.
            setups.push((id.clone(), setup));
            // Also when it has none now: ids count on.
            request_rules.push((id.clone(), rules));
            passwords.push((id.clone(), held_passwords(log)));
            tabs.push((id, info, next_ref));
        }
        drop(registry);
        let mut site_data = site_data::save(&self.cdp, &self.context).await?;
        site_data.session_storage = session_storage;
        Ok(Carried {
            tabs,
            viewports,
            media,
            certificate_hosts: self.certificates.hosts(),
            location_permissions: self.location_permissions.lock().await.clone(),
            devices,
            networks,
            setup: setups,
            request_rules,
            passwords,
            next_tab: self.next_tab.load(Ordering::Relaxed),
            site_data,
        })
    }

    async fn copy_cookies(&self, cookies: &[Cookie]) -> Result<CookieCopy> {
        site_data::copy(&self.cdp, &self.context, cookies).await
    }

    async fn delete_cookies(&self, keys: &[CookieKey]) -> Result<()> {
        site_data::delete(&self.cdp, &self.context, keys).await
    }

    async fn save_sign_in(&self, origins: &[String]) -> Result<SignInState> {
        sign_in_state::save(self, origins).await
    }

    async fn restore_sign_in(
        &self,
        state: &SignInState,
    ) -> Result<std::result::Result<(), String>> {
        sign_in_state::restore(self, state).await
    }

    async fn adopt_unloaded(&self, carried: Carried) -> Result<()> {
        // Before any tab can load: its page finds its logins in place.
        site_data::restore(&self.cdp, &self.context, &carried.site_data).await?;
        self.certificates.restore(carried.certificate_hosts);
        for permission in &carried.location_permissions {
            test_setup::permit(&self.cdp, &self.context, permission).await?;
        }
        *self.location_permissions.lock().await = carried.location_permissions;
        let mut session_storage: HashMap<TabId, SessionStorage> =
            (carried.site_data.session_storage)
                .into_iter()
                .map(|(tab, origin, items)| (tab, (origin, items)))
                .collect();
        let mut registry = self.tabs.lock().await;
        let mut viewports: HashMap<_, _> = carried.viewports.into_iter().collect();
        let mut media: HashMap<_, _> = carried.media.into_iter().collect();
        let mut devices: HashMap<_, _> = carried.devices.into_iter().collect();
        let mut networks: HashMap<_, _> = carried.networks.into_iter().collect();
        let mut setups: HashMap<_, _> = carried.setup.into_iter().collect();
        let mut rules: HashMap<_, _> = carried.request_rules.into_iter().collect();
        let mut passwords: HashMap<_, _> = carried.passwords.into_iter().collect();
        // Ids are never reused, closed tabs' included.
        self.next_tab.fetch_max(carried.next_tab, Ordering::Relaxed);
        for (id, info, next_ref) in carried.tabs {
            let viewport = viewports.remove(&id);
            let media = media.remove(&id).unwrap_or_default();
            let device = devices.remove(&id).unwrap_or_default();
            let network = networks.remove(&id).unwrap_or_default();
            let setup = test_setup::Active::new(setups.remove(&id).unwrap_or_default());
            let rules = rules.remove(&id).unwrap_or_default();
            let session_storage = session_storage.remove(&id);
            let mut log = evidence::Log::default();
            log.passwords.own = Arc::new(passwords.remove(&id).unwrap_or_default().into());
            self.next_tab
                .fetch_max(tab_number(&id.0).saturating_add(1), Ordering::Relaxed);
            if let Some(opener) = info.opener.clone() {
                self.openers_lock().insert(id.0.clone(), opener);
            }
            let parked = Parked {
                info: TabInfo {
                    can_go_back: false,
                    can_go_forward: false,
                    ..info
                },
                // Refs issued before the sleep stay stale: numbers go on.
                refs: Refs {
                    next: next_ref,
                    ..Refs::default()
                },
                log: Arc::new(log.into()),
                restoring: Arc::default(),
                restoring_page: Weak::new(),
                loading: Arc::default(),
                closing: false,
                session_storage,
                viewport,
                media,
                device,
                network,
                setup: Arc::new(std::sync::Mutex::new(setup)),
                rules: Arc::new(std::sync::Mutex::new(rules)),
            };
            registry.insert(id.0, Slot::Unloaded(Box::new(parked)));
        }
        Ok(())
    }

    async fn open_tab(&self, url: Option<&str>) -> Result<TabId> {
        let admission = self.admit(IN_USE_WAIT).await?;
        let target_id = self.create_target().await?;
        let (id, tab) = self
            .register_target(target_id, admission, None, false, None)
            .await?;
        let Some(url) = url else {
            return Ok(id);
        };
        // Idle counts from the end of the open, not before its load.
        let tab = InUse(tab);
        // A failed or cancelled load closes the tab: the caller never got
        // its id. Holding `tab` keeps it from being unloaded meanwhile.
        let mut opening = Opening {
            context: Some(ChromiumContext(self.0.clone())),
            tab: id.clone(),
        };
        let loaded = async {
            let _busy = tab.turn().await?;
            if let Some(files) = self.files.get() {
                files.opening(&tab.session, true);
            }
            self.navigate_registered(&tab, url, tab.loading.begin())
                .await?;
            // Going back must not reach the blank page it started on.
            self.forget_initial_blank(&tab).await
        }
        .await;
        if (loaded.is_ok()
            || matches!(
                &loaded,
                Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_))
            ))
            && let Some(files) = self.files.get()
        {
            files.opening(&tab.session, false);
        }
        drop(tab);
        match loaded {
            // A page that opens a dialog while it loads still opened: the
            // tab stays, the dialog stays tracked, and the next change to the
            // tab hears of it. (The blank page it started on may stay in its
            // history.)
            Ok(()) | Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_)) => {
                opening.context = None;
                Ok(id)
            }
            Err(e) => {
                opening.context = None;
                let _ = self.close_tab(&id).await;
                Err(e)
            }
        }
    }

    fn observe_tabs(&self, observer: TabObserver) {
        self.lifecycle.observe(observer);
    }

    fn events(&self) -> Result<tokio::sync::broadcast::Receiver<TabEvent>> {
        Ok(self.0.events.subscribe())
    }

    /// An unloaded tab answers with what it showed when it was unloaded.
    async fn tab_info(&self, tab: &TabId) -> Result<TabInfo> {
        let opener = self.opener(tab);
        let tab = match self
            .slot(tab, |s| match s {
                Slot::Live(t) => Ok(t.clone()),
                Slot::Unloaded(p) => Err(p.info.clone()),
            })
            .await?
        {
            Ok(t) => t,
            Err(info) => return Ok(TabInfo { opener, ..info }),
        };
        // URL, title and history must all belong to the revision reported.
        for _ in 0..5 {
            let revision = tab.revision.get();
            let (url, title) = self.target_info(&tab.target).await?;
            let history = match self.history(&tab).await {
                Ok(history) => Some(history),
                // The next document waits for a page that is stuck.
                Err(EngineError::Engine(m)) if m.contains("Not attached") => None,
                Err(e) => return Err(e),
            };
            if tab.revision.get() == revision {
                return Ok(TabInfo {
                    url: tab.lost_url().unwrap_or(url),
                    title,
                    revision,
                    can_go_back: history.as_ref().is_some_and(|h| h.can_go_back()),
                    can_go_forward: history.as_ref().is_some_and(|h| h.can_go_forward()),
                    opener,
                });
            }
        }
        Err(EngineError::Engine(
            "page kept navigating during tab info; retry".into(),
        ))
    }

    /// Reconciles with the browser: a registered tab whose target is gone
    /// (closed by a close that timed out, or by the page itself) is
    /// unregistered here instead of failing the whole list.
    async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
        // Only tabs registered before the browser is asked can be judged
        // gone; one opened meanwhile is simply not listed yet.
        // Unloaded tabs are listed as they were; only loaded ones can be gone.
        let mut tabs = Vec::new();
        // Each loaded tab's revision before the browser is asked: a tab
        // that commits after is read again on its own, so its URL and
        // title belong to the revision it reports.
        let mut known: Vec<(String, String, u64)> = Vec::new();
        for (id, slot) in self.tabs.lock().await.iter() {
            match slot {
                Slot::Live(t) => known.push((id.clone(), t.target.clone(), t.revision.get())),
                Slot::Unloaded(p) => tabs.push((TabId(id.clone()), p.info.clone())),
            }
        }
        let live = self.live_targets().await?;
        let mut reloaded = Vec::new();
        let mut listed = Vec::new();
        let mut registry = self.tabs.lock().await;
        for (id, target, revision) in known {
            // Only the same registration may go: the tab could have
            // been unloaded or closed meanwhile.
            match registry.get(&id) {
                Some(Slot::Live(t)) if t.target == target => match live.get(&target) {
                    Some(info) => listed.push((TabId(id), t.clone(), info, revision)),
                    None => {
                        self.forget_gone(&mut registry, &id, &target);
                    }
                },
                Some(Slot::Unloaded(p)) => tabs.push((TabId(id), p.info.clone())),
                Some(Slot::Live(_)) => reloaded.push(TabId(id)),
                None => {}
            }
        }
        drop(registry);
        for (id, tab, (url, title), revision) in listed {
            // The tab may have closed after Target.getTargets answered.
            let history = self.history(&tab).await.ok();
            if tab.revision.get() != revision {
                reloaded.push(id);
                continue;
            }
            tabs.push((
                id,
                TabInfo {
                    url: tab.lost_url().unwrap_or_else(|| url.clone()),
                    title: title.clone(),
                    revision,
                    can_go_back: history.as_ref().is_some_and(|h| h.can_go_back()),
                    can_go_forward: history.as_ref().is_some_and(|h| h.can_go_forward()),
                    opener: None,
                },
            ));
        }
        for id in reloaded {
            match self.tab_info(&id).await {
                Ok(info) => tabs.push((id, info)),
                Err(EngineError::UnknownTab(_)) => {}
                Err(e) => return Err(e),
            }
        }
        for (id, info) in &mut tabs {
            info.opener = self.opener(id);
        }
        tabs.sort_by_key(|(id, _)| tab_number(&id.0));
        Ok(tabs)
    }

    /// The tab stays registered until its target is confirmed gone, so a
    /// failed, timed-out or cancelled close never leaves a page no client
    /// can see. A close that fails ambiguously is settled by asking the
    /// browser whether the target still exists.
    async fn close_tab(&self, tab: &TabId) -> Result<()> {
        let entry = loop {
            let unloading = {
                let mut registry = self.tabs.lock().await;
                clast_browser_engine::may_start()?;
                match registry.get(&tab.0) {
                    // Closed by the browser first: its `Closed` went out then.
                    None if self.take_gone(&tab.0) => return Ok(()),
                    None => return Err(EngineError::UnknownTab(tab.0.clone())),
                    // Its page is still closing: wait for the unload, so the
                    // tab keeps its place under the budget until the page
                    // is gone (or is loaded again, and closed below).
                    Some(Slot::Unloaded(p)) if p.closing => p.restoring.clone(),
                    Some(Slot::Unloaded(_)) => {
                        // No page behind it.
                        registry.remove(&tab.0);
                        self.tab_closed(tab, CloseReason::Client);
                        return Ok(());
                    }
                    Some(Slot::Live(t)) => {
                        break Closing::start(t);
                    }
                }
            };
            drop(unloading.lock().await);
        };
        // Its own task, so that a dropped call leaves no tab without its page.
        let (this, tab) = (self.0.clone(), tab.clone());
        tokio::spawn(async move { this.close_live(&tab, &entry.0).await })
            .await
            .map_err(|e| EngineError::Engine(format!("close: {e}")))?
    }

    async fn navigate(&self, tab: &TabId, url: &str) -> Result<()> {
        clast_browser_engine::may_start()?;
        let (tab, restored) = self.loaded(tab, true).await?;
        let _busy = tab.turn_on_any_page().await?;
        // Restoring asked last before it replaced the page: a refusal here
        // would leave the tab blank.
        if !restored {
            clast_browser_engine::may_start()?;
        }
        let navigated = if restored {
            self.navigate_registered(&tab, url, tab.loading.begin())
                .await
        } else {
            self.navigate_tab(&tab, url).await
        };
        self.restored_session_storage(&tab).await;
        navigated?;
        // A tab restored at about:blank must not go back to it either.
        if restored {
            self.forget_initial_blank(&tab).await?;
        }
        Ok(())
    }

    async fn set_viewport(&self, tab: &TabId, viewport: Option<Viewport>) -> Result<()> {
        clast_browser_engine::may_start()?;
        let tab = self.tab(tab).await?;
        let busy = tab.turn().await?;
        let engine = self.0.clone();
        let check = clast_browser_engine::StartCheck::current();
        let (_waits, gone) = tokio::sync::oneshot::channel::<()>();
        // CDP can apply an override after its caller cancels. Keep the tab's
        // turn through the reply so its tracked sizing matches the browser.
        tokio::spawn(async move {
            let _busy = busy;
            clast_browser_engine::checking_start(
                move || check.run(),
                engine.change_viewport(&tab, viewport, async { drop(gone.await) }),
            )
            .await
        })
        .await
        .map_err(|error| EngineError::Engine(error.to_string()))?
    }

    async fn emulate_device(
        &self,
        tab: &TabId,
        size: Option<Viewport>,
        device: DeviceEmulation,
    ) -> Result<()> {
        clast_browser_engine::may_start()?;
        // An unloaded tab stays so: a page loaded for the change would send
        // its request as the device it was.
        let tab = loop {
            if let Some(live) = self.live_tab(tab).await? {
                live.touch();
                break live;
            }
            let state = |s: &Slot| match s {
                Slot::Live(_) => None,
                Slot::Unloaded(p) => Some(p.restoring.clone()),
            };
            let Some(restoring) = self.slot(tab, state).await? else {
                continue;
            };
            let _settled = restoring.lock().await;
            let mut registry = self.tabs.lock().await;
            // Parked anew meanwhile, it has another lock to wait for.
            if let Some(Slot::Unloaded(p)) = registry.get_mut(&tab.0)
                && Arc::ptr_eq(&p.restoring, &restoring)
            {
                clast_browser_engine::may_start()?;
                p.viewport = size.or(p.viewport);
                p.device = updated_device(p.device, device);
                return Ok(());
            }
        };
        let busy = tab.turn().await?;
        let engine = self.0.clone();
        let check = clast_browser_engine::StartCheck::current();
        let (_waits, gone) = tokio::sync::oneshot::channel::<()>();
        // One turn for all of it, also if the caller leaves in between: no
        // page loads with only a part.
        tokio::spawn(async move {
            let _busy = busy;
            let gone = async { drop(gone.await) };
            let change = engine.become_device(&tab, size, device, gone);
            clast_browser_engine::checking_start(move || check.run(), change).await
        })
        .await
        .map_err(|error| EngineError::Engine(error.to_string()))?
    }

    async fn emulate_media(&self, tab: &TabId, features: MediaFeatures) -> Result<()> {
        clast_browser_engine::may_start()?;
        let tab = self.tab(tab).await?;
        let busy = tab.turn().await?;
        let engine = self.0.clone();
        let check = clast_browser_engine::StartCheck::current();
        // Keep the tab's turn and record the confirmed values if the caller leaves.
        tokio::spawn(async move {
            let _busy = busy;
            clast_browser_engine::checking_start(
                move || check.run(),
                engine.override_media(&tab, features),
            )
            .await
        })
        .await
        .map_err(|error| EngineError::Engine(error.to_string()))?
    }

    async fn emulate_network(&self, tab: &TabId, conditions: NetworkConditions) -> Result<()> {
        // An unloaded tab stays so: offline it could not load.
        let live = loop {
            if let Some(live) = self.live_tab(tab).await? {
                break live;
            }
            let state = |s: &Slot| match s {
                Slot::Live(_) => None,
                Slot::Unloaded(p) => Some(p.restoring.clone()),
            };
            let Some(restoring) = self.slot(tab, state).await? else {
                continue;
            };
            let _settled = restoring.lock().await;
            let mut registry = self.tabs.lock().await;
            // Parked anew meanwhile, it has another lock to wait for.
            if let Some(Slot::Unloaded(p)) = registry.get_mut(&tab.0)
                && Arc::ptr_eq(&p.restoring, &restoring)
            {
                clast_browser_engine::may_start()?;
                p.network = conditions;
                return Ok(());
            }
        };
        let turn = live.rules_turn.clone().lock_owned().await;
        let engine = self.0.clone();
        let check = clast_browser_engine::StartCheck::current();
        // Its own task: a caller that goes away leaves no change half made.
        tokio::spawn(async move {
            let _turn = turn;
            let change = engine.change_network(&live, conditions);
            clast_browser_engine::checking_start(move || check.run(), change).await
        })
        .await
        .map_err(|error| EngineError::Engine(error.to_string()))?
    }

    async fn change_request_rules(
        &self,
        tab: &TabId,
        change: RuleChange,
    ) -> Result<std::result::Result<RequestRules, String>> {
        if matches!(change, RuleChange::List) {
            let list = |s: &Slot| match s {
                Slot::Live(t) => t.revision.rules().list(),
                Slot::Unloaded(p) => lock_rules(&p.rules).list(),
            };
            return self.slot(tab, list).await.map(Ok);
        }
        // An unloaded tab stays so: a page loaded for the change would send
        // its requests under the rules as they were.
        let live = loop {
            if let Some(live) = self.live_tab(tab).await? {
                break live;
            }
            let state = |s: &Slot| match s {
                Slot::Live(_) => None,
                Slot::Unloaded(p) => Some(p.restoring.clone()),
            };
            let Some(restoring) = self.slot(tab, state).await? else {
                continue;
            };
            let _settled = restoring.lock().await;
            let mut registry = self.tabs.lock().await;
            // Parked anew meanwhile, it has another lock to wait for.
            if let Some(Slot::Unloaded(p)) = registry.get_mut(&tab.0)
                && Arc::ptr_eq(&p.restoring, &restoring)
            {
                clast_browser_engine::may_start()?;
                return Ok(lock_rules(&p.rules).change(change));
            }
        };
        let turn = live.rules_turn.clone().lock_owned().await;
        let engine = self.0.clone();
        let check = clast_browser_engine::StartCheck::current();
        // Its own task: a caller that goes away leaves no change half made.
        tokio::spawn(async move {
            let _turn = turn;
            let change = engine.change_rules(&live, change);
            clast_browser_engine::checking_start(move || check.run(), change).await
        })
        .await
        .map_err(|error| EngineError::Engine(error.to_string()))?
    }

    async fn change_certificate_hosts(
        &self,
        change: CertificateHostChange,
    ) -> Result<std::result::Result<CertificateHosts, String>> {
        let (certificates, cdp) = (self.certificates.clone(), self.cdp.clone());
        // Goes on if the caller leaves, so no tab misses it.
        tokio::spawn(async move { certificates.change(&cdp, change).await })
            .await
            .map_err(|error| EngineError::Engine(error.to_string()))?
            .map_err(engine)
    }

    async fn run_page_script(
        &self,
        tab: &TabId,
        source: &str,
        timeout: Duration,
    ) -> Result<(String, clast_browser_engine::PageScriptValue)> {
        clast_browser_engine::may_start()?;
        let engine = self.0.clone();
        let id = tab.clone();
        let (tab, turn) = page_script::turn(&engine, tab).await?;
        let source = source.to_owned();
        let check = clast_browser_engine::StartCheck::current();
        let (reply, result) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            page_script::run(engine, id, tab, source, timeout, check, reply).await;
            drop(turn);
        });
        result
            .await
            .map_err(|_| EngineError::Engine("page script did not finish".into()))?
    }

    async fn wait_page_script_idle(&self, tab: &TabId) -> Result<()> {
        let turn = self.live_tab(tab).await?.map(|tab| tab.page_script.clone());
        if let Some(turn) = turn {
            drop(turn.lock().await);
        }
        Ok(())
    }

    async fn change_setup(
        &self,
        tab: &TabId,
        change: SetupChange,
    ) -> Result<std::result::Result<TestSetup, String>> {
        let list = |s: &Slot| match s {
            Slot::Live(t) => t.revision.setup().setup.list(),
            Slot::Unloaded(p) => lock_setup(&p.setup).setup.list(),
        };
        if matches!(change, SetupChange::List) {
            return self.slot(tab, list).await.map(Ok);
        }
        if let SetupChange::Add(SetupItem::Cookie(cookie)) = &change {
            let listed = self.slot(tab, list).await?;
            clast_browser_engine::may_start()?;
            let (cdp, context, cookie) = (self.cdp.clone(), self.context.clone(), cookie.clone());
            let check = clast_browser_engine::StartCheck::current();
            // Its own task: a caller that goes away leaves no context behind.
            let set = tokio::spawn(async move {
                let parent = cookie.domain.as_deref().filter(|d| *d != cookie.host());
                if let Some(parent) = parent
                    && !site_data::may_share(&cdp, parent).await?
                {
                    return Ok(false);
                }
                // The person can have taken the tab over meanwhile.
                check.run()?;
                let param = test_setup::cookie_param(&cookie);
                site_data::set_cookie(&cdp, &context, param).await
            });
            let set = set
                .await
                .map_err(|e| EngineError::Engine(e.to_string()))??;
            let why =
                "the browser refused the cookie: check its name, value, domain and prefix rules";
            return Ok(if set { Ok(listed) } else { Err(why.into()) });
        }
        if let SetupChange::Add(SetupItem::LocationPermission(asked)) = &change {
            let listed = self.slot(tab, list).await?;
            clast_browser_engine::may_start()?;
            let (context, asked) = (self.0.clone(), asked.clone());
            let check = clast_browser_engine::StartCheck::current();
            // Its own task: a caller that goes away leaves no change half made.
            let set = tokio::spawn(async move {
                let mut known = context.location_permissions.lock().await;
                let others = known.iter().filter(|p| p.origin != asked.origin);
                if others.count() == MAX_SETUP_ITEMS {
                    return Ok(false);
                }
                check.run()?;
                test_setup::permit(&context.cdp, &context.context, &asked).await?;
                known.retain(|p| p.origin != asked.origin);
                if asked.state != PermissionState::Default {
                    known.push(asked);
                }
                Ok(true)
            });
            let set = set
                .await
                .map_err(|e| EngineError::Engine(e.to_string()))??;
            return Ok(match set {
                true => Ok(listed),
                false => Err(format!(
                    "a workspace has at most {MAX_SETUP_ITEMS} location permissions; set one to default first"
                )),
            });
        }
        // Before the item is tried in a page of its own, which takes longer.
        let gone = |s: &Slot| match s {
            Slot::Live(t) => self.cdp.page_gone(&t.session),
            Slot::Unloaded(_) => Ok(()),
        };
        self.slot(tab, gone).await?.map_err(engine)?;
        if let SetupChange::Add(SetupItem::Timezone(_) | SetupItem::Language(_)) = &change
            && let Some(opener) = self.opener(tab)
        {
            // It can share a process with that page, which would change too.
            return Ok(Err(format!(
                "a tab that a page opened gets no timezone or language of its own; add it to {}, or in a tab you open",
                opener.0
            )));
        }
        if let SetupChange::Add(item) = &change
            && let Some(why) = test_setup::refused(&self.cdp, item).await?
        {
            return Ok(Err(why));
        }
        // An unloaded tab stays so: its page would take what waits.
        let tab = loop {
            if let Some(live) = self.live_tab(tab).await? {
                break live;
            }
            let parked = |s: &Slot| match s {
                Slot::Live(_) => None,
                Slot::Unloaded(p) => Some(p.restoring.clone()),
            };
            let Some(restoring) = self.slot(tab, parked).await? else {
                continue;
            };
            let _settled = restoring.lock().await;
            clast_browser_engine::may_start()?;
            let parked = |s: &Slot| match s {
                Slot::Live(_) => None,
                Slot::Unloaded(p) => Some(lock_setup(&p.setup).change(&change)),
            };
            if let Some(changed) = self.slot(tab, parked).await? {
                return Ok(changed.map(|(listed, _)| listed));
            }
        };
        let busy = tab.turn().await?;
        let engine = self.0.clone();
        let check = clast_browser_engine::StartCheck::current();
        // Its own task: a caller that goes away leaves no change half made.
        tokio::spawn(async move {
            let _busy = busy;
            let change = engine.apply_setup(&tab, change);
            clast_browser_engine::checking_start(move || check.run(), change).await
        })
        .await
        .map_err(|error| EngineError::Engine(error.to_string()))?
    }

    async fn back(&self, tab: &TabId) -> Result<()> {
        self.traverse_tab(tab, -1).await
    }

    async fn forward(&self, tab: &TabId) -> Result<()> {
        self.traverse_tab(tab, 1).await
    }

    async fn reload(&self, tab: &TabId) -> Result<()> {
        let (tab, restored) = self.loaded(tab, false).await?;
        if restored {
            return Ok(());
        }
        let _busy = tab.turn().await?;
        clast_browser_engine::may_start()?;
        self.reload_tab(&tab).await
    }

    async fn stop(&self, tab: &TabId) -> Result<()> {
        let (page, loading) = self
            .slot(tab, |s| match s {
                Slot::Live(t) => (Some(t.clone()), None),
                Slot::Unloaded(p) => (p.restoring_page.upgrade(), Some(p.loading.clone())),
            })
            .await?;
        let page = page.map(InUse);
        clast_browser_engine::may_start()?;
        match (&page, &loading) {
            (_, Some(loading)) => self.stop_tab(page.as_deref(), loading).await,
            (Some(page), None) => self.stop_tab(Some(page), &page.loading).await,
            (None, None) => Ok(()),
        }
    }

    async fn snapshot(&self, tab: &TabId) -> Result<PageSnapshot> {
        Ok(self.snapshot_at(tab, None, false).await?.0)
    }

    async fn snapshot_root(&self, tab: &TabId, r: &str) -> Result<PageSnapshot> {
        Ok(self.snapshot_at(tab, Some(r), false).await?.0)
    }

    async fn snapshot_with_revealed_passwords(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> Result<PageSnapshot> {
        Ok(self.snapshot_at(tab, root, true).await?.0)
    }

    async fn snapshot_and_hidden(
        &self,
        tab: &TabId,
        root: Option<&str>,
    ) -> Result<(PageSnapshot, Vec<String>)> {
        self.snapshot_at(tab, root, false).await
    }

    async fn click(&self, tab: &TabId, r: &str) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let element = self.input_element(&tab, r).await?;
        let _aimed = self.aim(&tab).await;
        tab.mark_input();
        if element.frame.is_some() {
            return self.click_in_frame(&tab, r, &element).await;
        }
        let target = json!({ "backendNodeId": element.node });
        let session = &tab.session;
        self.on_element(
            &tab,
            r,
            session,
            "DOM.scrollIntoViewIfNeeded",
            target.clone(),
        )
        .await?;
        let quads = self
            .on_element(&tab, r, session, "DOM.getContentQuads", target)
            .await?;
        let metrics = self.call(&tab, "Page.getLayoutMetrics", json!({})).await?;
        let viewport = (
            metrics
                .pointer("/cssLayoutViewport/clientWidth")
                .and_then(Value::as_f64)
                .unwrap_or(f64::MAX),
            metrics
                .pointer("/cssLayoutViewport/clientHeight")
                .and_then(Value::as_f64)
                .unwrap_or(f64::MAX),
        );
        let (x, y) = quads
            .get("quads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|q| visible_center(q, viewport))
            .ok_or_else(|| EngineError::NotInteractable(r.to_owned(), "no visible box".into()))?;
        // A finger has no hover: the page gets the tap alone.
        if !tab.has_touch() {
            self.call(
                &tab,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y, "modifiers": keys::modifiers(&lock_held(&tab)) }),
            )
            .await?;
        }
        self.checked_click(&tab, r, &element, x, y).await
    }

    async fn pointer(
        &self,
        tab: &TabId,
        r: &str,
        pointer: &Pointer,
        frame: PointFrame,
    ) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        if !matches!(pointer, Pointer::Up(_)) {
            self.hear_stops(&tab, &tab.session).await?;
        }
        // A watch can read the viewport without taking the busy lock. Do
        // not let that read interleave with an agent's pointer gesture.
        let _aimed = self.aim(&tab).await;
        tab.mark_input();
        let pointed = self.point(&tab, r, pointer, frame).await;
        if matches!(pointer, Pointer::Wheel(..)) {
            self.wheel_lands(&tab).await;
        }
        // A dialog opened before the release went out, if it is still down.
        if matches!(pointer, Pointer::Up(_)) && matches!(pointed, Err(EngineError::DialogOpened(_)))
        {
            let _ = self.release_button(&tab).await;
        }
        pointed
    }

    async fn pick_start(&self, tab: &TabId) -> Result<()> {
        self.start_pick(tab).await
    }

    async fn pick_cancel(&self, tab: &TabId) -> Result<()> {
        self.end_pick(tab).await
    }

    async fn picking(&self, tab: &TabId) -> Result<bool> {
        // An unloaded tab ended its pick on the way out.
        Ok(self.live_tab(tab).await?.is_some_and(|t| {
            t.picking
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        }))
    }

    async fn locate(&self, tab: &TabId, selector: &str) -> Result<Option<Located>> {
        let expression = format!("document.querySelector({})", json!(selector));
        let more = format!("document.querySelectorAll({}).length > 1", json!(selector));
        let found = self.locate_by(tab, &expression, Some(&more), || {
            EngineError::InvalidSelector(selector.to_owned())
        });
        match found.await {
            Err(EngineError::StaleRevision(message)) => Err(EngineError::Engine(message)),
            found => found.map(LocateMatch::located),
        }
    }

    async fn picked_anchor(
        &self,
        tab: &TabId,
        reference: &str,
        revision: u64,
    ) -> Result<Option<String>> {
        let tab = self.tab(tab).await?;
        let refs = tab.refs.lock().await;
        if tab.revision.get() != revision || tab.forget.load(Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(refs.picked.anchor(revision, reference))
    }

    async fn find_anchor(&self, tab: &TabId, anchor: &str) -> Result<Option<String>> {
        let expression = format!("({})('find', {})", anchor_expression(), json!(anchor));
        let found = self.locate_by(tab, &expression, None, || {
            EngineError::Engine("the anchor script failed".into())
        });
        Ok(found.await?.located().map(|found| found.r#ref))
    }

    async fn lookup_anchor(&self, tab: &TabId, anchor: &str) -> Result<AnchorMatch> {
        let expression = format!(
            "(() => {{ const match = ({})('lookup', {}); \
             return match.element ?? match.status; }})()",
            anchor_expression(),
            json!(anchor),
        );
        let found = self.locate_by(tab, &expression, None, || {
            EngineError::Engine("the anchor script failed".into())
        });
        Ok(match found.await? {
            LocateMatch::Found(found) => AnchorMatch::Found { r#ref: found.r#ref },
            LocateMatch::Ambiguous => AnchorMatch::Ambiguous,
            LocateMatch::Missing => AnchorMatch::Missing,
        })
    }

    async fn set_overlay(
        &self,
        tab: &TabId,
        layer: &str,
        revision: u64,
        items: &[clast_browser_engine::OverlayItem],
    ) -> Result<clast_browser_engine::OverlayPlacement> {
        if items.is_empty() {
            self.clear_overlay(tab, layer).await?;
            return Ok(Default::default());
        }
        let Some(tab) = self.live_tab(tab).await? else {
            return Err(overlay::stale());
        };
        let _busy = tab.turn().await?;
        self.place_overlay(&tab, layer, revision, items).await
    }

    async fn clear_overlay(&self, tab: &TabId, layer: &str) -> Result<()> {
        let Some(tab) = self.settled_tab(tab).await? else {
            return Ok(());
        };
        let _busy = tab.turn().await?;
        self.clear_layer(&tab, layer).await
    }

    async fn set_markers(
        &self,
        tab: &TabId,
        revision: Option<u64>,
        markers: &[clast_browser_engine::MarkerTarget],
    ) -> Result<clast_browser_engine::MarkerPlacement> {
        self.set_note_markers(tab, revision, markers, false).await
    }

    async fn set_note_markers(
        &self,
        id: &TabId,
        revision: Option<u64>,
        markers: &[clast_browser_engine::MarkerTarget],
        unresolved: bool,
    ) -> Result<clast_browser_engine::MarkerPlacement> {
        let clears = markers.is_empty() && !unresolved;
        let live = match clears {
            true => self.settled_tab(id).await?,
            false => self.live_tab(id).await?,
        };
        let Some(tab) = live else {
            return match revision {
                None if clears => Ok(Default::default()),
                _ => Err(overlay::stale()),
            };
        };
        let _busy = tab.turn().await?;
        self.place_notes(id, &tab.0, revision, markers, unresolved)
            .await
    }

    async fn has_picked_ref(&self, tab: &TabId, reference: &str, revision: u64) -> Result<bool> {
        let tab = self.tab(tab).await?;
        let refs = tab.refs.lock().await;
        Ok(tab.revision.get() == revision
            && !tab.forget.load(Ordering::Relaxed)
            && refs.picked.contains(revision, reference))
    }

    async fn forget_refs(&self, tab: &TabId) -> Result<()> {
        // A parked tab's refs are forgotten too: an unload that fails puts
        // them back into the live page.
        let live = match self.tabs.lock().await.get_mut(&tab.0) {
            Some(Slot::Live(t)) => t.clone(),
            Some(Slot::Unloaded(p)) => {
                p.refs.forget();
                return Ok(());
            }
            None => return Err(EngineError::UnknownTab(tab.0.clone())),
        };
        // After the tab's running call, which may resolve its ref again. But
        // not after a close, which a person's input to other tabs would wait
        // for: the next call forgets them.
        let mut closing = live.closing.subscribe();
        let _busy = tokio::select! {
            biased;
            _ = closing.wait_for(|n| *n > 0) => {
                live.forget.store(true, Ordering::Relaxed);
                return Ok(());
            }
            busy = live.busy.lock() => busy,
        };
        live.not_closed()?;
        live.refs.lock().await.forget();
        Ok(())
    }

    async fn still_open(&self, tab: &TabId) -> Result<()> {
        let live = |slot: &Slot| match slot {
            Slot::Live(t) => Some(t.clone()),
            Slot::Unloaded(_) => None,
        };
        let Some(live) = self.slot(tab, live).await? else {
            return Ok(());
        };
        live.still_open().await?;
        // A page that closed itself: the tab's watcher may not have got to it.
        if live.revision.detached() && !self.live_targets().await?.contains_key(&live.target) {
            let mut registry = self.tabs.lock().await;
            self.forget_gone(&mut registry, &tab.0, &live.target);
            return Err(EngineError::UnknownTab(tab.0.clone()));
        }
        Ok(())
    }

    async fn is_visible(&self, tab: &TabId, r: &str) -> Result<bool> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let element = self.element(&tab, r).await?;
        let group = "clast-visible";
        let mut visible = Ok(true);
        // A document cannot tell that the frame around it is hidden.
        for (i, part) in element.outwards().into_iter().enumerate() {
            let around = json!([{ "value": i > 0 }]);
            let seen = async {
                let object = self.isolated_element(&tab, r, part, group).await?;
                self.on_isolated(&tab, &object, VISIBLE_CHECK, around).await
            }
            .await;
            self.release(&tab, part, group).await;
            visible = seen.map(|seen| seen == "visible");
            if !matches!(visible, Ok(true)) {
                break;
            }
        }
        if self.moved(&tab, revision, &element).await? {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        visible
    }

    async fn describe(&self, tab: &TabId, r: &str) -> Result<Described> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let element = self.element(&tab, r).await?;
        let group = "clast-describe";
        let function = format!(
            "function () {{ return this.isConnected ? ({})(this) : 'detached'; }}",
            describe_expression()
        );
        let json = async {
            let object = self.isolated_element(&tab, r, &element, group).await?;
            self.on_isolated(&tab, &object, &function, json!([])).await
        }
        .await;
        self.release(&tab, &element, group).await;
        let moved = self.moved(&tab, revision, &element).await?;
        let json = json?;
        if moved || json == "detached" {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        from_page_json(&json)
            .map_err(|e| EngineError::Engine(format!("invalid describe result: {e}")))
    }

    async fn frame_of(&self, tab: &TabId, r: &str) -> Result<Option<String>> {
        let tab = self.tab(tab).await?;
        let mut refs = tab.refs.lock().await;
        refs.enter(tab.revision.get());
        let element = refs.resolve(r)?;
        Ok(element.frame.map(|frame| frame.origin().to_owned()))
    }

    async fn inspect(
        &self,
        tab: &TabId,
        target: &InspectTarget,
        options: &InspectOptions,
    ) -> Result<Option<Inspected>> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let (script, options) = (inspect_expression(), options.arguments());
        let mut framed = false;
        let mut moved = false;
        let json = match target {
            InspectTarget::Selector(selector) => {
                let call = format!("({script})(null, {}, {options})", json!(selector));
                let answer = self.in_world(&tab, &call).await;
                answer.map(|v| v.as_str().unwrap_or("").to_owned())
            }
            InspectTarget::Ref(r) => {
                let element = self.element(&tab, r).await?;
                let group = "clast-inspect";
                let function = format!(
                    "function () {{ return this.isConnected ? ({script})(this, null, {options}) \
                     : 'detached'; }}"
                );
                let json = async {
                    let object = self.isolated_element(&tab, r, &element, group).await?;
                    self.on_isolated(&tab, &object, &function, json!([])).await
                }
                .await;
                self.release(&tab, &element, group).await;
                framed = element.frame.is_some();
                moved = self.moved(&tab, revision, &element).await?;
                json
            }
        };
        moved |= tab.revision.get() != revision;
        match target {
            InspectTarget::Ref(r) if moved || json.as_deref().ok() == Some("detached") => {
                return Err(EngineError::StaleRef(r.clone()));
            }
            InspectTarget::Selector(_) if moved => {
                return Err(EngineError::Engine(
                    "page navigated while inspecting; retry".into(),
                ));
            }
            _ => {}
        }
        let mut inspected = parse_inspected(&json?, target)?;
        if framed && let Some(inspected) = &mut inspected {
            // The script took the frame's document for the page's, which the
            // selectors it found do not reach.
            inspected.place = InspectedPlace::Frame;
            for candidate in &mut inspected.candidates {
                candidate.unique = false;
            }
        }
        Ok(inspected)
    }

    async fn check_accessibility(&self, tab: &TabId) -> Result<AccessibilityReport> {
        Shared::check_accessibility(self, tab).await
    }

    async fn hold_live_tab(&self, tab: &TabId) -> Result<Option<Box<dyn Send>>> {
        let tab = self
            .slot(tab, |slot| match slot {
                Slot::Live(tab) => Some(tab.clone()),
                Slot::Unloaded(_) => None,
            })
            .await?;
        if let Some(tab) = tab
            && !*tab.frozen.lock().await
        {
            return Ok(Some(Box::new(tab)));
        }
        Ok(None)
    }

    async fn live_selector_count(
        &self,
        tab: &TabId,
        selector: &str,
        origin: &str,
    ) -> Result<Option<u32>> {
        let Some(tab) = self
            .slot(tab, |slot| match slot {
                Slot::Live(tab) => Some(tab.clone()),
                Slot::Unloaded(_) => None,
            })
            .await?
        else {
            return Ok(None);
        };
        let _busy = tab.turn().await?;
        if *tab.frozen.lock().await {
            return Ok(None);
        }
        let revision = tab.revision.get();
        let (css, origin) = (json!(selector), json!(origin));
        let count = self
            .in_world(
                &tab,
                &format!("location.origin === {origin} ? Document.prototype.querySelectorAll.call(document, {css}).length : null"),
            )
            .await?;
        if tab.revision.get() != revision {
            return Ok(None);
        }
        Ok(count.as_u64().and_then(|n| u32::try_from(n).ok()))
    }

    async fn type_text(&self, tab: &TabId, r: &str, text: &str) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let element = self.input_element(&tab, r).await?;
        tab.mark_input();
        self.focus_for_input(&tab, r, &element).await?;
        self.insert_text(&tab, Some(r), &element, text).await
    }

    async fn press(&self, tab: &TabId, r: Option<&str>, key: &Chord) -> Result<()> {
        let tab = self.tab(tab).await?;
        let busy = tab.turn().await?;
        // The service checks this too; a combination that slipped past it
        // is refused here rather than sent.
        key.check_held(keys::modifiers(&lock_held(&tab)))
            .map_err(EngineError::Engine)?;
        let mut within = None;
        if let Some(r) = r {
            let element = self.input_element(&tab, r).await?;
            self.focus_for_input(&tab, r, &element).await?;
            within = Some((tab.0.clone(), r.to_owned(), element));
        } else {
            self.hear_stops(&tab, &tab.session).await?;
        }
        tab.mark_input();
        self.press_keys(&tab, key, busy, false, within).await
    }

    async fn key_down(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        self.hear_stops(&tab, &tab.session).await?;
        tab.mark_input();
        // Recorded first: a call dropped midway still gets the key released.
        let modifiers = {
            let mut held = lock_held(&tab);
            held.push(key.clone());
            keys::modifiers(&held)
        };
        let sent = self
            .dispatch_key(
                &tab,
                keys::hold_event(key, modifiers, true, cfg!(target_os = "macos")),
            )
            .await;
        if sent.is_err() {
            // The event may have taken effect before the call failed or
            // timed out: release it, as a failed chord does.
            let modifiers = {
                let mut held = lock_held(&tab);
                held.retain(|k| k != key);
                keys::modifiers(&held)
            };
            let up = keys::hold_event(key, modifiers, false, cfg!(target_os = "macos"));
            let _ = self.release_key(&tab, up).await;
        }
        sent
    }

    async fn key_up(&self, tab: &TabId, key: &HeldKey) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let modifiers = {
            let mut held = lock_held(&tab);
            held.retain(|k| k != key);
            keys::modifiers(&held)
        };
        self.release_key(
            &tab,
            keys::hold_event(key, modifiers, false, cfg!(target_os = "macos")),
        )
        .await
    }

    async fn release_keys(&self, tab: &TabId) -> Result<()> {
        let tab = match self.tab(tab).await {
            Ok(tab) => tab,
            Err(EngineError::UnknownTab(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let _busy = match tab.turn_on_any_page().await {
            Ok(turn) => turn,
            Err(EngineError::UnknownTab(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut failed = None;
        // The button went down after the keys, so it goes up first, where
        // the pointer is, with the modifiers still held.
        if let Err(e) = self.release_button(&tab).await {
            failed.get_or_insert(e);
        }
        loop {
            // Each key leaves the record before its event, so a failure
            // never leaves one held in it.
            let (key, modifiers) = {
                let mut held = lock_held(&tab);
                let Some(key) = held.pop() else { break };
                (key, keys::modifiers(&held))
            };
            if let Err(e) = self
                .release_key(
                    &tab,
                    keys::hold_event(&key, modifiers, false, cfg!(target_os = "macos")),
                )
                .await
            {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    async fn fill(&self, tab: &TabId, r: &str, text: &str) -> Result<String> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let element = self.input_element(&tab, r).await?;
        tab.mark_input();
        let group = "clast-fill";
        let value = async {
            let object = self.isolated_element(&tab, r, &element, group).await?;
            self.on_isolated(&tab, &object, MARK_PASSWORD, json!([]))
                .await?;
            self.focus(&tab, r, &object).await?;
            let selected = self
                .on_isolated(&tab, &object, FILL_SELECT, json!([]))
                .await?;
            match selected.as_str() {
                "ok" | "password" => {}
                "detached" => return Err(EngineError::StaleRef(r.to_owned())),
                "" => return Err(EngineError::Engine("could not select the field".into())),
                why => return Err(EngineError::NotInteractable(r.to_owned(), why.into())),
            }
            // Inserting nothing leaves the selection in place; deleting it
            // is the browser's own edit, with its input events.
            if text.is_empty() {
                self.on_isolated(&tab, &object, FILL_CLEAR, json!([]))
                    .await?;
            } else {
                self.insert_text(&tab, Some(r), &element, text).await?;
            }
            // A password field's value never leaves the page, also when the
            // page cancelled the edit and the field still holds the person's
            // password, or made the field a text field since it was selected.
            if selected == "password" {
                return Ok(String::new());
            }
            self.on_isolated(&tab, &object, FIELD_VALUE, json!([]))
                .await
        }
        .await;
        self.release(&tab, &element, group).await;
        if self.moved(&tab, revision, &element).await? {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        value
    }

    async fn select_option(&self, tab: &TabId, r: &str, option: &str) -> Result<SelectedOption> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let revision = tab.revision.get();
        let element = self.input_element(&tab, r).await?;
        tab.mark_input();
        let group = "clast-select";
        let reply = async {
            let object = self.isolated_element(&tab, r, &element, group).await?;
            self.focus(&tab, r, &object).await?;
            self.on_isolated(&tab, &object, SELECT_OPTION, json!([{ "value": option }]))
                .await
        }
        .await;
        self.release(&tab, &element, group).await;
        let moved = self.moved(&tab, revision, &element).await?;
        let reply: Value = from_page_json(&reply?)
            .map_err(|_| EngineError::Engine("could not read the select".into()))?;
        if moved {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        match (reply.get("error").and_then(Value::as_str), &reply) {
            (Some("detached"), _) => Err(EngineError::StaleRef(r.to_owned())),
            (Some(why), _) => Err(EngineError::NotInteractable(r.to_owned(), why.into())),
            (None, shown) => Ok(SelectedOption {
                value: str_field(shown, "value")?,
                label: str_field(shown, "label")?,
            }),
        }
    }

    async fn paste(&self, tab: &TabId, r: Option<&str>, text: &str) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        self.paste_in(&tab, r, text).await
    }

    /// Builds the files in an isolated world from chunks sent there, so
    /// nothing is written to disk and each file keeps the client's type.
    async fn upload(&self, tab: &TabId, r: &str, files: &[UploadFile]) -> Result<()> {
        /// Tells the upload's task that its caller is gone.
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let tab = self.tab(tab).await?;
        let dropped = Dropped(Arc::default());
        let (this, r, files, gone) = (
            self.0.clone(),
            r.to_owned(),
            files.to_vec(),
            dropped.0.clone(),
        );
        // Its own task, so that a dropped call still cleans up: it stops
        // sending, never commits, drops the page's copy of what it sent
        // and releases the element it resolved.
        tokio::spawn(async move { this.upload_now(&tab, &r, &files, &gone).await })
            .await
            .map_err(|e| EngineError::Engine(format!("upload: {e}")))?
    }

    async fn dialog(&self, tab: &TabId) -> Result<Option<Dialog>> {
        Ok(self.identified_dialog(tab).await?.map(|(_, dialog)| dialog))
    }

    async fn opening(&self, tab: &TabId) -> Result<bool> {
        self.slot(tab, |slot| match slot {
            Slot::Live(t) => t.revision.opening(),
            Slot::Unloaded(_) => false,
        })
        .await
    }

    async fn loading(&self, tab: &TabId) -> Result<bool> {
        self.slot(tab, |slot| match slot {
            Slot::Live(t) => t.revision.loading(),
            Slot::Unloaded(_) => false,
        })
        .await
    }

    async fn crashed(&self, tab: &TabId) -> Result<bool> {
        self.slot(tab, |slot| match slot {
            Slot::Live(t) => self.cdp.crashed(&t.session),
            Slot::Unloaded(_) => false,
        })
        .await
    }

    async fn opened_behind(&self, tab: &TabId) -> Result<bool> {
        Ok(self.behind_lock().contains(&tab.0))
    }

    async fn identified_dialog(&self, tab: &TabId) -> Result<Option<(u64, Dialog)>> {
        // An unloaded tab has no page, so no dialog.
        self.slot(tab, |slot| match slot {
            Slot::Live(t) => t
                .revision
                .dialog()
                .borrow()
                .as_ref()
                .map(|d| (d.id, d.dialog.clone())),
            Slot::Unloaded(_) => None,
        })
        .await
    }

    async fn answer_dialog(&self, id: &TabId, accept: bool, text: Option<&str>) -> Result<()> {
        self.answer_shown(id, None, accept, text).await
    }

    async fn answer_identified_dialog(
        &self,
        tab: &TabId,
        id: u64,
        accept: bool,
        text: Option<&str>,
    ) -> Result<()> {
        self.answer_shown(tab, Some(id), accept, text).await
    }

    async fn note_viewport(&self, tab: &TabId) -> Result<Screenshot> {
        let page = self.tab(tab).await?;
        let revision = page.revision.get();
        let sample = self.viewport_sample(&page).await.ok();
        let mut shot = self.screenshot(tab, &Area::Viewport).await?;
        if let Some([width, height, x, y, scale, zoom]) = sample
            && zoom == 1.0
            && shot.revision == revision
        {
            shot.geometry = Some(clast_browser_engine::CaptureGeometry {
                viewport: [width, height],
                crop: [x, y, width, height],
                scale,
            });
        }
        Ok(shot)
    }

    async fn screenshot(&self, tab: &TabId, area: &Area) -> Result<Screenshot> {
        Ok(self.capture(tab, area, false).await?.0)
    }

    async fn watch_frame(&self, tab: &TabId) -> Result<Screenshot> {
        Ok(self.capture(tab, &Area::Viewport, true).await?.0)
    }

    async fn console(&self, tab: &TabId) -> Result<Recorded<ConsoleMessage>> {
        let log = self.log(tab).await?;
        Ok(log.lock().unwrap_or_else(|e| e.into_inner()).console())
    }

    async fn network(&self, tab: &TabId) -> Result<Recorded<NetworkRequest>> {
        Ok(self.network_since(tab, None).await?.recorded)
    }

    async fn traffic_point(&self, tab: &TabId) -> Result<TrafficPoint> {
        let log = self.log(tab).await?;
        Ok(log.lock().unwrap_or_else(|e| e.into_inner()).now())
    }

    async fn network_since(&self, tab: &TabId, since: Option<TrafficPoint>) -> Result<Traffic> {
        let log = self.log(tab).await?;
        Ok(log.lock().unwrap_or_else(|e| e.into_inner()).traffic(since))
    }

    async fn brief_traffic(
        &self,
        tab: &TabId,
        credential_header: fn(&str) -> bool,
    ) -> Result<clast_browser_engine::BriefTraffic> {
        let log = self.log(tab).await?;
        Ok(log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .brief_traffic(credential_header))
    }

    async fn network_messages(
        &self,
        tab: &TabId,
        request: &str,
        since: Option<TrafficPoint>,
    ) -> Result<Messages> {
        let log = self.log(tab).await?;
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        match (log.messages(request, since), log.url_of(request)) {
            (Some(messages), _) => Ok(messages),
            (None, Some(_)) => Err(EngineError::Engine(format!(
                "{request} has no messages: it is neither a WebSocket nor an event stream"
            ))),
            (None, None) => Err(EngineError::UnknownRequest(request.to_owned())),
        }
    }

    async fn response_body(
        &self,
        tab: &TabId,
        request: &str,
        max_bytes: usize,
    ) -> Result<ResponseBody> {
        // Bodies live in the page's process; an unloaded tab has none left.
        let Some(tab) = self
            .slot(tab, |s| match s {
                Slot::Live(t) => Some(t.clone()),
                Slot::Unloaded(_) => None,
            })
            .await?
        else {
            return Err(EngineError::Engine(format!(
                "body of {request} is not available: the tab was unloaded"
            )));
        };
        // Reading bodies uses the page: idle counts from when it ends.
        let tab = self.awake(tab).await?;
        let unknown = || EngineError::UnknownRequest(request.to_owned());
        // Only ids this tab recorded: never a request of another tab.
        let url = tab
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .url_of(request)
            .ok_or_else(unknown)?;
        // The renderer holds the body, so a dialog blocks this call too.
        let sent = self.cdp.call(
            Some(&tab.session),
            "Network.getResponseBody",
            json!({ "requestId": request }),
        );
        let reply = self
            .unless_dialog(&tab, async {
                sent.await.map_err(|e| {
                    if e.message.contains("No resource with given identifier") {
                        unknown()
                    } else if e.timed_out || e.exited || e.crashed || e.stuck {
                        engine(e)
                    } else {
                        // Recorded, but still loading, too large to keep, or
                        // gone with its document.
                        EngineError::Engine(format!(
                            "body of {request} is not available: {}",
                            e.message
                        ))
                    }
                })
            })
            .await?;
        let data = str_field(&reply, "body")?;
        if reply.get("base64Encoded").and_then(Value::as_bool) == Some(true) {
            let mut bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| EngineError::Engine(format!("response body: {e}")))?;
            let truncated = bytes.len() > max_bytes;
            bytes.truncate(max_bytes);
            Ok(ResponseBody {
                url,
                content: BodyContent::Binary(bytes),
                truncated,
            })
        } else {
            let mut text = data;
            let truncated = text.len() > max_bytes;
            if truncated {
                let mut cut = max_bytes;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            Ok(ResponseBody {
                url,
                content: BodyContent::Text(text),
                truncated,
            })
        }
    }

    async fn request_details(&self, tab: &TabId, request: &str) -> Result<RequestDetails> {
        let log = self.log(tab).await?;
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        match (log.details(request), log.url_of(request)) {
            (Some(details), _) => Ok(details),
            (None, Some(_)) => Err(EngineError::Engine(format!(
                "details of {request} are no longer kept: later requests replaced them"
            ))),
            (None, None) => Err(EngineError::UnknownRequest(request.to_owned())),
        }
    }

    async fn scripts(
        &self,
        tab: &TabId,
        query: &ScriptQuery,
        until: Instant,
    ) -> Result<PageScripts> {
        let Some(tab) = self.live_tab(tab).await? else {
            return Err(EngineError::Engine(
                "the tab was unloaded, and its scripts with it: reload it first".into(),
            ));
        };
        scripts::read(self, &tab, query, until).await
    }

    async fn typed_passwords(&self, tab: &TabId) -> Result<Vec<String>> {
        Ok(held_passwords(&*self.log(tab).await?).values())
    }

    async fn trace_start(&self, tab: &TabId) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _call = tab
            .trace_call
            .try_lock()
            .map_err(|_| EngineError::Busy("a trace call is in progress on this tab".into()))?;
        // Before the trace starts: a tab can close, or this call be dropped,
        // before the reply. One that runs on this tab keeps its own.
        let mut starting = Starting {
            shared: self,
            tab: &tab.id,
            ends: !tab.tracing.load(Ordering::Relaxed),
        };
        if starting.ends {
            let tabs = self.tabs.lock().await;
            let logs = tabs.values().map(|slot| match slot {
                Slot::Live(t) => held(&t.log),
                Slot::Unloaded(p) => held(&p.log),
            });
            self.traced_lock().insert(tab.id.0.clone(), logs.collect());
        }
        // A trace is browser-wide: one that starts after its call was
        // dropped or timed out would block every other trace with no tab
        // marked as tracing. Only a start that succeeded is ended, and its
        // data stream released. The late reply comes on the reader thread.
        let (cdp, session) = (self.cdp.clone(), tab.session.clone());
        let runtime = tokio::runtime::Handle::current();
        let end_late: cdp::Late = Box::new(move |_| {
            runtime.spawn(discard_trace(cdp, session));
        });
        let revision = tab.revision.get();
        // Streamed through `IO.read` at the end instead of as events, which
        // would flood the pipe reader and the event channel all tabs share.
        let started = self
            .cdp
            .call_creating(
                Some(&tab.session),
                "Tracing.start",
                json!({
                    "transferMode": "ReturnAsStream",
                    "streamFormat": "json",
                    "traceConfig": {
                        "recordMode": "recordAsMuchAsPossible",
                        "includedCategories": TRACE_CATEGORIES,
                    },
                }),
                end_late,
            )
            .await
            .map_err(engine);
        started.map_err(|e| match e {
            // Chromium runs one trace in the whole browser.
            EngineError::Engine(m) if m.contains("already been started") => EngineError::Busy(
                "another trace is running in this browser; try again when it stops".into(),
            ),
            e => e,
        })?;
        tab.traced_from.store(revision, Ordering::Relaxed);
        starting.ends = false;
        tab.tracing.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn trace_stop(&self, tab: &TabId, out: &Path) -> Result<TraceSummary> {
        let tab = self.tab(tab).await?;
        let call = tab
            .trace_call
            .clone()
            .try_lock_owned()
            .map_err(|_| EngineError::Busy("a trace call is in progress on this tab".into()))?;
        let (this, out) = (self.0.clone(), out.to_owned());
        // Its own task: a dropped call still ends the trace, clears the
        // tab's tracing mark (or it could never be unloaded) and closes the
        // trace's data stream in the browser.
        tokio::spawn(async move {
            let _call = call;
            this.collect_trace(&tab, &out).await
        })
        .await
        .map_err(|e| EngineError::Engine(format!("trace: {e}")))?
    }

    async fn record_start(&self, tab: &TabId, out: &Path) -> Result<()> {
        let tab = self.tab(tab).await?;
        let mut slot = tab.recording.lock().await;
        if slot.is_some() {
            return Err(EngineError::Busy(
                "this tab is already recording; stop that recording first".into(),
            ));
        }
        if tab.streaming.load(Ordering::Relaxed) {
            return Err(EngineError::Busy(
                "a person is driving this tab; record it once they hand it back".into(),
            ));
        }
        let movie = movie::Movie::create(out, MAX_RECORDING)
            .map_err(|e| EngineError::Engine(format!("recording file {}: {e}", out.display())))?;
        // Routed before the screencast starts, so the first frame is kept.
        let frames = self.cdp.route(&tab.session, "Page.screencastFrame");
        let revived = self.cdp.route(&tab.session, REVIVED);
        let stop = Undo::new(&self.cdp, &tab, "Page.stopScreencast", json!({}));
        self.start_screencast(&tab, RECORDING_MAX_SIDE).await?;
        // Taken here, not when the task first runs: a busy runtime can poll
        // it after this call has replied, and the recording would then
        // count from after its start.
        let started = Instant::now();
        stop.disarm();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let pictured = Arc::<tokio::sync::Notify>::default();
        let done = tokio::spawn(record(
            self.cdp.clone(),
            tab.session.clone(),
            (frames, pictured.clone()),
            movie,
            (out.to_owned(), started),
            stopped,
        ));
        let (cdp, session) = (self.cdp.clone(), tab.session.clone());
        *slot = Some(Recorder {
            stop,
            done,
            restarts: Restarts::new(cdp, session, RECORDING_MAX_SIDE, revived),
            pictured,
        });
        Ok(())
    }

    async fn drive(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        let plain = Press::default();
        self.drive_input(tab, input, plain, false).await
    }

    async fn drive_popups(&self, tab: &TabId, input: &DriveInput) -> Result<Driven> {
        let plain = Press::default();
        self.drive_input(tab, input, plain, true).await
    }

    async fn drive_press(
        &self,
        tab: &TabId,
        input: &DriveInput,
        press: Press,
        popups: bool,
    ) -> Result<Driven> {
        self.drive_input(tab, input, press, popups).await
    }

    async fn frames(&self, tab: &TabId) -> Result<FrameStream> {
        let tab = self.tab(tab).await?;
        // Held until the screencast runs: a recording start waits for it.
        let recording = tab.recording.lock().await;
        if recording.is_some() || tab.streaming.swap(true, Ordering::Relaxed) {
            return Err(EngineError::Busy(
                "this tab's screencast is in use by a recording or another stream".into(),
            ));
        }
        // Until the stream's task takes over, a failed or dropped start
        // stops the screencast and frees the tab for another.
        let streaming = ClearOnDrop(&tab.streaming);
        let stop = Undo::new(&self.cdp, &tab, "Page.stopScreencast", json!({}));
        // Routed before the screencast starts, so the first frame is kept.
        let routed = self.cdp.route(&tab.session, "Page.screencastFrame");
        let revived = self.cdp.route(&tab.session, REVIVED);
        self.start_screencast(&tab, STREAM_MAX_SIDE).await?;
        drop(recording);
        stop.disarm();
        // The task clears the mark when the stream ends.
        std::mem::forget(streaming);
        let (cdp, session) = (self.cdp.clone(), tab.session.clone());
        let restarts = Restarts::new(cdp, session, STREAM_MAX_SIDE, revived);
        let (sender, frames) = tokio::sync::watch::channel(None);
        tokio::spawn(stream_frames(
            self.cdp.clone(),
            Arc::downgrade(&tab.0),
            tab.session.clone(),
            (routed, restarts),
            sender,
            (tab.restyled.clone(), tab.clips.subscribe()),
        ));
        Ok(frames)
    }

    async fn changes(&self, tab: &TabId) -> Result<Changes> {
        let tab = self.tab(tab).await?;
        let (sender, changes) = tokio::sync::watch::channel(0);
        tokio::spawn(count_changes(
            self.cdp.clone(),
            Arc::downgrade(&tab.0),
            tab.target.clone(),
            sender,
        ));
        Ok(changes)
    }

    async fn viewport(&self, tab: &TabId) -> Result<[f64; 2]> {
        let tab = self.tab(tab).await?;
        let [width, height, ..] = self.viewport_sample(&tab).await?;
        Ok([width, height])
    }

    async fn record_stop(&self, tab: &TabId) -> Result<Recording> {
        let (this, tab) = (self.0.clone(), self.tab(tab).await?);
        let mut slot = tab.recording.clone().lock_owned().await;
        let recorder = slot
            .take()
            .ok_or_else(|| EngineError::Engine("this tab is not recording".into()))?;
        // Its own task: a dropped call still stops the screencast, or the
        // tab could start no other.
        tokio::spawn(async move { this.stop_recording(&tab, recorder, slot).await })
            .await
            .map_err(|e| EngineError::Engine(format!("recording: {e}")))?
    }
}

/// What `capture` answers, or `None` once the page has `left`: Chromium
/// never answers a capture whose page was replaced, and the tab's other
/// captures and presses wait for it.
async fn unless_left<T>(left: impl Fn() -> bool, capture: impl Future<Output = T>) -> Option<T> {
    let mut capture = std::pin::pin!(capture);
    loop {
        tokio::select! {
            shot = &mut capture => return Some(shot),
            () = tokio::time::sleep(Duration::from_millis(25)) => if left() {
                return None;
            }
        }
    }
}

/// What `Page.startScreencast` takes for frames of up to `max_side`.
fn screencast(max_side: u32) -> Value {
    json!({
        "format": "jpeg",
        "quality": RECORDING_QUALITY,
        "maxWidth": max_side,
        "maxHeight": max_side,
    })
}

/// Starts `session`'s screencast anew, which sends a picture also of a page
/// that stands still. Whether it runs.
async fn restart_screencast(cdp: &Cdp, session: &str, max_side: u32) -> bool {
    let call = async |method, params| {
        let sent = cdp.call(Some(session), method, params);
        sent.await.map_err(engine)
    };
    // Chromium refuses to start one that still runs.
    let _ = call("Page.stopScreencast", json!({})).await;
    let start = || call("Page.startScreencast", screencast(max_side));
    past_swap(SCREENCAST_WAIT, start).await.is_ok()
}

/// Which screencast of its session sent `frame`: Chromium counts them.
fn cast_of(frame: &Value) -> Option<i64> {
    frame.get("sessionId")?.as_i64()
}

/// Where a stream goes on after a tab's [`Clips`].
struct PastClips {
    over: u64,
    /// The first frame of the page as it was before; null if none came.
    frame: Value,
    /// The screencast that sent it, or the last one before.
    cast: i64,
    /// When that screencast started, in seconds since 1970.
    since: f64,
    /// The tab's capture lock, until the frame is shown: an agent that takes
    /// one screenshot after the other would leave the stream none.
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// Waits until `tab` shows its page as it was before its [`Clips`], and starts
/// its screencast anew. `cast` is the one so far.
async fn past_clips(
    cdp: &Cdp,
    tab: &Tab,
    clips: &mut tokio::sync::watch::Receiver<Clips>,
    frames: &mut Routed,
    mut cast: i64,
) -> PastClips {
    let turn = loop {
        let turn = Arc::clone(&tab.capture).lock_owned().await;
        let mut shown = tab.revision.dialog();
        let back = tokio::select! {
            biased;
            _ = blocked(&mut shown) => false,
            _ = clips.wait_for(|clips| clips.open == 0) => true,
            () = tokio::time::sleep(CLIP_TURN) => false,
        };
        if back {
            tokio::select! {
                biased;
                _ = blocked(&mut shown) => {}
                () = tab.leave_clips(cdp) => break turn,
            }
        }
        // A page that hangs or has a dialog keeps nobody else waiting.
        drop(turn);
        let _ = shown.wait_for(Option::is_none).await;
        let _ = clips.wait_for(|clips| clips.open == 0).await;
    };
    let over = clips.borrow_and_update().over;
    let mut turn = Some(turn);
    let (mut frame, mut since) = (Value::Null, 0.0);
    // Chromium numbers a frame when it sends it, so one from before can come
    // with the next number. The time it was painted tells; in case the clocks
    // disagree, the third is taken as it is.
    for last in [false, false, true] {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        since = now.unwrap_or_default().as_secs_f64();
        if !restart_screencast(cdp, &tab.session, STREAM_MAX_SIDE).await {
            // The page is on its way to another renderer.
            turn = None;
            continue;
        }
        let next = async {
            while let Some(frame) = frames.rx.recv().await {
                ack_frame(cdp, &tab.session, &frame);
                if cast_of(&frame).is_some_and(|of| of > cast) {
                    return frame;
                }
            }
            Value::Null
        };
        let next = tokio::time::timeout(CLIP_TURN, next).await;
        frame = next.unwrap_or_default();
        cast = cast_of(&frame).unwrap_or(cast);
        if last || !painted_before(&frame, since) {
            break;
        }
    }
    PastClips {
        over,
        frame,
        cast,
        since,
        turn,
    }
}

/// Whether `frame` was painted before `time`, in seconds since 1970.
fn painted_before(frame: &Value, time: f64) -> bool {
    let painted = frame.pointer("/metadata/timestamp").and_then(Value::as_f64);
    painted.is_some_and(|at| at < time)
}

/// Chromium sends the next frame only after this.
fn ack_frame(cdp: &Cdp, session: &str, frame: &Value) {
    if let Some(id) = cast_of(frame) {
        let id = json!({ "sessionId": id });
        cdp.send_and_forget(Some(session), "Page.screencastFrameAck", id);
    }
}

/// The event that a crashed page has a renderer again.
const REVIVED: &str = "Inspector.targetReloadedAfterCrash";

/// Starts a session's screencast again each time its page is [`REVIVED`],
/// until dropped. One that started while the page had no renderer can miss
/// the picture the new one paints, and a page that stands still paints no
/// other (#641).
struct Restarts(tokio::task::JoinHandle<()>);

impl Restarts {
    fn new(cdp: Arc<Cdp>, session: String, max_side: u32, mut revived: Routed) -> Self {
        Self(tokio::spawn(async move {
            while revived.rx.recv().await.is_some() {
                restart_screencast(&cdp, &session, max_side).await;
            }
        }))
    }

    /// Returns once no restart can follow the caller's own stop.
    async fn end(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for Restarts {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Hands screencast frames to `sender`, the newest replacing any unread,
/// until the receiver is dropped or the tab is gone; then stops the
/// screencast. Each frame is acknowledged once taken: Chromium sends the
/// next only after that.
async fn stream_frames(
    cdp: Arc<Cdp>,
    tab: Weak<Tab>,
    session: String,
    (mut routed, restarts): (Routed, Restarts),
    sender: tokio::sync::watch::Sender<Option<StreamFrame>>,
    (restyled, mut clips): (
        Arc<tokio::sync::Notify>,
        tokio::sync::watch::Receiver<Clips>,
    ),
) {
    let ack = |frame: &Value| ack_frame(&cdp, &session, frame);
    // The screencast stays at CSS size whatever the tab's density, so at a
    // density other than 1 each frame is taken as a screenshot instead,
    // which has it. That screenshot makes Chromium paint, so the stream
    // would capture itself forever on a page that does not change: after a
    // capture that matches the last, the next waits longer each time (up to
    // a second), the paint the capture causes is skipped, and input or a
    // later frame ends the wait. A new capture is checked again too:
    // Chromium can send no frame for a scroll right after it (#259), which
    // left the old picture. While the person's button is down the
    // screencast's frames stay: a screenshot taken during an HTML5 drag
    // left the page's pointer events dead after the drop.
    let (mut last, mut unchanged, mut known) = (Vec::new(), 0u32, None);
    let mut settled = tokio::time::Instant::now();
    // After an override ends: its CSS size, until a frame shows it again
    // or the wait runs out (the viewport may have changed meanwhile).
    let (mut was_scaled, mut unscaling) = (None::<Scaled>, None);
    // When the newest frame used was painted. Chromium encodes up to three
    // frames at once and sends each when it is done, so an older frame can
    // arrive after a newer one: it never replaces it. The first of the next
    // screencast can have an earlier time and is newer. A frame without the
    // time is not ordered.
    let painted_at = |frame: &Value| {
        let at = frame.pointer("/metadata/monotonicTimestamp")?.as_f64()?;
        Some((cast_of(frame)?, at))
    };
    let older = |frame: &Value, than: Option<(i64, f64)>| matches!((painted_at(frame), than), (Some(at), Some(than)) if at < than);
    let mut painted = None;
    let mut cast = 0;
    // A screenshot at the view's new size ([`Tab::resized`]), until taken.
    let mut owed: Option<Scaled> = None;
    // The CSS size `last` was sent with. A resize during a screenshot gives
    // the new picture the old size: the same picture at its own size is news.
    let mut last_css = None;
    // Also past those from before it: its first picture can be an old one too.
    let mut over = 0;
    let mut late = None;
    loop {
        let clipped = clips.borrow_and_update().open > 0;
        let recheck = settled + Duration::from_millis(40 * u64::from(unchanged.clamp(1, 25)));
        // A frame, a change of density or button that may bring none, or
        // the wait after a capture running out.
        let mut frame = tokio::select! {
            frame = routed.rx.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
            changed = clips.changed() => match changed {
                Ok(()) => Value::Null,
                Err(_) => break,
            },
            () = restyled.notified() => Value::Null,
            () = tokio::time::sleep_until(recheck),
                if !clipped && (owed.is_some() || !last.is_empty()) => Value::Null,
            () = sender.closed() => break,
        };
        let Some(live) = tab.upgrade() else { break };
        let mut revision = live.revision.get();
        ack(&frame);
        // The newest frame is the one to use, not an older one behind it.
        while let Ok(next) = routed.rx.try_recv() {
            ack(&next);
            if frame.is_null() || !older(&next, painted_at(&frame)) {
                frame = next;
            }
        }
        cast = cast_of(&frame).map_or(cast, |of| cast.max(of));
        // Read after the frame arrived: nothing moves before a clip is open.
        let clipped = *clips.borrow_and_update();
        let mut turn = None;
        if clipped.open > 0 || clipped.over != over {
            let past = tokio::select! {
                past = past_clips(&cdp, &live, &mut clips, &mut routed, cast) => past,
                () = sender.closed() => break,
            };
            revision = live.revision.get();
            (over, cast, frame) = (past.over, past.cast, past.frame);
            let before = cast - i64::from(!frame.is_null());
            painted = Some((before, f64::INFINITY));
            // It is no echo of an earlier picture.
            unchanged = 0;
            // Its first frame can still come, and one from before it too.
            late = frame.is_null().then_some(past.since);
            turn = past.turn;
        }
        if late.is_some_and(|since| painted_before(&frame, since)) {
            frame = Value::Null;
        }
        // Read after the frame arrived: an override is published before it
        // is sent, so a frame it painted is never taken as unscaled.
        let (scaled, resized) = {
            let scaled = live.scaled.lock().unwrap_or_else(|e| e.into_inner());
            let resized = live
                .resized
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            (*scaled, resized)
        };
        owed = if scaled.is_none() {
            resized.or(owed)
        } else {
            None
        };
        // An older frame is no frame: a wakeup it came with (a release, a
        // density change) still gets its capture.
        if older(&frame, painted) {
            frame = Value::Null;
        }
        // No capture follows for it while the person's button is down.
        let echo = unchanged > 0 && settled.elapsed() < SELF_PAINT;
        if echo && !frame.is_null() && !live.pressed.load(Ordering::Relaxed) {
            continue;
        }
        // Under an override the screencast's size is in device pixels, and
        // a screenshot can change it for a frame or two: the CSS size is
        // the one the override was set for.
        // A frame the override painted can still arrive after it ended,
        // with its device size: it is dropped while that size differs.
        if let Some(resized) = owed {
            known = Some(resized.css);
            unscaling = Some((resized.css, tokio::time::Instant::now() + UNSCALE_WAIT));
        } else if let (Some(was), None) = (was_scaled, scaled) {
            unscaling = Some((was.css, tokio::time::Instant::now() + UNSCALE_WAIT));
        }
        was_scaled = scaled;
        let size = |key| frame.pointer(&format!("/metadata/{key}"))?.as_f64();
        // The frame's picture, decoded once for its size and for sending.
        let mut decoded = None;
        if let (None, Some(width), Some(height)) =
            (scaled, size("deviceWidth"), size("deviceHeight"))
        {
            decoded = decode_frame(&frame);
            let picture = decoded
                .as_deref()
                .and_then(movie::jpeg_size)
                .map(|(w, h)| [f64::from(w), f64::from(h)]);
            // Such a frame can also give the CSS size while its picture is
            // still twice as wide (#314): a picture wider than its device
            // size was painted at a density above 1.
            let denser = picture.is_some_and(|[w, _]| w > width);
            // Or while its picture keeps the shape of the size before: after
            // a reset the 393 by 852 phone came as 277 by 600 at 800 by 600
            // (#574). It would replace the capture at the new size, and a
            // page that does not change sends no other frame. A picture off
            // by more than a pixel of rounding is such a leftover.
            let misshapen =
                picture.is_some_and(|[w, h]| (w * height - h * width).abs() > width.max(height));
            let still_scaled = unscaling.is_some_and(|(css, until)| {
                tokio::time::Instant::now() < until && (css != [width, height] || denser)
            });
            if misshapen || still_scaled {
                if owed.is_none() {
                    continue;
                }
                frame = Value::Null;
                decoded = None;
            } else {
                if owed.is_none() {
                    unscaling = None;
                }
                known = Some([width, height]);
            }
        } else if owed.is_some() {
            frame = Value::Null;
        }
        painted = painted_at(&frame).or(painted);
        let css = scaled.map(|scaled| scaled.css).or(known);
        let mut resize_waits_for_release = false;
        let shot = match scaled.or(owed) {
            Some(Scaled { scale, css }) => {
                // Held, so a press waits for a capture already running. A page
                // that never paints answers none, and the tab's next stream
                // waits for the end of this one.
                let capturing = match turn.take() {
                    Some(turn) => turn,
                    None => tokio::select! {
                        turn = Arc::clone(&live.capture).lock_owned() => turn,
                        () = sender.closed() => break,
                    },
                };
                // The page may have changed during the wait.
                let captured = live.revision.get();
                // A density change that went first decides again.
                let current = *live.scaled.lock().unwrap_or_else(|e| e.into_inner());
                let pressed = live.pressed.load(Ordering::Relaxed);
                resize_waits_for_release = pressed && current == scaled && owed.is_some();
                let clipped = clips.borrow().open > 0;
                match pressed || clipped || current != scaled {
                    true => None,
                    // The capture runs on, holding the lock, until the
                    // browser answers, even when the stream stops waiting
                    // for it: a press started meanwhile would race it.
                    false => {
                        live.captured.store(true, Ordering::Relaxed);
                        let (cdp, session) = (cdp.clone(), session.clone());
                        let (done, shot) = tokio::sync::oneshot::channel();
                        let tab = tab.clone();
                        tokio::spawn(async move {
                            let left = || {
                                tab.upgrade()
                                    .is_none_or(|tab| tab.revision.get() != captured)
                            };
                            let shot = scaled_shot(&cdp, &session, css, scale);
                            let shot = unless_left(left, shot).await.flatten();
                            drop(capturing);
                            let _ = done.send(shot);
                        });
                        if let Some(resized) = owed {
                            // A blank page may paint only once after reset. A
                            // slow or stale image does not satisfy this resize.
                            let shot = tokio::select! {
                                shot = shot => shot,
                                () = sender.closed() => break,
                            };
                            shot.ok().flatten().filter(|jpeg| {
                                let fit =
                                    f64::from(STREAM_MAX_SIDE) / resized.css[0].max(resized.css[1]);
                                let size = resized.css.map(|side| side * resized.scale.min(fit));
                                movie::jpeg_size(jpeg).is_some_and(|(width, height)| {
                                    (f64::from(width) - size[0]).abs() <= 1.0
                                        && (f64::from(height) - size[1]).abs() <= 1.0
                                })
                            })
                        } else {
                            tokio::time::timeout(SHOT_BUDGET, shot)
                                .await
                                .ok()
                                .and_then(|shot| shot.ok())
                                .flatten()
                        }
                    }
                }
            }
            _ => None,
        };
        match &shot {
            Some(shot) if *shot == last && css == last_css => {
                unchanged += 1;
                settled = tokio::time::Instant::now();
            }
            Some(shot) => {
                last.clone_from(shot);
                last_css = css;
                unchanged = 0;
                settled = tokio::time::Instant::now();
            }
            // The next capture is news: it replaces this frame's size.
            None => {
                unchanged = 0;
                last.clear();
                settled = tokio::time::Instant::now();
            }
        }
        if shot.is_some() {
            owed = None;
        }
        if unchanged > 0 || (owed.is_some() && !resize_waits_for_release) {
            continue;
        }
        let jpeg = shot.or(decoded).or_else(|| decode_frame(&frame));
        // A frame of a density that has ended meanwhile is not sent (#314):
        // the change's own wakeup takes the next. Held while sending, so a
        // change returns either before this check or after the frame went.
        let current = live.scaled.lock().unwrap_or_else(|e| e.into_inner());
        if *current != scaled {
            continue;
        }
        if let (Some(jpeg), Some(css_size)) = (jpeg, css) {
            sender.send_replace(Some(StreamFrame {
                jpeg,
                css_size,
                revision,
            }));
        }
    }
    drop(routed);
    restarts.end().await;
    if let Some(tab) = tab.upgrade() {
        let _ = cdp
            .call(Some(&session), "Page.stopScreencast", json!({}))
            .await;
        tab.streaming.store(false, Ordering::Relaxed);
    }
}

/// Raises `sender` each time `target` looks different, until the receiver is
/// dropped or the tab is gone.
///
/// The frames come from a session of its own: Chromium runs one screencast
/// per session, so the tab's stays free for a recording or a driven stream.
/// A page that paints nothing sends none. Each screenshot of the tab, anyone's,
/// makes it paint and send the same picture again: that is no change, or a
/// watcher that captures on a change would never stop.
async fn count_changes(
    cdp: Arc<Cdp>,
    tab: Weak<Tab>,
    target: String,
    sender: tokio::sync::watch::Sender<u64>,
) {
    let attach = json!({ "targetId": target, "flatten": true });
    let Ok(attached) = cdp.call(None, "Target.attachToTarget", attach).await else {
        return;
    };
    let Ok(session) = str_field(&attached, "sessionId") else {
        return;
    };
    // Routed before the screencast starts, so the first frame is kept.
    let mut routed = cdp.route(&session, "Page.screencastFrame");
    let params = screencast(STREAM_MAX_SIDE);
    let started = cdp.call(Some(&session), "Page.startScreencast", params);
    if started.await.is_ok() {
        let mut last = None;
        loop {
            let frame = tokio::select! {
                Some(frame) = routed.rx.recv() => frame,
                () = sender.closed() => break,
                // No frame says that the tab was unloaded.
                () = tokio::time::sleep(Duration::from_secs(1)) => match tab.strong_count() {
                    0 => break,
                    _ => continue,
                },
            };
            let data = frame.get("data").and_then(Value::as_str);
            if data != last.as_deref() {
                last = data.map(str::to_owned);
                sender.send_modify(|changes| *changes += 1);
            }
            if let Some(id) = frame.get("sessionId").and_then(Value::as_i64) {
                cdp.send_and_forget(
                    Some(&session),
                    "Page.screencastFrameAck",
                    json!({ "sessionId": id }),
                );
            }
        }
    }
    let detach = json!({ "sessionId": session });
    let _ = cdp.call(None, "Target.detachFromTarget", detach).await;
}

/// How soon after a capture that showed nothing new a screencast frame is
/// taken for the paint the capture itself caused.
const SELF_PAINT: Duration = Duration::from_millis(150);

/// Longest the scaled stream waits for a screenshot: a slow one is skipped
/// and its frame falls back to the screencast's. The capture itself still
/// holds the tab's capture lock until the browser answers.
const SHOT_BUDGET: Duration = Duration::from_millis(300);

/// Longest a tab waits for the answer to a clipped screenshot that a dialog
/// cut short: a person can leave the dialog open for as long as they like.
const CLIP_ANSWER: Duration = Duration::from_secs(24 * 60 * 60);

/// Longest a stream keeps an agent's next screenshot waiting after one that
/// moved the page, for each step of [`past_clips`].
const CLIP_TURN: Duration = Duration::from_millis(500);

/// How long a view takes at most to show what its page has painted, where
/// nothing can tell.
const PRESSED_CLIP_WAIT: Duration = Duration::from_millis(100);

/// Longest input to a point waits for a frame of a page that hangs. Longer
/// than [`Shared::until_frame`] gives one that paints nothing.
const FRAME_WAIT: Duration = Duration::from_millis(400);

/// Longest a release or a move waits for a screenshot.
const RELEASE_WAIT: Duration = Duration::from_millis(500);

/// Longest the stream drops frames of another size after an override
/// ended ([`stream_frames`]).
const UNSCALE_WAIT: Duration = Duration::from_secs(1);

/// The viewport of `css` size as a JPEG at the tab's device scale `scale`,
/// shrunk to fit [`STREAM_MAX_SIDE`]; `None` when the page cannot be
/// captured now (a dialog, a page between documents): the frame is skipped.
async fn scaled_shot(cdp: &Cdp, session: &str, css: [f64; 2], scale: f64) -> Option<Vec<u8>> {
    let longest = css[0].max(css[1]) * scale;
    let mut params = json!({ "format": "jpeg", "quality": RECORDING_QUALITY });
    if longest > f64::from(STREAM_MAX_SIDE) {
        // A clip is in document coordinates: it starts at the viewport's
        // own corner, which a scrolled page has moved.
        let metrics = cdp
            .call(Some(session), "Page.getLayoutMetrics", json!({}))
            .await
            .ok()?;
        let at = |axis: &str| {
            let pointer = format!("/cssVisualViewport/{axis}");
            metrics.pointer(&pointer).and_then(Value::as_f64)
        };
        let clip = json!({
            "x": at("pageX")?, "y": at("pageY")?, "width": css[0], "height": css[1],
            "scale": f64::from(STREAM_MAX_SIDE) / longest,
        });
        params["clip"] = clip;
    }
    let shot = cdp
        .call(Some(session), "Page.captureScreenshot", params)
        .await
        .ok()?;
    let data = shot.get("data")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

/// The JPEG a screencast frame carries.
fn decode_frame(frame: &Value) -> Option<Vec<u8>> {
    let data = frame.get("data")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

/// Writes screencast frames into `movie` until `stop` fires, then finishes
/// it as `file`. A `stop` dropped unsent, with its closed tab, discards the
/// movie: the tab's abort can come too late to keep it from finishing. Each
/// frame is acknowledged first: Chromium sends the next one only after that,
/// which bounds what waits in memory. The recording counts from when the
/// screencast started.
async fn record(
    cdp: Arc<Cdp>,
    session: String,
    (mut frames, pictured): (Routed, Arc<tokio::sync::Notify>),
    mut movie: movie::Movie,
    (file, start): (std::path::PathBuf, Instant),
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> Result<Recording> {
    let failed = |e: std::io::Error| EngineError::Engine(format!("recording: {e}"));
    loop {
        let frame = tokio::select! {
            // Frames already queued are kept before the stop is seen.
            biased;
            Some(frame) = frames.rx.recv() => frame,
            stopped = &mut stop => match stopped {
                Ok(()) => break,
                Err(_) => return Err(EngineError::Engine("recording: the tab closed".into())),
            },
        };
        let at = start.elapsed();
        if let Some(id) = frame.get("sessionId").and_then(Value::as_i64) {
            let _ = cdp
                .call(
                    Some(&session),
                    "Page.screencastFrameAck",
                    json!({ "sessionId": id }),
                )
                .await;
        }
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(str_field(&frame, "data")?)
            .map_err(|e| EngineError::Engine(format!("screencast frame: {e}")))?;
        movie.push(&jpeg, at).map_err(failed)?;
        pictured.notify_one();
    }
    let end = start.elapsed();
    let finished = tokio::task::spawn_blocking(move || movie.finish(end))
        .await
        .map_err(|e| EngineError::Engine(format!("recording: {e}")))?
        .map_err(failed)?;
    Ok(Recording {
        duration_ms: finished.duration_ms,
        frames: finished.frames,
        truncated: finished.truncated,
        file,
    })
}

/// Center of the part of a CDP quad `[x1,y1,…,x4,y4]` (viewport CSS
/// pixels) that lies inside the viewport `(width, height)`: an element
/// wider than the viewport has its full center off-screen. `None` when
/// nothing of it is visible. The hit check then confirms the point.
fn visible_center(quad: &Value, (width, height): (f64, f64)) -> Option<(f64, f64)> {
    let (left, top, right, bottom) = bounds(quad)?;
    let (left, top) = (left.max(0.0), top.max(0.0));
    let (right, bottom) = (right.min(width), bottom.min(height));
    (right - left > 1.0 && bottom - top > 1.0).then(|| ((left + right) / 2.0, (top + bottom) / 2.0))
}

/// Bounding rectangle `(left, top, right, bottom)` of a CDP quad
/// `[x1,y1,…,x4,y4]`.
fn bounds(quad: &Value) -> Option<(f64, f64, f64, f64)> {
    let q: Vec<f64> = quad.as_array()?.iter().filter_map(Value::as_f64).collect();
    if q.len() != 8 {
        return None;
    }
    let xs = [q[0], q[2], q[4], q[6]];
    let ys = [q[1], q[3], q[5], q[7]];
    Some((
        xs.iter().copied().fold(f64::MAX, f64::min),
        ys.iter().copied().fold(f64::MAX, f64::min),
        xs.iter().copied().fold(f64::MIN, f64::max),
        ys.iter().copied().fold(f64::MIN, f64::max),
    ))
}

/// Maps the hit check's answer to a result: `want` means go on.
fn verdict(r: &str, got: &str, want: &str) -> Result<()> {
    match got {
        g if g == want => Ok(()),
        "detached" => Err(EngineError::StaleRef(r.to_owned())),
        "covered" => Err(EngineError::NotInteractable(
            r.to_owned(),
            "the pointer hits another element".into(),
        )),
        other => Err(EngineError::NotInteractable(
            r.to_owned(),
            format!("click not delivered to the element ({other})"),
        )),
    }
}

/// `element` for work in the page's own coordinates, which an element
/// inside a frame does not have.
fn in_page(r: &str, element: Element) -> Result<Element> {
    match element.frame {
        None => Ok(element),
        Some(_) => Err(EngineError::NotInteractable(
            r.to_owned(),
            "it is inside a frame, where this does not work yet".into(),
        )),
    }
}

/// A node removed from its document is a stale ref, not an engine fault.
fn element_error(r: &str, e: CdpError) -> EngineError {
    if e.timed_out || e.exited || e.crashed || e.stuck {
        engine(e)
    } else if e.message.contains("No node") || e.message.contains("node with given id") {
        EngineError::StaleRef(r.to_owned())
    } else {
        EngineError::NotInteractable(r.to_owned(), e.message)
    }
}

/// A page that stops answering (a script in an endless loop) is a typed
/// timeout; the client can open another tab.
fn engine(e: CdpError) -> EngineError {
    if e.exited {
        EngineError::Crashed(e.message)
    } else if e.crashed {
        EngineError::PageCrashed
    } else if e.timed_out || e.stuck {
        EngineError::Timeout(e.message)
    } else {
        EngineError::Engine(e.message)
    }
}

/// Writes a new file only this user can read, whole or not at all: it is
/// written beside `path` and renamed into place.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use clast_browser_os::files::Private as _;
    use std::io::Write as _;
    let partial = path.with_extension("partial");
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .private()
        .open(&partial)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&partial, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

/// No call holds the tab (calls keep their own reference while they run),
/// none has needed its page for `idle`, no trace, recording or frame stream
/// runs in it, and no key is held down in it nor dialog open: unloading
/// would drop them.
fn unused(tab: &Arc<Tab>, idle: Duration) -> bool {
    unused_but(tab, idle, 0)
}

/// [`unused`], with `others` references besides the registry's held by
/// the caller.
fn unused_but(tab: &Arc<Tab>, idle: Duration, others: usize) -> bool {
    Arc::strong_count(tab) == 1 + others
        && lock_held(tab).is_empty()
        // Its release would go to the page that comes back.
        && tab.pick_pressed.load(Ordering::Relaxed) == 0
        && tab.idle_for(Instant::now()) >= idle
        && !tab.tracing.load(Ordering::Relaxed)
        && !tab.streaming.load(Ordering::Relaxed)
        && tab.recording.try_lock().is_ok_and(|r| r.is_none())
        // One whose page did not come back unloads: a call then tries again.
        && (tab.returning.borrow().as_ref()).is_none_or(|now| now.ended)
        && tab.revision.dialog().borrow().is_none()
}

/// `t12` → 12, for listing tabs in the order they were opened.
fn tab_number(id: &str) -> u64 {
    id.get(1..).and_then(|n| n.parse().ok()).unwrap_or(u64::MAX)
}

fn str_field(v: &Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| EngineError::Engine(format!("CDP reply without {key}")))
}

#[cfg(test)]
#[path = "../../../tests/support/file_url.rs"]
mod file_url;

#[cfg(test)]
mod tests {
    use super::*;
    use clast_browser_engine::{OverlayItem, Script};

    /// #608: renderers of a stalled machine swap late.
    #[tokio::test(start_paused = true)]
    async fn a_screencast_start_waits_out_a_slow_renderer_swap() {
        let start = async |swap: Duration, end: &str| {
            let began = tokio::time::Instant::now();
            let sent = || async {
                Err::<(), _>(EngineError::Engine(if began.elapsed() < swap {
                    "Not attached to an active page".into()
                } else {
                    end.to_owned()
                }))
            };
            let reply = past_swap(SCREENCAST_WAIT, sent).await.unwrap_err();
            (reply.to_string(), began.elapsed())
        };
        let slow = Duration::from_secs(3);
        let (reply, took) = start(slow, "swapped").await;
        assert_eq!(reply, "engine: swapped", "another answer ends the wait");
        assert!(took >= slow && took < slow + Duration::from_millis(50));

        let (reply, took) = start(Duration::MAX, "").await;
        assert_eq!(reply, "engine: Not attached to an active page");
        assert!(took >= SCREENCAST_WAIT && took < SCREENCAST_WAIT + Duration::from_millis(50));
    }

    #[tokio::test]
    async fn feature_overlays_follow_positioned_targets_outside_a_static_clipper() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<!doctype html><div style='overflow:hidden;width:40px;height:40px'>\
                 <button id='fixed' style='position:fixed;left:120px'>Fixed</button>\
                 <button id='absolute' style='position:absolute;left:120px'>Absolute</button>\
                 <button id='clipped' style='margin-left:120px'>Clipped</button></div>\
                 <div style='transform:translateX(10px);overflow:hidden;width:40px;height:40px'>\
                 <button id='trapped' style='position:fixed;left:120px'>Trapped</button></div>",
            ))
            .await
            .unwrap();
        let mut items = Vec::new();
        for selector in ["#fixed", "#absolute", "#clipped", "#trapped"] {
            items.push(OverlayItem {
                r#ref: context.locate(&tab, selector).await.unwrap().unwrap().r#ref,
                badge: None,
                outline: true,
            });
        }
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let placement = context
            .set_overlay(&tab, "reporter", revision, &items)
            .await
            .unwrap();
        assert_eq!(
            placement.drawn,
            [items[0].r#ref.as_str(), items[1].r#ref.as_str()]
        );
        assert_eq!(
            placement.hidden,
            [items[2].r#ref.as_str(), items[3].r#ref.as_str()]
        );
    }

    #[tokio::test]
    async fn feature_overlays_rise_above_dialogs_without_intercepting_input() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<!doctype html><dialog id='first'><button>Confirm</button></dialog>\
                 <dialog id='second'>Another dialog</dialog>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        context
            .in_world(&page, "document.querySelector('#first').showModal()")
            .await
            .unwrap();
        let button = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        let item = OverlayItem {
            r#ref: button,
            badge: None,
            outline: true,
        };
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let placement = context
            .set_overlay(&tab, "reporter", revision, std::slice::from_ref(&item))
            .await
            .unwrap();
        assert_eq!(placement.drawn, [item.r#ref.as_str()]);
        let inspect = context
            .in_world(&page, r#"
                (() => {
                    const {host, root} = globalThis.__clastOverlay;
                    const rect = root.firstElementChild.getBoundingClientRect();
                    const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
                    return [host.matches(':popover-open'), getComputedStyle(host).pointerEvents, hit?.textContent];
                })()
            "#)
            .await
            .unwrap();
        assert_eq!(inspect, json!([true, "none", "Confirm"]));

        context
            .in_world(
                &page,
                r#"
                globalThis.__overlayRaisedAgain = false;
                globalThis.__clastOverlay.host.addEventListener('beforetoggle', (event) => {
                    if (event.newState === 'open') globalThis.__overlayRaisedAgain = true;
                });
                document.querySelector('#second').showModal();
            "#,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while context
                .in_world(&page, "globalThis.__overlayRaisedAgain")
                .await
                .unwrap()
                != true
            {
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        })
        .await
        .expect("overlay rises again after a later dialog opens");
    }

    #[tokio::test]
    async fn feature_overlays_follow_scroll_inside_a_shadow_root() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<!doctype html><div id='host'><template shadowrootmode='open'>\
                 <div id='scroller' style='height:180px;width:200px;overflow:auto'>\
                 <button style='margin-top:100px;margin-bottom:300px'>Confirm</button>\
                 </div></template></div>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let button = context
            .locate_by(
                &tab,
                "document.querySelector('#host').shadowRoot.querySelector('button')",
                None,
                || EngineError::InvalidSelector("shadow button".into()),
            )
            .await
            .unwrap()
            .located()
            .unwrap()
            .r#ref;
        let item = OverlayItem {
            r#ref: button,
            badge: None,
            outline: true,
        };
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let placement = context
            .set_overlay(&tab, "reporter", revision, std::slice::from_ref(&item))
            .await
            .unwrap();
        assert_eq!(placement.drawn, [item.r#ref.as_str()]);
        let world = context.isolated_world(&page).await.unwrap();
        // Let the first draw settle before scrolling so its scheduled frame
        // cannot account for the movement.
        context.call(&page, "Runtime.evaluate", json!({
            "contextId": world,
            "expression": "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))",
            "awaitPromise": true
        })).await.unwrap();
        let marker = "globalThis.__clastOverlay.root.firstElementChild.getBoundingClientRect().top";
        let before = context.in_world(&page, marker).await.unwrap();
        let moved = context
            .in_world(
                &page,
                r#"
            const scroller = document.querySelector('#host').shadowRoot.querySelector('#scroller');
            scroller.scrollTop = 55;
            scroller.querySelector('button').getBoundingClientRect().top
        "#,
            )
            .await
            .unwrap();
        assert_ne!(before, moved);
        tokio::time::timeout(Duration::from_secs(2), async {
            while context.in_world(&page, marker).await.unwrap() != moved {
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        })
        .await
        .expect("the mark follows the shadow scroller");
    }

    #[tokio::test]
    async fn feature_overlays_follow_a_script_animation_started_after_they_settle() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<!doctype html><button style='margin:40px'>Confirm</button>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let item = OverlayItem {
            r#ref: context.locate(&tab, "button").await.unwrap().unwrap().r#ref,
            badge: None,
            outline: true,
        };
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let placement = context
            .set_overlay(&tab, "reporter", revision, std::slice::from_ref(&item))
            .await
            .unwrap();
        assert_eq!(placement.drawn, [item.r#ref.as_str()]);
        // Past the first frames, so only the idle sweep can notice the move:
        // a script animation fires no event and changes no size.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let marker =
            "globalThis.__clastOverlay.root.firstElementChild.getBoundingClientRect().left";
        let before = context.in_world(&page, marker).await.unwrap();
        let moved = context
            .in_world(
                &page,
                r#"
            const button = document.querySelector('button');
            button.animate([{transform: 'translateX(0)'}, {transform: 'translateX(120px)'}],
                {duration: 1, fill: 'forwards'}).finish();
            button.getBoundingClientRect().left
        "#,
            )
            .await
            .unwrap();
        assert_ne!(before, moved);
        tokio::time::timeout(Duration::from_secs(3), async {
            while context.in_world(&page, marker).await.unwrap() != moved {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the mark follows the finished script animation");
    }

    #[tokio::test]
    async fn feature_overlays_draw_separate_layers_and_end_on_navigation() {
        use clast_browser_engine::OverlayPlacement;

        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some("data:text/html,<button id='first'>One</button> <button id='second'>Two</button><button style='display:none' id='hidden'>Hidden</button>"))
            .await
            .unwrap();
        let first = context.locate(&tab, "#first").await.unwrap().unwrap().r#ref;
        let second = context
            .locate(&tab, "#second")
            .await
            .unwrap()
            .unwrap()
            .r#ref;
        let hidden = context
            .locate(&tab, "#hidden")
            .await
            .unwrap()
            .unwrap()
            .r#ref;
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let page = context.tab(&tab).await.unwrap();
        let read = async || {
            context
                .in_world(
                    &page,
                    r#"
                Array.from(globalThis.__clastOverlay?.root.children ?? [], (box) => [
                    box.textContent, box.style.borderTopWidth, box.hidden,
                    box.getBoundingClientRect().left
                ])
            "#,
                )
                .await
                .unwrap()
        };
        let label = "<b>One</b>";
        let item = OverlayItem {
            r#ref: first.clone(),
            badge: Some(label.into()),
            outline: true,
        };
        let hidden_item = OverlayItem {
            r#ref: hidden.clone(),
            ..item.clone()
        };
        let missing = OverlayItem {
            r#ref: "e9999".into(),
            ..item.clone()
        };
        let placement = context
            .set_overlay(
                &tab,
                "reporter",
                revision,
                &[item.clone(), hidden_item, missing],
            )
            .await
            .unwrap();
        assert_eq!(
            placement,
            OverlayPlacement {
                drawn: vec![first],
                hidden: vec![hidden],
                missing: vec!["e9999".into()]
            }
        );
        let left =
            |id: &str| format!("document.querySelector('{id}').getBoundingClientRect().left");
        let first_x = context.in_world(&page, &left("#first")).await.unwrap();
        let second_x = context.in_world(&page, &left("#second")).await.unwrap();
        assert_eq!(read().await[0], json!([label, "2px", false, first_x]));
        assert_eq!(read().await[1][2], true);
        let placement = context
            .set_overlay(
                &tab,
                "review",
                revision,
                &[OverlayItem {
                    r#ref: second.clone(),
                    badge: Some("Two".into()),
                    outline: false,
                }],
            )
            .await
            .unwrap();
        assert_eq!(placement.drawn, [second]);
        assert_eq!(read().await[0], json!([label, "2px", false, first_x]));
        assert_eq!(read().await[2], json!(["Two", "", false, second_x]));
        let moved = context.in_world(&page, "document.querySelector('#first').style.transform = 'translateX(40px)'; document.querySelector('#first').getBoundingClientRect().left").await.unwrap();
        assert_ne!(moved, first_x);
        tokio::time::timeout(Duration::from_secs(2), async {
            while read().await[0][3] != moved {
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        })
        .await
        .expect("the first outline follows its element's layout");
        context.clear_overlay(&tab, "reporter").await.unwrap();
        assert_eq!(read().await, json!([["Two", "", false, second_x]]));
        assert_eq!(
            context
                .in_world(
                    &page,
                    "document.documentElement.replaceChildren(document.head, document.body); \
                     globalThis.__clastOverlay.host.isConnected",
                )
                .await
                .unwrap(),
            false
        );
        assert_eq!(
            context
                .set_overlay(&tab, "reporter", revision, std::slice::from_ref(&item))
                .await
                .unwrap()
                .drawn,
            [item.r#ref.as_str()]
        );
        assert_eq!(
            context
                .in_world(&page, "globalThis.__clastOverlay.host.isConnected")
                .await
                .unwrap(),
            true
        );
        assert_eq!(read().await, json!([[label, "2px", false, moved]]));
        context
            .navigate(&tab, "data:text/html,<button>New page</button>")
            .await
            .unwrap();
        assert_eq!(read().await, json!([]));
        assert!(matches!(
            context
                .set_overlay(&tab, "reporter", revision, &[item])
                .await,
            Err(EngineError::StaleRevision(_))
        ));
    }

    #[tokio::test]
    async fn a_feature_overlay_clears_after_the_cached_world_was_dropped() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some("data:text/html,<button>One</button>"))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        context.clear_overlay(&tab, "reporter").await.unwrap();
        assert!(
            page.world.lock().await.is_none(),
            "nothing was drawn, so the page is not asked"
        );

        let found = context.locate(&tab, "button").await.unwrap().unwrap();
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let item = OverlayItem {
            r#ref: found.r#ref,
            badge: Some("One".into()),
            outline: false,
        };
        let drawn = "globalThis.__clastOverlay?.layers.has('reporter') ?? false";
        for dialog in [false, true] {
            context
                .set_overlay(&tab, "reporter", revision, std::slice::from_ref(&item))
                .await
                .unwrap();
            assert_eq!(context.in_world(&page, drawn).await.unwrap(), true);
            // As after a failed read elsewhere: the drawing stays.
            context.forget_world(&page).await;
            if dialog {
                context.cdp.send_and_forget(
                    Some(&page.session),
                    "Runtime.evaluate",
                    json!({ "expression": "alert('wait')" }),
                );
                until_dialog(&context, &tab).await;
            }
            context.clear_overlay(&tab, "reporter").await.unwrap();
            if dialog {
                context.answer_dialog(&tab, true, None).await.unwrap();
            }
            assert_eq!(
                context.in_world(&page, drawn).await.unwrap(),
                false,
                "dialog: {dialog}"
            );
        }
    }

    #[tokio::test]
    async fn note_badges_leave_the_text_they_mark_readable_and_never_meet() {
        use clast_browser_engine::MarkerTarget;

        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<style>body{margin:0}a,input{position:absolute}</style>\
                 <a href='/top' style='left:0;top:0'>At the top</a>\
                 <a href='/in' style='left:40px;top:200px'>Sign in</a>\
                 <input id='edge' style='right:0;top:300px;width:20px'>\
                 <input id='corner' style='right:0;top:21px;width:20px'>\
                 <div id='tall' style='height:100vh'></div>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let selectors = [
            "a[href='/top']",
            "a[href='/in']",
            "#edge",
            "#corner",
            "#tall",
        ];
        let mut markers = Vec::new();
        for (selector, notes) in selectors.into_iter().zip([2, 3, 2, 3, 2]) {
            let r#ref = context.locate(&tab, selector).await.unwrap().unwrap().r#ref;
            for _ in 0..notes {
                markers.push(MarkerTarget {
                    note: format!("n{}", markers.len() + 1),
                    r#ref: r#ref.clone(),
                    ..MarkerTarget::default()
                });
            }
        }
        let placed = context
            .set_markers(&tab, Some(revision), &markers)
            .await
            .unwrap();
        assert_eq!(placed.drawn.len(), markers.len(), "{placed:?}");
        let rects = context
            .in_world(
                &page,
                &format!(
                    "(() => {{ const rect = (el) => {{ \
                         const r = el.getBoundingClientRect(); \
                         return [r.left, r.top, r.right, r.bottom]; }}; \
                     return [ \
                         Array.from(__clastOverlay.root.children, (box) => rect(box.firstChild)), \
                         {}.map((selector) => rect(document.querySelector(selector))), \
                         [0, 0, innerWidth, innerHeight], \
                     ]; }})()",
                    json!(selectors)
                ),
            )
            .await
            .unwrap();
        let (badges, elements, view): (Vec<[f64; 4]>, Vec<[f64; 4]>, [f64; 4]) =
            serde_json::from_value(rects).unwrap();
        let meet =
            |a: &[f64; 4], b: &[f64; 4]| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
        for (n, badge) in badges.iter().enumerate() {
            let inside = badge[0] >= view[0] && badge[1] >= view[1];
            assert!(
                inside && badge[2] <= view[2] && badge[3] <= view[3],
                "n{} {badge:?} is outside {view:?}",
                n + 1
            );
            // The last element fills the view: only its own room is left.
            for element in &elements[..4] {
                let covers = n + 2 < badges.len() && meet(badge, element);
                assert!(!covers, "n{} {badge:?} covers {element:?}", n + 1);
            }
            for other in &badges[n + 1..] {
                assert!(!meet(badge, other), "n{} {badge:?} meets {other:?}", n + 1);
            }
        }
        assert_eq!(
            badges[0][1], elements[0][3],
            "below, at the top of the page"
        );
        assert_eq!(badges[2][3], elements[1][1], "above, elsewhere");
    }

    #[tokio::test]
    async fn note_badges_follow_a_swap_and_survive_a_page_that_takes_them_out() {
        use clast_browser_engine::MarkerTarget;

        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<style>b{position:absolute;left:40px;top:90px}</style>\
                 <b id='one'>Same</b><b id='two' style='visibility:hidden'>Same</b>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let revision = context.tab_info(&tab).await.unwrap().revision;
        let mut markers = Vec::new();
        for selector in ["#one", "#two"] {
            markers.push(MarkerTarget {
                note: selector.into(),
                r#ref: context.locate(&tab, selector).await.unwrap().unwrap().r#ref,
                ..MarkerTarget::default()
            });
        }
        let placed = context
            .set_markers(&tab, Some(revision), &markers)
            .await
            .unwrap();
        assert_eq!((placed.drawn.len(), placed.hidden.len()), (1, 1));
        let bottom = "Array.from(__clastOverlay.root.children) \
             .find((box) => !box.hidden).firstChild.getBoundingClientRect().bottom";
        assert_eq!(context.in_world(&page, bottom).await.unwrap(), 90);
        let settles = async |expression: &str, wanted: Value| {
            let settled = tokio::time::timeout(Duration::from_secs(10), async {
                while context.in_world(&page, expression).await.unwrap() != wanted {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
            assert!(settled.await.is_ok(), "{expression} is not {wanted}");
        };
        // Until the overlay's own timer has had its turn.
        let later = "new Promise((done) => setTimeout(done, 700))";
        let swap = "one.style.visibility = 'hidden'; two.style.visibility = 'visible';";
        let wait = async |change: &str| {
            let params = json!({
                "expression": format!("{change} {later}"),
                "awaitPromise": true,
            });
            let ran = context.call(&page, "Runtime.evaluate", params);
            let ran = tokio::time::timeout(Duration::from_secs(10), ran).await;
            ran.expect("the page still runs").unwrap();
        };
        wait(swap).await;
        let shown =
            format!("[{bottom}, Array.from(__clastOverlay.root.children, (b) => b.hidden)]");
        settles(&shown, json!([90, [true, false]])).await;

        // Badges set while the page hides the host have no size to place yet.
        let host = "document.querySelector('[popover]')";
        wait(&format!(
            "{host}.style.setProperty('display', 'none', 'important');"
        ))
        .await;
        let set = context.set_markers(&tab, Some(revision), &markers);
        let set = tokio::time::timeout(Duration::from_secs(10), set).await;
        set.expect("the page still runs").unwrap();
        wait(&format!("{host}.style.removeProperty('display');")).await;
        settles(&shown, json!([90, [true, false]])).await;
        wait(&format!("{host}.remove(); two.style.top = '150px';")).await;
        wait("one.style.visibility = 'visible';").await;
        let placed = context
            .set_markers(&tab, Some(revision), &markers)
            .await
            .unwrap();
        assert_eq!(placed.drawn.len(), 2);
    }

    #[tokio::test]
    async fn note_markers_keep_their_own_layer_and_stay_out_of_captures() {
        use clast_browser_engine::{MarkerPlacement, MarkerTarget};

        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<style>html{scroll-behavior:smooth}</style>\
                 <button id='first'>One</button><button id='gone' style='display:none'>Gone</button>\
                 <iframe srcdoc='<button>Framed</button>'></iframe>\
                 <div style='height:3000px'></div><button id='below'>Below</button>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let mut refs = Vec::new();
        for selector in ["#first", "#below", "#gone"] {
            refs.push(context.locate(&tab, selector).await.unwrap().unwrap().r#ref);
        }
        let snapshot = context.snapshot(&tab).await.unwrap();
        let framed = snapshot
            .text
            .lines()
            .find_map(|line| line.split_once("\"Framed\"")?.1.split_once("[ref="))
            .and_then(|(_, rest)| rest.split_once(']'))
            .expect("the snapshot names the button in the frame")
            .0;
        refs.extend([framed.to_owned(), "e9999".to_owned()]);
        let revision = snapshot.revision;
        let feature = OverlayItem {
            r#ref: refs[0].clone(),
            badge: Some("Feature".into()),
            outline: false,
        };
        context
            .set_overlay(&tab, "1", revision, &[feature])
            .await
            .unwrap();
        let read = async || {
            context
                .in_world(
                    &page,
                    "Array.from(globalThis.__clastOverlay.root.children, (box) => [ \
                         box.textContent, box.style.borderTopWidth, box.hidden, box.style.visibility \
                     ])",
                )
                .await
                .unwrap()
        };
        let clean = context.screenshot(&tab, &Area::Viewport).await.unwrap().png;

        let mut markers: Vec<_> = refs
            .iter()
            .zip(1..)
            .map(|(r, n)| MarkerTarget {
                note: format!("n{n}"),
                r#ref: r.clone(),
                ..MarkerTarget::default()
            })
            .collect();
        let placement = context
            .set_markers(&tab, Some(revision), &markers)
            .await
            .unwrap();
        assert_eq!(
            placement,
            MarkerPlacement {
                drawn: vec!["n1".into()],
                hidden: vec!["n2".into(), "n3".into(), "n4".into()],
            },
            "offscreen, boxless and framed elements are hidden, an unknown ref is neither"
        );
        let shown = json!([
            ["Feature", "", false, ""],
            ["n1", "", false, ""],
            ["n2", "", true, ""],
            ["n3", "", true, ""],
        ]);
        assert_eq!(read().await, shown);
        let shot = context.screenshot(&tab, &Area::Viewport).await.unwrap().png;
        assert!(shot == clean, "a capture shows only the feature's badge");
        assert_eq!(read().await, shown, "the markers return after a capture");
        let watched = context.watch_frame(&tab).await.unwrap().png;
        assert!(watched != clean, "the person watching sees the marker");
        // A failed read elsewhere drops the cached world, not the drawing.
        context.forget_world(&page).await;
        let shot = context.screenshot(&tab, &Area::Viewport).await.unwrap().png;
        assert!(shot == clean, "a capture finds the markers' own world");
        assert_eq!(read().await, shown);

        markers.truncate(2);
        markers[1].outline = true;
        markers[1].reveal = true;
        markers.push(MarkerTarget {
            r#ref: refs[1].clone(),
            outline: true,
            ..MarkerTarget::default()
        });
        let placement = context
            .set_markers(&tab, Some(revision), &markers)
            .await
            .unwrap();
        assert_eq!(
            placement,
            MarkerPlacement {
                drawn: vec!["n2".into()],
                hidden: vec!["n1".into()],
            },
            "the revealed element scrolled into view"
        );
        assert_eq!(read().await[2], json!(["n2", "2px", false, ""]));
        assert_eq!(read().await[3], json!(["", "2px", false, ""]));

        for markers in [&markers[..], &[]] {
            let stale = context.set_markers(&tab, Some(revision + 1), markers).await;
            assert!(matches!(stale, Err(EngineError::StaleRevision(_))));
        }
        assert_eq!(read().await.as_array().map(Vec::len), Some(4));

        let framed = MarkerTarget {
            note: "n4".into(),
            r#ref: refs[3].clone(),
            ..MarkerTarget::default()
        };
        context
            .in_world(
                &page,
                "document.querySelector('iframe').contentDocument.querySelector('button').remove()",
            )
            .await
            .unwrap();
        let placement = context
            .set_markers(&tab, Some(revision), &[framed])
            .await
            .unwrap();
        assert_eq!(
            placement,
            MarkerPlacement::default(),
            "removed in its frame"
        );

        context
            .set_markers(&tab, Some(revision), &markers)
            .await
            .unwrap();
        context.forget_world(&page).await;
        context.set_markers(&tab, None, &[]).await.unwrap();
        let left = read().await;
        assert_eq!(left.as_array().map(Vec::len), Some(1), "{left}");
        assert_eq!(
            left[0][0], "Feature",
            "clearing the notes keeps other layers"
        );
    }

    #[tokio::test]
    async fn an_anchor_lookup_requires_a_unique_match_in_the_same_context() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<section aria-label='Choices'><button>Keep</button>\
                 <button>Swap</button><button>Repeat</button><button>Repeat</button></section>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let eval = async |expression: &str| {
            let reply = context
                .call(
                    &page,
                    "Runtime.evaluate",
                    json!({ "expression": expression, "returnByValue": true }),
                )
                .await
                .unwrap();
            assert!(reply.get("exceptionDetails").is_none(), "{reply}");
            reply["result"]["value"].clone()
        };
        let anchor_at = async |index: usize| {
            let expression = format!(
                "({})('describe', document.querySelectorAll('button')[{index}])",
                anchor_expression()
            );
            eval(&expression).await.as_str().unwrap().to_owned()
        };
        let lookup = async |anchor: &str| context.lookup_anchor(&tab, anchor).await.unwrap();
        let keep = anchor_at(0).await;
        let repeated = anchor_at(2).await;
        assert_eq!(lookup(&repeated).await, AnchorMatch::Ambiguous);

        eval("const buttons = document.querySelectorAll('button'); buttons[0].before(buttons[1])")
            .await;
        let found = lookup(&keep).await;
        let AnchorMatch::Found { r#ref } = found else {
            panic!("expected the moved button, got {found:?}");
        };
        let named = context.describe(&tab, &r#ref).await.unwrap();
        assert_eq!(named.text.as_deref(), Some("Keep"));

        eval("buttons[2].remove()").await;
        assert_eq!(lookup(&repeated).await, AnchorMatch::Ambiguous);
        eval("buttons[3].remove()").await;
        assert_eq!(lookup(&repeated).await, AnchorMatch::Missing);

        eval("buttons[0].after(buttons[0].cloneNode(true))").await;
        assert_eq!(lookup(&keep).await, AnchorMatch::Ambiguous);
        eval("buttons[0].nextElementSibling.remove(); buttons[0].parentElement.setAttribute('aria-label', 'Other choices')")
            .await;
        assert_eq!(lookup(&keep).await, AnchorMatch::Missing);
    }

    #[tokio::test]
    async fn an_anchor_lookup_checks_identity_scope_and_read_limits() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<form aria-label='Sign in'><input type='email' name='email'></form>\
                 <div id='source'><button>Go</button></div><footer></footer><img>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let eval = async |expression: &str| {
            let reply = context
                .call(
                    &page,
                    "Runtime.evaluate",
                    json!({ "expression": expression, "returnByValue": true }),
                )
                .await
                .unwrap();
            assert!(reply.get("exceptionDetails").is_none(), "{reply}");
            reply["result"]["value"].clone()
        };
        let anchor_for = async |selector: &str| {
            let expression = format!(
                "({})('describe', document.querySelector({}))",
                anchor_expression(),
                json!(selector)
            );
            eval(&expression).await.as_str().unwrap().to_owned()
        };
        let lookup = async |anchor: &str| context.lookup_anchor(&tab, anchor).await;
        let email = anchor_for("input").await;
        let go = anchor_for("button").await;
        let image = anchor_for("img").await;
        assert_eq!(lookup(&image).await.unwrap(), AnchorMatch::Ambiguous);

        eval("document.querySelector('input').outerHTML = '<input type=password name=password>'")
            .await;
        assert_eq!(lookup(&email).await.unwrap(), AnchorMatch::Missing);
        assert!(context.find_anchor(&tab, &email).await.unwrap().is_some());

        eval("document.querySelector('footer').append(document.querySelector('button'))").await;
        assert_eq!(lookup(&go).await.unwrap(), AnchorMatch::Missing);
        assert!(context.find_anchor(&tab, &go).await.unwrap().is_some());

        eval("document.body.insertAdjacentHTML('beforeend', '<button></button>'.repeat(5000))")
            .await;
        assert!(
            matches!(lookup(&go).await, Err(EngineError::Engine(message)) if message.contains("could not read"))
        );
        for invalid in ["{", "{}"] {
            assert!(matches!(
                lookup(invalid).await,
                Err(EngineError::InvalidAnchor)
            ));
        }
    }

    /// An anchor from before `shown` counts the text of scripts and styles, and
    /// is compared with it, or it could name another element.
    #[tokio::test]
    async fn an_anchor_compares_texts_the_way_it_was_saved() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<h2><style>/*Cart*/</style>Items</h2>\
                 <div id=coded><style>/*Old*/ </style>Delete</div>\
                 <div id=plain>/*Old*/ Delete</div><p id=save>Save</p>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let eval = async |expression: String| {
            let params = json!({ "expression": expression, "returnByValue": true });
            let reply = context.call(&page, "Runtime.evaluate", params).await;
            reply.unwrap()["result"]["value"].clone()
        };
        let describe = async |id: &str| {
            let anchor = eval(format!(
                "({})('describe', document.getElementById('{id}'))",
                anchor_expression()
            ));
            serde_json::from_str::<Value>(anchor.await.as_str().unwrap()).unwrap()
        };
        let named = async |anchor: &Value| {
            let anchor = anchor.to_string();
            let found = context.find_anchor(&tab, &anchor).await.unwrap();
            let AnchorMatch::Found { r#ref } = context.lookup_anchor(&tab, &anchor).await.unwrap()
            else {
                return (found, None);
            };
            (found, Some(r#ref))
        };
        let at = async |selector: &str| {
            let found = context.locate(&tab, selector).await.unwrap().unwrap();
            (Some(found.r#ref.clone()), Some(found.r#ref))
        };

        let coded = describe("coded").await;
        assert_eq!(
            [&coded["text"], &coded["context"]["text"]],
            ["Delete", "Items"]
        );
        assert_eq!(named(&coded).await, at("#coded").await);
        let mut old = coded.clone();
        old.as_object_mut().unwrap().remove("shown");
        old["text"] = json!("/*Old*/ Delete");
        old["context"]["text"] = json!("/*Cart*/Items");
        // The plain one reads the same to an old anchor, which the path tells
        // apart and a strict lookup does not.
        old["lookalikes"] = json!(2);
        old["strict"]["count"] = json!(2);
        assert_eq!(named(&old).await, (at("#coded").await.0, None));

        let save = describe("save").await;
        assert_eq!(named(&save).await, at("#save").await);
        eval("save.innerHTML = '<script type=x>Save</script>'".into()).await;
        assert_eq!(named(&save).await, (None, None));
    }

    #[tokio::test]
    async fn an_anchor_names_an_element_as_the_snapshot_does() {
        let (_chromium, context) = launched().await;
        let tab = context
            .open_tab(Some(
                "data:text/html,<p id=t>Your <b>files</b></p><div id=plain>Text</div>\
                 <div id=menu role=menu aria-label=Options><div role=menuitem>Archive</div></div>\
                 <div id=tools role=toolbar aria-labelledby='gone t'>Text</div>\
                 <nav id=nav aria-label=Main>Text</nav><h2 id=head>Cart</h2>\
                 <h6 id=named aria-label=Named>Text</h6><aside id=aside aria-label=More>Text</aside>\
                 <fieldset id=group><legend>Size</legend>Text</fieldset><ol id=steps aria-label=Steps></ol>\
                 <section id=part aria-labelledby=t>Text</section><section id=bare>Text</section>\
                 <ul id=list aria-label=Todo><li id=item aria-label=First>One</li></ul>\
                 <ul id=unlisted role=none><li>One</li></ul><img id=logo alt=Logo>\
                 <form id=form name=role aria-label=Search><input name=getAttribute></form>\
                 <div id=coded><style>b{color:red} </style><b>Seen </b><script>let shown;</script></div>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let describe = async |id: &str| {
            let expression = format!(
                "({})('describe', document.getElementById('{id}'))",
                anchor_expression()
            );
            let params = json!({ "expression": expression, "returnByValue": true });
            let reply = context.call(&page, "Runtime.evaluate", params).await;
            let anchor = reply.unwrap()["result"]["value"].as_str().map(String::from);
            serde_json::from_str::<Value>(&anchor.unwrap()).unwrap()
        };
        let snapshot = context.snapshot(&tab).await.unwrap().text;
        for (id, role, name) in [
            ("menu", "menu", "Options"),
            ("tools", "toolbar", "Your files"),
            ("nav", "navigation", "Main"),
            ("named", "heading", "Named"),
            ("aside", "complementary", "More"),
            ("group", "group", "Size"),
            ("steps", "list", "Steps"),
            ("part", "region", "Your files"),
            ("list", "list", "Todo"),
            ("item", "listitem", "First"),
        ] {
            let anchor = describe(id).await;
            assert_eq!([&anchor["role"], &anchor["name"]], [role, name], "{anchor}");
            let line = format!("- {role} \"{name}\"");
            assert!(snapshot.contains(&line), "{line}: {snapshot}");
        }
        // Its text is its name.
        let head = describe("head").await;
        assert_eq!([&head["role"], &head["text"]], ["heading", "Cart"]);
        assert!(snapshot.contains("- heading \"Cart\""), "{snapshot}");
        let named = ["logo", "form"].map(async |id| describe(id).await["name"].clone());
        assert_eq!(
            futures_util::future::join_all(named).await,
            ["Logo", "Search"]
        );
        for id in ["plain", "unlisted", "bare"] {
            let anchor = describe(id).await;
            assert!(
                anchor["role"].is_null() && anchor["name"].is_null(),
                "{anchor}"
            );
        }

        let coded = describe("coded").await;
        assert_eq!(coded["text"], "Seen");

        // An anchor from before it had them.
        let mut old = describe("menu").await;
        let fields = old.as_object_mut().unwrap();
        assert!(fields.remove("role").is_some() && fields.remove("name").is_some());
        let old = old.to_string();
        assert!(context.find_anchor(&tab, &old).await.unwrap().is_some());
        let found = context.lookup_anchor(&tab, &old).await.unwrap();
        assert!(matches!(found, AnchorMatch::Found { .. }), "{found:?}");
    }

    /// #660: an installed engine far past its update window, with every
    /// network fetch failing, still starts: the start path hands back a
    /// warning instead of an error, and that engine launches and opens a tab.
    #[tokio::test]
    async fn a_stale_engine_launches_offline() {
        let installed = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let (held, warning) = tokio::task::spawn_blocking(|| {
            let offline = |url: &str, _: &mut std::fs::File| {
                Err(std::io::Error::other(format!("{url}: offline")))
            };
            // The keys `ensure_chrome` trusts, so both pick the same build.
            download::ensure(
                &default_cache_dir(),
                release::RELEASE_KEYS,
                &offline,
                u64::MAX / 2,
            )
        })
        .await
        .unwrap()
        .unwrap();
        let exe = held.exe.clone();
        assert_eq!(exe, installed);
        assert!(warning.is_some_and(|w| w.contains("update window")));

        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        context.open_tab(None).await.unwrap();
    }

    /// A target that goes away without `close_tab` (a close that timed out
    /// but still ran, or the page closing itself) is dropped from the list
    /// instead of failing it; the other tabs stay listed, and closing the
    /// gone tab again succeeds (OCR findings on 40a6040).
    #[tokio::test]
    async fn a_target_gone_behind_the_engines_back_leaves_the_list() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let kept = context.open_tab(None).await.unwrap();
        let gone = context.open_tab(None).await.unwrap();
        let other = context.open_tab(None).await.unwrap();
        let target = context.tab(&gone).await.unwrap().target.clone();
        context
            .cdp
            .call(None, "Target.closeTarget", json!({ "targetId": target }))
            .await
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ids: Vec<TabId> = context
                .list_tabs()
                .await
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            if ids == [kept.clone(), other.clone()] {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "still listed: {ids:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(matches!(
            context.snapshot(&gone).await.unwrap_err(),
            EngineError::UnknownTab(_)
        ));
    }

    /// A close whose target is already gone (its reply was lost or came too
    /// late) counts as done instead of keeping a dead registration.
    #[tokio::test]
    async fn closing_an_already_gone_target_unregisters_it() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        let target = context.tab(&tab).await.unwrap().target.clone();
        context
            .cdp
            .call(None, "Target.closeTarget", json!({ "targetId": target }))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while context.live_targets().await.unwrap().contains_key(&target) {
            assert!(std::time::Instant::now() < deadline, "target never closed");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        context.close_tab(&tab).await.unwrap();
        assert!(matches!(
            context.close_tab(&tab).await.unwrap_err(),
            EngineError::UnknownTab(_)
        ));
    }

    async fn launched() -> (Chromium, ChromiumContext) {
        launched_at(None).await
    }

    async fn launched_at(scale: Option<f64>) -> (Chromium, ChromiumContext) {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            scale,
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        (chromium, context)
    }

    #[tokio::test]
    async fn a_detached_picker_input_survives_garbage_collection_until_answered() {
        use clast_browser_engine::{
            AppAnswer, AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome,
            SecretValue,
        };

        struct App {
            state: tokio::sync::watch::Sender<AppState>,
            requests: tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<AppAnswer>>,
        }

        impl AppRequests for App {
            fn attached(&self) -> tokio::sync::watch::Receiver<AppState> {
                self.state.subscribe()
            }

            fn request(
                &self,
                _: &TabId,
                _: String,
                want: AppWant,
                _: &[String],
            ) -> Option<AppDecision> {
                assert_eq!(want, AppWant::Files { multiple: false });
                let (send, receive) = tokio::sync::oneshot::channel();
                self.requests.try_send(send).unwrap();
                Some(AppDecision::new(1, receive, || false))
            }

            fn cancel(&self, _: Option<&TabId>) {}

            fn report(&self, _: &TabId, _: FileActivity, _: FileOutcome, _: Option<u64>) {}
        }

        let (_chromium, context) = launched().await;
        let (requests, mut pending) = tokio::sync::mpsc::channel(1);
        context.set_app_requests(Arc::new(App {
            requests,
            state: tokio::sync::watch::channel(AppState::Attached).0,
        }));
        let tab = context
            .open_tab(Some(
                "data:text/html,<button>Pick</button><script> \
             document.querySelector('button').onclick = () => { \
                 const input = document.createElement('input'); \
                 input.type = 'file'; \
                 input.onchange = event => document.title = event.target.files[0].name; \
                 input.oncancel = () => document.title = 'Picker cancelled'; \
                 input.click(); \
             }</script>",
            ))
            .await
            .unwrap();
        let page = context.tab(&tab).await.unwrap();
        let button = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chosen.txt");
        std::fs::write(&file, b"chosen").unwrap();
        for (answer, title) in [
            (
                AppAnswer::Files {
                    paths: vec![SecretValue(file.to_str().unwrap().into())],
                },
                "chosen.txt",
            ),
            (AppAnswer::Refuse, "Picker cancelled"),
        ] {
            context.click(&tab, &button).await.unwrap();
            let send = tokio::time::timeout(Duration::from_secs(8), pending.recv())
                .await
                .expect("picker did not ask the app")
                .unwrap();
            context
                .call(&page, "HeapProfiler.collectGarbage", json!({}))
                .await
                .unwrap();
            send.send(answer).unwrap();
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if context.tab_info(&tab).await.unwrap().title == title {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the detached input did not report {title}"));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_upload_as_the_picker_opens_is_not_followed_by_a_cancel() {
        use clast_browser_engine::{
            AppDecision, AppRequests, AppState, AppWant, FileActivity, FileOutcome, Moment,
            UploadFile,
        };
        use std::sync::atomic::{AtomicU64, Ordering};

        /// Has the agent upload its file as the page asks, before the engine
        /// has looked at the input.
        struct App {
            context: std::sync::Weak<ChromiumContext>,
            state: tokio::sync::watch::Sender<AppState>,
            input: std::sync::OnceLock<String>,
            moments: AtomicU64,
            asked: tokio::sync::Notify,
        }

        impl AppRequests for App {
            fn attached(&self) -> tokio::sync::watch::Receiver<AppState> {
                self.state.subscribe()
            }

            fn moment(&self, tab: &TabId) -> Moment {
                let uploads = self.moments.fetch_add(1, Ordering::SeqCst).min(1);
                if uploads == 0 {
                    let context = self.context.upgrade().unwrap();
                    let file = [UploadFile {
                        name: "agent.txt".into(),
                        mime: "text/plain".into(),
                        bytes: b"agent".to_vec().into(),
                    }];
                    let upload = context.upload(tab, self.input.get().unwrap(), &file);
                    let runtime = tokio::runtime::Handle::current();
                    tokio::task::block_in_place(|| runtime.block_on(upload).unwrap());
                }
                Moment {
                    by_person: false,
                    uploads,
                }
            }

            fn request(
                &self,
                _: &TabId,
                _: String,
                _: AppWant,
                _: &[String],
            ) -> Option<AppDecision> {
                self.asked.notify_one();
                None
            }

            fn cancel(&self, _: Option<&TabId>) {}

            fn report(&self, _: &TabId, _: FileActivity, _: FileOutcome, _: Option<u64>) {}
        }

        let (_chromium, context) = launched().await;
        let context = Arc::new(context);
        let app = Arc::new(App {
            context: Arc::downgrade(&context),
            state: tokio::sync::watch::channel(AppState::Attached).0,
            input: Default::default(),
            moments: Default::default(),
            asked: Default::default(),
        });
        context.set_app_requests(app.clone());
        let page = "data:text/html,<input type=file \
             onchange='document.title = files[0].name' oncancel='document.title = \"cancelled\"'>";
        let tab = context.open_tab(Some(page)).await.unwrap();
        let input = context.locate(&tab, "input").await.unwrap().unwrap().r#ref;
        app.input.set(input.clone()).unwrap();
        context.click(&tab, &input).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), app.asked.notified())
            .await
            .expect("the picker did not ask");
        // A cancel would come right after.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(context.tab_info(&tab).await.unwrap().title, "agent.txt");
    }

    #[tokio::test]
    async fn resetting_viewport_restores_the_latest_automatic_view() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        context.set_view(&tab, [700.0, 500.0], 2.0).await.unwrap();
        context
            .set_viewport(&tab, Some(Viewport::new(393, 852, 3.0)))
            .await
            .unwrap();
        context.set_view(&tab, [640.0, 480.0], 1.5).await.unwrap();

        let page = context.tab(&tab).await.unwrap();
        let [width, height, _, _, scale, _] = context.viewport_sample(&page).await.unwrap();
        assert_eq!([width, height, scale], [393.0, 852.0, 3.0]);

        context.set_viewport(&tab, None).await.unwrap();
        let [width, height, _, _, scale, _] = context.viewport_sample(&page).await.unwrap();
        assert_eq!([width, height, scale], [640.0, 480.0, 1.5]);
    }

    #[tokio::test]
    async fn explicit_viewport_survives_unloading_and_context_replacement() {
        let (chromium, context) = launched().await;
        context.set_max_loaded_tabs(Some(1)).unwrap();
        let tab = context.open_tab(None).await.unwrap();
        let viewport = Viewport::new(400, 500, 2.0);
        context.set_viewport(&tab, Some(viewport)).await.unwrap();
        let other = context.open_tab(None).await.unwrap();
        assert!(context.live_tab(&tab).await.unwrap().is_none());
        context.close_tab(&other).await.unwrap();
        assert_eq!(context.viewport(&tab).await.unwrap(), [400.0, 500.0]);

        let carried = context.carry().await.unwrap();
        let replacement = chromium.create_context().await.unwrap();
        replacement.adopt_unloaded(carried).await.unwrap();
        assert_eq!(replacement.viewport(&tab).await.unwrap(), [400.0, 500.0]);
    }

    /// #618: a takeover while a cookie's domain is looked at stops it.
    #[tokio::test]
    async fn a_test_cookie_is_not_set_once_the_tab_is_taken_over() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let cookie =
            json!({ "origin": "http://a.b.test", "domain": "b.test", "name": "n", "value": "1" });
        let item: SetupItem = serde_json::from_value(json!({ "cookie": cookie })).unwrap();
        let checks = AtomicU64::new(0);
        let taken = move || match checks.fetch_add(1, Ordering::Relaxed) {
            0 => Ok(()),
            _ => Err(EngineError::Engine("taken over".into())),
        };
        let change = context.change_setup(&tab, SetupChange::Add(item));
        let refused = clast_browser_engine::checking_start(taken, change).await;
        assert!(refused.unwrap_err().to_string().contains("taken over"));
        let params = json!({ "browserContextId": context.context });
        let held = context.cdp.call(None, "Storage.getCookies", params).await;
        assert_eq!(held.unwrap()["cookies"], json!([]));
    }

    /// #618: the browser, not only the item, keeps a secure cookie from http.
    #[tokio::test]
    async fn a_secure_test_cookie_is_not_for_http() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let cookie = |name: &str, secure: bool| {
            let cookie = json!({
                "origin": "https://a.test", "name": name, "value": "1", "secure": secure,
            });
            serde_json::from_value(json!({ "cookie": cookie })).unwrap()
        };
        for item in [cookie("plain", false), cookie("safe", true)] {
            let set = context.change_setup(&tab, SetupChange::Add(item)).await;
            set.unwrap().unwrap();
        }
        let live = context.live_tab(&tab).await.unwrap().unwrap();
        for (url, wanted) in [
            ("http://a.test/", &["plain"][..]),
            ("https://a.test/", &["plain", "safe"]),
            ("https://b.a.test/", &[]),
        ] {
            let urls = json!({ "urls": [url] });
            let sent = context.call(&live, "Network.getCookies", urls).await;
            let sent = sent.unwrap();
            let sent = sent["cookies"].as_array().unwrap().iter();
            let mut names: Vec<_> = sent.map(|c| c["name"].as_str().unwrap()).collect();
            names.sort();
            assert_eq!(names, wanted, "{url}");
        }
    }

    #[tokio::test]
    async fn an_add_that_a_tab_does_not_take_accepts_nothing() {
        let (_chromium, context) = launched().await;
        context.open_tab(None).await.unwrap();
        let add = |host: &str| {
            context.change_certificate_hosts(CertificateHostChange::Add(host.to_owned()))
        };
        add("127.0.0.1").await.unwrap().unwrap();
        // A tab whose session the browser does not know.
        let (lost, asked) = certificates::Answering::start(
            &context.cdp,
            &context.certificates,
            "lost",
            &Arc::default(),
        );
        assert!(asked);
        add("localhost").await.unwrap_err();
        assert_eq!(context.certificates.hosts(), ["127.0.0.1"]);
        drop(lost);
        add("localhost").await.unwrap().unwrap();
        assert_eq!(context.certificates.hosts(), ["127.0.0.1", "localhost"]);
    }

    #[tokio::test]
    async fn media_overrides_survive_unloading_and_context_replacement() {
        const PAGE: &str = concat!(
            "data:text/html,<title>initial</title><script>",
            "document.title = [matchMedia('(prefers-color-scheme: dark)').matches, ",
            "matchMedia('(prefers-reduced-motion: reduce)').matches].join('/')",
            "</script>"
        );
        let (chromium, context) = launched().await;
        context.set_max_loaded_tabs(Some(1)).unwrap();
        let tab = context.open_tab(None).await.unwrap();
        context
            .emulate_media(
                &tab,
                MediaFeatures {
                    color_scheme: Some(ColorScheme::Dark),
                    reduced_motion: Some(ReducedMotion::Reduce),
                },
            )
            .await
            .unwrap();
        context.navigate(&tab, PAGE).await.unwrap();
        let other = context.open_tab(None).await.unwrap();
        assert!(context.live_tab(&tab).await.unwrap().is_none());
        context.close_tab(&other).await.unwrap();
        context.reload(&tab).await.unwrap();
        assert_eq!(context.tab_info(&tab).await.unwrap().title, "true/true");

        let carried = context.carry().await.unwrap();
        let replacement = chromium.create_context().await.unwrap();
        replacement.adopt_unloaded(carried).await.unwrap();
        replacement.reload(&tab).await.unwrap();
        assert_eq!(replacement.tab_info(&tab).await.unwrap().title, "true/true");
    }

    #[tokio::test]
    async fn device_overrides_survive_unloading_and_context_replacement() {
        const PAGE: &str = concat!(
            "data:text/html,<title>initial</title><script>",
            "document.title = [navigator.maxTouchPoints, 'ontouchstart' in window, ",
            "navigator.userAgent.includes('Mobile')].join('/')",
            "</script>"
        );
        let (chromium, context) = launched().await;
        context.set_max_loaded_tabs(Some(1)).unwrap();
        let tab = context.open_tab(None).await.unwrap();
        let phone = DeviceEmulation {
            touch: Some(Touch::On),
            user_agent: Some(UserAgent::Mobile),
        };
        context.emulate_device(&tab, None, phone).await.unwrap();
        context.navigate(&tab, PAGE).await.unwrap();
        let other = context.open_tab(None).await.unwrap();
        assert!(context.live_tab(&tab).await.unwrap().is_none());
        // A change of an unloaded tab loads nothing: its next page has it.
        let agent = |user_agent| DeviceEmulation {
            touch: None,
            user_agent: Some(user_agent),
        };
        let own = agent(UserAgent::Default);
        context.emulate_device(&tab, None, own).await.unwrap();
        assert!(context.live_tab(&tab).await.unwrap().is_none());
        context.close_tab(&other).await.unwrap();
        context.reload(&tab).await.unwrap();
        assert_eq!(context.tab_info(&tab).await.unwrap().title, "5/true/false");
        let mobile = agent(UserAgent::Mobile);
        context.emulate_device(&tab, None, mobile).await.unwrap();
        context.reload(&tab).await.unwrap();
        assert_eq!(context.tab_info(&tab).await.unwrap().title, "5/true/true");

        let carried = context.carry().await.unwrap();
        let replacement = chromium.create_context().await.unwrap();
        replacement.adopt_unloaded(carried).await.unwrap();
        replacement.reload(&tab).await.unwrap();
        let title = replacement.tab_info(&tab).await.unwrap().title;
        assert_eq!(title, "5/true/true");
    }

    /// A finger held down is lifted as a finger, also once touch is off, and
    /// a swipe whose page navigates stops and leaves no finger down.
    #[tokio::test]
    async fn a_finger_never_stays_down() {
        const PAGE: &str = "data:text/html,<title>-</title><style>body{margin:0}</style>\
            <button style='width:300px;height:300px'>B</button><script>const said = [];\
            for (const n of ['touchstart','touchend','touchcancel','mousedown'])\
            addEventListener(n, () => { said.push(n); document.title = said.join() })</script>";
        const LEAVES: &str = "data:text/html,<button style='width:300px;height:300px'>B</button>\
            <script>addEventListener('touchmove', () => { location.href = 'about:blank' }, {once: true})</script>";
        let (_chromium, context) = launched().await;
        let touch = |touch| DeviceEmulation {
            touch: Some(touch),
            user_agent: None,
        };
        let frame = PointFrame {
            border: true,
            frac: false,
            observed: None,
        };
        let tab = context.open_tab(None).await.unwrap();
        // The browser hears of a title a little after the page set it.
        let lifted = async || {
            let mut title = String::new();
            for _ in 0..100 {
                title = context.tab_info(&tab).await.unwrap().title;
                if title.starts_with("touchstart,touchend") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the finger is still down: {title}");
        };
        context
            .emulate_device(&tab, None, touch(Touch::On))
            .await
            .unwrap();
        context.navigate(&tab, PAGE).await.unwrap();
        let button = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        let down = Pointer::Down([50.0, 50.0]);
        context.pointer(&tab, &button, &down, frame).await.unwrap();
        context
            .emulate_device(&tab, None, touch(Touch::Default))
            .await
            .unwrap();
        context.release_keys(&tab).await.unwrap();
        lifted().await;

        context
            .emulate_device(&tab, None, touch(Touch::On))
            .await
            .unwrap();
        context.navigate(&tab, LEAVES).await.unwrap();
        let button = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        // Long enough for the new page to commit under it.
        let ends = [[50.0, 250.0], [50.0, 20.0]];
        let swipe = Pointer::Drag(ends.repeat(15));
        let stopped = context.pointer(&tab, &button, &swipe, frame).await;
        assert!(
            matches!(stopped, Err(EngineError::Interrupted(_))),
            "{stopped:?}"
        );
        // A second finger would be refused as one too many.
        context.navigate(&tab, PAGE).await.unwrap();
        let button = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        context.click(&tab, &button).await.unwrap();
        lifted().await;
    }

    /// The check of who may change the tab runs once: a preset is one change.
    /// A page that answers the new size with a dialog may stop the rest, and
    /// then the error says that the size changed.
    #[tokio::test]
    async fn a_preset_is_one_change_and_says_what_a_dialog_stopped() {
        const PAGE: &str = "data:text/html,<title>-</title><script>onresize = () => {\
            document.title = innerWidth; if (location.hash) alert('now') }</script>";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(PAGE)).await.unwrap();
        let phone = DeviceEmulation {
            touch: Some(Touch::On),
            user_agent: Some(UserAgent::Mobile),
        };
        let view = |width| Viewport::new(width, 800, 1.0);
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        // Passes for the call itself and its first change, not after that.
        let check = move || match count.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Ok(()),
            _ => Err(EngineError::Engine("the person took the tab".into())),
        };
        let change = context.emulate_device(&tab, Some(view(400)), phone);
        clast_browser_engine::checking_start(check, change)
            .await
            .unwrap();
        assert_eq!(asked.load(Ordering::Relaxed), 2);
        // It hears of this size a frame later, and must not ask then.
        let heard = async {
            while context.tab_info(&tab).await.unwrap().title != "400" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let heard = tokio::time::timeout(Duration::from_secs(5), heard);
        heard.await.expect("the page hears of its size");
        let hash = format!("{PAGE}#ask");
        context.navigate(&tab, &hash).await.unwrap();
        let none = DeviceEmulation {
            touch: Some(Touch::Default),
            user_agent: Some(UserAgent::Default),
        };
        // The page hears of the size before or after the rest is sent.
        if let Err(stopped) = context.emulate_device(&tab, Some(view(500)), none).await {
            let said = stopped.to_string();
            assert!(said.contains("the size changed, but"), "{said}");
        }
        let answered = async {
            while context.answer_dialog(&tab, true, None).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let answered = tokio::time::timeout(Duration::from_secs(5), answered);
        answered.await.expect("the page asks once it is resized");
        let live = context.live_tab(&tab).await.unwrap().unwrap();
        assert_eq!(live.sizing.lock().await.explicit, Some(view(500)));
    }

    /// #1143: the page crashes while a preset waits for a screenshot, or once
    /// Chromium was sent the size. The one that comes back has the old size.
    #[tokio::test]
    async fn a_preset_refused_by_a_crash_leaves_the_size() {
        const PAGE: &str = "data:text/html,<title>-</title>";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(PAGE)).await.unwrap();
        let live = context.tab(&tab).await.unwrap();
        let phone = DeviceEmulation {
            touch: Some(Touch::On),
            user_agent: Some(UserAgent::Mobile),
        };
        let size = Some(Viewport::new(400, 800, 1.0));
        for was in [None, Some(Viewport::new(1000, 700, 1.0))] {
            for waits in [true, false] {
                let step = format!("{was:?}, waits: {waits}");
                context.set_viewport(&tab, was).await.unwrap();
                let width = context.viewport_sample(&live).await.unwrap()[0];
                let capture = live.capture.lock().await;
                let crash = async {
                    // Long enough for the preset to get to the screenshot.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    assert!(live.sizing.try_lock().is_err(), "{step}");
                    let mut capture = Some(capture);
                    if !waits {
                        capture = None;
                        let sent = || {
                            live.scaled
                                .lock()
                                .unwrap()
                                .is_some_and(|s| s.css[0] == 400.0)
                        };
                        while !sent() {
                            tokio::task::yield_now().await;
                        }
                    }
                    context
                        .cdp
                        .send_and_forget(Some(&live.session), "Page.crash", json!({}));
                    while !context.cdp.crashed(&live.session) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    drop(capture);
                };
                let (refused, ()) = tokio::join!(context.emulate_device(&tab, size, phone), crash);
                // Chromium can be done with all of it before it crashes the
                // page, which then has the preset.
                let (was, width) = match refused {
                    Ok(()) if !waits => (size, 400.0),
                    _ => (was, width),
                };
                assert_eq!(refused.is_err(), was != size, "{step}");
                assert_eq!(live.sizing.lock().await.explicit, was, "{step}");
                context.navigate(&tab, PAGE).await.unwrap();
                let now = context.viewport_sample(&live).await.unwrap()[0];
                assert_eq!(now, width, "{step}: {refused:?}");
            }
        }
    }

    /// Keeps the page of `tab` busy for a second and then has it open a dialog.
    /// Chromium answers a new size once the page has it: the dialog is first.
    async fn asks_when_free(context: &ChromiumContext, tab: &Tab) {
        let busy = json!({ "expression": "setTimeout(() => { const end = Date.now() + 1000;\
            while (Date.now() < end); alert('now') })" });
        let busy = context.call(tab, "Runtime.evaluate", busy);
        busy.await.unwrap();
    }

    /// #1160: a dialog that opens before Chromium answers a new size leaves
    /// that size on record. The page has it once the dialog is gone, and also
    /// after the tab was unloaded.
    #[tokio::test]
    async fn a_size_cut_short_by_a_dialog_is_on_record() {
        let (_chromium, context) = launched().await;
        context.set_max_loaded_tabs(Some(1)).unwrap();
        let tab = context
            .open_tab(Some("data:text/html,<title>-</title>"))
            .await
            .unwrap();
        let width = async || {
            let live = context.tab(&tab).await.unwrap();
            context.viewport_sample(&live).await.unwrap()[0]
        };
        let own = width().await;
        let size = |width| Some(Viewport::new(width, 800, 1.0));
        let touch = DeviceEmulation {
            touch: Some(Touch::On),
            user_agent: None,
        };
        context.set_viewport(&tab, size(400)).await.unwrap();
        for (preset, size, wide) in [
            (true, size(500), 500.0),
            (false, size(600), 600.0),
            (false, None, own),
        ] {
            let live = context.tab(&tab).await.unwrap();
            asks_when_free(&context, &live).await;
            let cut = match preset {
                true => context.emulate_device(&tab, size, touch).await,
                false => context.set_viewport(&tab, size).await,
            };
            let step = format!("{size:?}: {cut:?}");
            match cut {
                Err(EngineError::DialogOpened(_)) if !preset => {}
                Err(EngineError::Engine(said))
                    if preset && said.starts_with("the size changed, but") => {}
                _ => panic!("{step}"),
            }
            assert_eq!(live.sizing.lock().await.explicit, size, "{step}");
            context.answer_dialog(&tab, true, None).await.unwrap();
            // The page hears of the size a moment after its dialog.
            for _ in 0..100 {
                if width().await == wide {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(width().await, wide, "{step}");
            drop(live);
            let other = context.open_tab(None).await.unwrap();
            assert!(context.live_tab(&tab).await.unwrap().is_none(), "{step}");
            context.close_tab(&other).await.unwrap();
            context.reload(&tab).await.unwrap();
            assert_eq!(width().await, wide, "unloaded, {step}");
        }
    }

    /// Whoever watches the tab sees a page at its own size again, also when a
    /// dialog cut the reset short and the page paints only once after it. A
    /// screenshot that waits for a dialog does not hold a new size up.
    #[tokio::test]
    async fn a_dialog_over_a_watched_tab_leaves_its_size_and_picture_right() {
        const PAGE: &str = "data:text/html,<title>-</title><p>still</p>";
        for scale in [None, Some(2.0)] {
            let (_chromium, context) = launched_at(scale).await;
            let tab = context.open_tab(Some(PAGE)).await.unwrap();
            let live = context.tab(&tab).await.unwrap();
            let own = context.viewport_sample(&live).await.unwrap()[0];
            let mut frames = context.frames(&tab).await.unwrap();
            let mut shows = async |wide: f64| {
                let shown = frames.wait_for(|f| f.as_ref().is_some_and(|f| f.css_size[0] == wide));
                let shown = tokio::time::timeout(Duration::from_secs(5), shown).await;
                drop(shown.unwrap_or_else(|_| panic!("no picture {wide} wide")));
            };
            let size = |width| Some(Viewport::new(width, 800, 1.0));
            context.set_viewport(&tab, size(600)).await.unwrap();
            shows(600.0).await;

            let shot = live.capture.lock().await;
            asks_when_free(&context, &live).await;
            let refused = context.set_viewport(&tab, size(500));
            let refused = tokio::time::timeout(Duration::from_secs(10), refused).await;
            let refused = refused.expect("it waits for the screenshot");
            assert!(
                matches!(refused, Err(EngineError::DialogOpen(_))),
                "{refused:?}"
            );
            assert_eq!(live.sizing.lock().await.explicit, size(600));
            drop(shot);
            context.answer_dialog(&tab, true, None).await.unwrap();

            // Refused again if the stream takes a screenshot, as it does for a
            // moment after a change.
            for tries in 1.. {
                tokio::time::sleep(Duration::from_secs(1)).await;
                asks_when_free(&context, &live).await;
                let cut = context.set_viewport(&tab, None).await;
                context.answer_dialog(&tab, true, None).await.unwrap();
                match cut {
                    Err(EngineError::DialogOpened(_)) => break,
                    Err(EngineError::DialogOpen(_)) if tries < 10 => {}
                    _ => panic!("{cut:?}"),
                }
            }
            shows(own).await;
        }
    }

    /// #1218: Chromium drops a touch command that a dying page did not answer,
    /// and keeps a user agent. The next page has what the tab says, which is
    /// what it had unless the call told of a part that changed.
    #[tokio::test]
    async fn a_device_refused_by_a_crash_leaves_the_one_before() {
        const PAGE: &str = "data:text/html,<title>-</title>";
        let (_chromium, context) = launched().await;
        let device = |touch, user_agent| DeviceEmulation { touch, user_agent };
        let plain = device(Some(Touch::Default), Some(UserAgent::Default));
        let phone = device(Some(Touch::On), Some(UserAgent::Mobile));
        for language in [None, Some("de-DE")] {
            let tab = context.open_tab(Some(PAGE)).await.unwrap();
            let live = context.tab(&tab).await.unwrap();
            if let Some(language) = language {
                let item = serde_json::from_value(json!({ "language": language })).unwrap();
                let added = context.change_setup(&tab, SetupChange::Add(item)).await;
                added.unwrap().unwrap();
            }
            let has = || *live.device.lock().unwrap();
            let shows = async |device: DeviceEmulation, step: &str| {
                context.navigate(&tab, PAGE).await.unwrap();
                let read = "[navigator.maxTouchPoints, \
                            navigator.userAgent.includes('Mobile'), navigator.language].join()";
                let within = Duration::from_secs(5);
                let read = context.run_page_script(&tab, read, within).await;
                let points = if device.touch.is_some() { 5 } else { 0 };
                let mobile = device.user_agent.is_some();
                let wanted = format!("{points},{mobile},{}", language.unwrap_or("en-US"));
                let (_, read) = read.unwrap();
                assert!(
                    matches!(&read, clast_browser_engine::PageScriptValue::Returned(v) if *v == wanted),
                    "{step}: {read:?}, not {wanted}"
                );
            };
            for (was, to) in [(plain, phone), (phone, plain)] {
                for change in [device(to.touch, None), device(None, to.user_agent), to] {
                    // At first the call finds a page that is dying. Later ones
                    // crash it on the way, or just after.
                    for micros in [0, 0, 200, 500, 1000, 2000] {
                        let step = format!("{language:?}, {was:?}, {change:?}, {micros}");
                        context.emulate_device(&tab, None, was).await.unwrap();
                        let had = has();
                        shows(had, &step).await;
                        let crash = async {
                            let session = Some(live.session.as_str());
                            context
                                .cdp
                                .send_and_forget(session, "Page.crash", json!({}));
                        };
                        let changed = if micros == 0 {
                            crash.await;
                            context.emulate_device(&tab, None, change).await
                        } else {
                            let crash = async {
                                tokio::time::sleep(Duration::from_micros(micros)).await;
                                crash.await;
                            };
                            tokio::join!(context.emulate_device(&tab, None, change), crash).0
                        };
                        while !context.cdp.crashed(&live.session) {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                        let now = updated_device(had, change);
                        let kept = match changed {
                            Err(EngineError::PageCrashed) => had,
                            Ok(()) if micros > 0 => now,
                            Err(EngineError::Engine(part)) if micros > 0 && change == to => {
                                assert!(part.contains("its user agent changed"), "{step}: {part}");
                                device(had.touch, now.user_agent)
                            }
                            changed => panic!("{step}: {changed:?}"),
                        };
                        assert_eq!(has(), kept, "{step}");
                        shows(kept, &step).await;
                    }
                }
            }
        }
    }

    /// #1221: the page keeps the media features it had when a crash refuses
    /// others, and so do the client hints of its next request, also once the
    /// tab was unloaded.
    #[tokio::test]
    async fn media_refused_by_a_crash_leave_the_ones_before() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        // The page's title is what its request said.
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = [0; 8192];
                    let n = stream.read(&mut head).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..n]).to_lowercase();
                    let dark = head.contains("sec-ch-prefers-color-scheme: dark");
                    let reduce = head.contains("sec-ch-prefers-reduced-motion: reduce");
                    let body = format!("<title>{dark},{reduce}</title>");
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\naccept-ch: \
                         Sec-CH-Prefers-Color-Scheme, Sec-CH-Prefers-Reduced-Motion\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        let (_chromium, context) = launched().await;
        context.set_max_loaded_tabs(Some(1)).unwrap();
        // From here on the browser sends the hints to the site.
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let read = async |script: &str| {
            let within = Duration::from_secs(5);
            match context.run_page_script(&tab, script, within).await.unwrap() {
                (_, clast_browser_engine::PageScriptValue::Returned(value)) => value,
                other => panic!("{other:?}"),
            }
        };
        // A machine can be set to either.
        let system = read(
            "[matchMedia('(prefers-color-scheme: dark)').matches, \
              matchMedia('(prefers-reduced-motion: reduce)').matches]",
        )
        .await;
        let shows = async |media: MediaFeatures, step: &str| {
            let said = read(
                "[document.title, matchMedia('(prefers-color-scheme: dark)').matches, \
                  matchMedia('(prefers-reduced-motion: reduce)').matches].join()",
            )
            .await;
            let dark = match media.color_scheme {
                Some(scheme) => scheme == ColorScheme::Dark,
                None => system[0] == true,
            };
            let reduce = match media.reduced_motion {
                Some(motion) => motion == ReducedMotion::Reduce,
                None => system[1] == true,
            };
            let wanted = format!("{dark},{reduce},{dark},{reduce}");
            assert_eq!(said, wanted, "{step}");
        };
        let media = |color_scheme, reduced_motion| MediaFeatures {
            color_scheme,
            reduced_motion,
        };
        let (dark, reduce) = (Some(ColorScheme::Dark), Some(ReducedMotion::Reduce));
        let own = media(Some(ColorScheme::Default), Some(ReducedMotion::Default));
        let mut refused = 0;
        for (was, change, now) in [
            (own, media(dark, None), media(dark, None)),
            (media(dark, reduce), own, media(None, None)),
            (
                media(dark, reduce),
                media(None, Some(ReducedMotion::Default)),
                media(dark, None),
            ),
        ] {
            // At first the call mostly finds a page that is dying. Later ones
            // crash it on the way, or just after.
            for micros in [0, 0, 200, 500, 1000, 2000] {
                let step = format!("{was:?}, {change:?}, {micros}");
                context.emulate_media(&tab, was).await.unwrap();
                let live = context.tab(&tab).await.unwrap();
                let has = || *live.media.lock().unwrap();
                let had = has();
                context.navigate(&tab, &url).await.unwrap();
                shows(had, &step).await;
                let crash = async {
                    tokio::time::sleep(Duration::from_micros(micros)).await;
                    let session = Some(live.session.as_str());
                    context
                        .cdp
                        .send_and_forget(session, "Page.crash", json!({}));
                };
                let changed = if micros == 0 {
                    crash.await;
                    context.emulate_media(&tab, change).await
                } else {
                    tokio::join!(context.emulate_media(&tab, change), crash).0
                };
                let crashed = async {
                    while !context.cdp.crashed(&live.session) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                let crashed = tokio::time::timeout(Duration::from_secs(10), crashed).await;
                crashed.unwrap_or_else(|_| panic!("{step}: no crash"));
                let kept = match changed {
                    Err(EngineError::PageCrashed) => {
                        refused += 1;
                        had
                    }
                    Ok(()) => now,
                    changed => panic!("{step}: {changed:?}"),
                };
                assert_eq!(has(), kept, "{step}");
                context.navigate(&tab, &url).await.unwrap();
                shows(kept, &step).await;
                drop(live);
                let other = context.open_tab(None).await.unwrap();
                assert!(context.live_tab(&tab).await.unwrap().is_none(), "{step}");
                context.close_tab(&other).await.unwrap();
                context.reload(&tab).await.unwrap();
                shows(kept, &format!("unloaded, {step}")).await;
            }
        }
        assert!(refused > 0, "no change met a dying page");
    }

    /// #1153: like a preset, on a page that crashed before the call, too.
    #[tokio::test]
    async fn a_viewport_refused_by_a_crash_leaves_the_size() {
        const PAGE: &str = "data:text/html,<title>-</title>";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(PAGE)).await.unwrap();
        let live = context.tab(&tab).await.unwrap();
        let crash = async || {
            let session = Some(live.session.as_str());
            context
                .cdp
                .send_and_forget(session, "Page.crash", json!({}));
            while !context.cdp.crashed(&live.session) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let own = Some(Viewport::new(1000, 700, 1.0));
        let new = Some(Viewport::new(400, 800, 1.0));
        for (was, size) in [(None, new), (own, new), (own, None)] {
            // Before the call, while it waits for a screenshot, or just before
            // Chromium gets the size, which it then never answers.
            for moment in ["before", "waits", "dying"] {
                let step = format!("{was:?} to {size:?}, {moment}");
                context.set_viewport(&tab, was).await.unwrap();
                let width = context.viewport_sample(&live).await.unwrap()[0];
                let refused = if moment == "before" {
                    crash().await;
                    context.set_viewport(&tab, size).await
                } else {
                    let capture = live.capture.lock().await;
                    let crash = async {
                        // Long enough for the call to get to the screenshot.
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        assert!(live.sizing.try_lock().is_err(), "{step}");
                        let capture = (moment == "waits").then_some(capture);
                        crash().await;
                        drop(capture);
                    };
                    let call = context.set_viewport(&tab, size);
                    let call = tokio::time::timeout(Duration::from_secs(10), call);
                    let (refused, ()) = tokio::join!(call, crash);
                    refused.unwrap_or_else(|_| panic!("{step}: it waits for a page that is gone"))
                };
                assert!(
                    matches!(refused, Err(EngineError::PageCrashed)),
                    "{step}: {refused:?}"
                );
                assert_eq!(live.sizing.lock().await.explicit, was, "{step}");
                context.navigate(&tab, PAGE).await.unwrap();
                let now = context.viewport_sample(&live).await.unwrap()[0];
                assert_eq!(now, width, "{step}");
            }
        }
    }

    /// A dialog that opens while a swipe rests at its end keeps the lift from
    /// the page, which gets a cancelled touch once the dialog is gone. The
    /// wheel beside a held finger leaves the finger where it is.
    #[tokio::test]
    async fn a_dialog_or_the_wheel_leaves_a_finger_right() {
        const PAGE: &str = "data:text/html,<title>-</title><style>body{margin:0}</style>\
            <button style='width:300px;height:300px'>B</button><script>\
            const said = [];\
            const say = (e) => { said.push(e.type + Math.round(e.changedTouches[0].clientX));\
                document.title = said.join() };\
            addEventListener('touchend', say); addEventListener('touchcancel', say)</script>";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let touch = DeviceEmulation {
            touch: Some(Touch::On),
            user_agent: None,
        };
        context.emulate_device(&tab, None, touch).await.unwrap();
        context.navigate(&tab, PAGE).await.unwrap();
        let button = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        let frame = PointFrame {
            border: true,
            frac: false,
            observed: None,
        };
        let point = async |pointer| context.pointer(&tab, &button, &pointer, frame).await;
        let said = async |wanted: &str| {
            let mut title = String::new();
            for _ in 0..100 {
                title = context.tab_info(&tab).await.unwrap().title;
                if title.starts_with(wanted) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("no {wanted} in {title}");
        };
        // The last rest ends once the dialog is there. By the clock, the finger
        // of a slow machine can lift before a page asks (#1149).
        let live = context.tab(&tab).await.unwrap();
        let rests = std::sync::atomic::AtomicUsize::new(0);
        let rest = async || {
            if rests.fetch_add(1, Ordering::Relaxed) == 1 {
                let ask = json!({ "expression": "setTimeout(() => alert('now'))" });
                let _ = context.call(&live, "Runtime.evaluate", ask).await;
                let mut shown = live.revision.dialog();
                let shown = shown.wait_for(Option::is_some);
                let shown = tokio::time::timeout(Duration::from_secs(10), shown).await;
                drop(shown.expect("the page asks").unwrap());
            }
        };
        let stopped = context
            .swipe(&live, &[[50.0, 250.0], [50.0, 20.0]], 0, rest)
            .await;
        assert!(
            matches!(
                stopped,
                Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_))
            ),
            "{stopped:?}"
        );
        context.answer_dialog(&tab, true, None).await.unwrap();
        said("touchcancel50").await;

        point(Pointer::Down([60.0, 60.0])).await.unwrap();
        point(Pointer::Wheel([200.0, 60.0], [0.0, 1.0]))
            .await
            .unwrap();
        point(Pointer::Up([200.0, 60.0])).await.unwrap();
        said("touchcancel50,touchend200").await;
    }

    #[tokio::test]
    async fn a_recording_follows_only_its_visible_element_and_trusted_pointer() {
        const PAGE: &str = "data:text/html,<body style='background:blue;min-height:1800px'>\
            <button style='position:absolute;top:200px;left:100px;width:80px;height:60px;\
            background:red;border:none;border-radius:0;padding:0;appearance:none'></button></body>";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(PAGE)).await.unwrap();
        let target = context.locate(&tab, "button").await.unwrap().unwrap().r#ref;
        let area = Area::Recording(target.clone());
        let page = context.tab(&tab).await.unwrap();
        let eval = async |expression: &str| {
            let reply = context
                .call(
                    &page,
                    "Runtime.evaluate",
                    json!({ "expression": expression, "returnByValue": true }),
                )
                .await
                .unwrap();
            assert!(reply.get("exceptionDetails").is_none(), "{reply}");
            reply["result"]["value"].clone()
        };
        let take = async || context.screenshot(&tab, &area).await;
        let assert_red_crop = |shot: &Screenshot, size| {
            let mut reader = png::Decoder::new(std::io::Cursor::new(&shot.png))
                .read_info()
                .unwrap();
            let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut bytes).unwrap();
            assert_eq!((info.width, info.height), size);
            assert!(
                bytes[..info.buffer_size()]
                    .chunks_exact(info.color_type.samples())
                    .all(|p| p.starts_with(&[255, 0, 0])),
                "the crop contains pixels from the surrounding blue page"
            );
        };

        assert_eq!(eval("scrollTo(0, 100); scrollY").await, json!(100));
        let first = take().await.unwrap();
        assert_red_crop(&first, (80, 60));
        assert_eq!(first.element.unwrap().pointer, None);

        let moved = DriveInput::Move {
            at: [140.0, 145.0],
            pressed: false,
        };
        context.drive(&tab, &moved).await.unwrap();
        eval("dispatchEvent(new PointerEvent('pointerdown', {clientX:120,clientY:120,buttons:1,isPrimary:true}))")
            .await;
        let hover = take().await.unwrap().element.unwrap();
        assert_eq!(hover.pointer, Some([40.0, 45.0, 0.0]));

        // A clipped screenshot shrinks the viewport for a moment, and
        // Chromium may then report that the resting pointer left the page.
        eval("globalThis.left = new Promise(r => addEventListener('pointerout', r, {once: true})); 0")
            .await;
        context
            .call(
                &page,
                "Emulation.setDeviceMetricsOverride",
                json!({ "width": 1, "height": 1, "deviceScaleFactor": 1, "mobile": false }),
            )
            .await
            .unwrap();
        let left = context
            .call(
                &page,
                "Runtime.evaluate",
                json!({
                    "expression": "left.then(e => [e.isTrusted, e.relatedTarget, e.clientX, e.clientY, innerWidth])",
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(left["result"]["value"], json!([true, null, 140, 145, 1]));
        context
            .call(&page, "Emulation.clearDeviceMetricsOverride", json!({}))
            .await
            .unwrap();
        // The call returns before the page has its size back.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while eval("innerWidth").await == json!(1) {
            assert!(std::time::Instant::now() < deadline, "size never restored");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            take().await.unwrap().element.unwrap().pointer,
            Some([40.0, 45.0, 0.0])
        );
        let outside = DriveInput::Move {
            at: [-5.0, 145.0],
            pressed: false,
        };
        context.drive(&tab, &outside).await.unwrap();
        assert_eq!(take().await.unwrap().element.unwrap().pointer, None);

        context
            .pointer(
                &tab,
                &target,
                &Pointer::Click([40.0, 45.0]),
                PointFrame::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            take().await.unwrap().element.unwrap().pointer,
            Some([40.0, 45.0, 1.0])
        );
        assert_eq!(
            context
                .screenshot(&tab, &Area::Element(target.clone()))
                .await
                .unwrap()
                .element
                .unwrap()
                .pointer,
            None
        );
        eval("scrollTo(0, 110)").await;
        let scrolled = take().await.unwrap();
        assert_red_crop(&scrolled, (80, 60));
        let [x, y, _pressed] = scrolled.element.unwrap().pointer.unwrap();
        assert_eq!([x, y], [40.0, 55.0]);
        eval("scrollTo(0, 100)").await;

        eval("document.querySelector('button').style.transform='scale(1.5)'").await;
        assert_red_crop(&take().await.unwrap(), (120, 90));
        eval("document.querySelector('button').style.transform='none'").await;
        eval(concat!(
            "const clipper=document.body.appendChild(document.createElement('div'));",
            "clipper.style='position:fixed;left:0;top:0;width:130px;height:200px;overflow:hidden';",
            "const fixed=clipper.appendChild(document.querySelector('button'));",
            "fixed.style.position='fixed'; fixed.style.top='100px'"
        ))
        .await;
        assert_red_crop(&take().await.unwrap(), (80, 60));
        eval("clipper.style.willChange='opacity, transform-origin'").await;
        assert_red_crop(&take().await.unwrap(), (80, 60));
        eval("clipper.style.willChange='opacity, transform'").await;
        assert!(matches!(
            take().await,
            Err(EngineError::NotInteractable(_, _))
        ));
        eval("document.body.appendChild(fixed); fixed.style.position='absolute'; fixed.style.top='200px'; clipper.remove()").await;

        // Handing back clears interaction refs. The recorder still has the
        // same DOM node and observes its current position and size.
        context.forget_refs(&tab).await.unwrap();
        context.drive(&tab, &DriveInput::Scale(2.0)).await.unwrap();
        eval(concat!(
            "Object.assign(document.querySelector('button').style, ",
            "{left:'124.5px',top:'216.5px',width:'90px'})"
        ))
        .await;
        let crop = take().await.unwrap();
        assert_red_crop(&crop, (89, 59));
        let [x, y, _pressed] = crop.element.unwrap().pointer.unwrap();
        assert_eq!([x, y], [15.0, 28.0]);
        context
            .drive(
                &tab,
                &DriveInput::Move {
                    at: [250.0, 250.0],
                    pressed: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(take().await.unwrap().element.unwrap().pointer, None);
        context.drive(&tab, &moved).await.unwrap();
        assert!(take().await.unwrap().element.unwrap().pointer.is_some());

        assert_eq!(
            eval("typeof globalThis.__clastRecordingPointer").await,
            "undefined"
        );
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert_eq!(take().await.unwrap().element.unwrap().pointer, None);

        eval("document.querySelector('button').style.top = '50px'").await;
        assert!(matches!(
            take().await.unwrap_err(),
            EngineError::NotInteractable(r, reason) if r == target && reason == "offscreen"
        ));
        assert_eq!(eval("scrollY").await, json!(100));
        eval("document.querySelector('button').style.top = '200px'").await;
        assert_red_crop(&take().await.unwrap(), (89, 60));
        eval("document.querySelector('button').replaceWith(document.querySelector('button').cloneNode())")
            .await;
        assert!(matches!(
            take().await.unwrap_err(),
            EngineError::StaleRef(r) if r == target
        ));
        context.navigate(&tab, PAGE).await.unwrap();
        assert!(matches!(
            take().await.unwrap_err(),
            EngineError::StaleRef(r) if r == target
        ));
    }

    /// V8 frees a script that ran once. It stays listed with its id and
    /// place, from its tag, and a `debugger` statement never stops the page.
    #[tokio::test]
    async fn scripts_stay_listed_after_v8_freed_them() {
        const PAGE: &str = "data:text/html,<title>0</title>\
            <script>window.config = { api: '/once' }</script>\
            <script>window.config = { api: '/once' }</script>\
            <script>setInterval(() => { debugger; document.title++ }, 5)</script>";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(PAGE)).await.unwrap();
        let until = || Instant::now() + Duration::from_secs(20);
        let collect = async || {
            let page = context.tab(&tab).await.unwrap();
            for _ in 0..8 {
                let gc = "HeapProfiler.collectGarbage";
                context.call(&page, gc, json!({})).await.unwrap();
            }
        };
        let places = |found: &PageScripts| {
            let place = |s: &Script| (s.id.clone(), s.line, s.column);
            found.scripts.iter().map(place).collect::<Vec<_>>()
        };
        let all = ScriptQuery::default();
        let before = context.scripts(&tab, &all, until()).await.unwrap();
        assert_eq!(before.scripts.len(), 3);
        collect().await;
        let after = context.scripts(&tab, &all, until()).await.unwrap();
        assert_eq!(places(&before), places(&after));
        let page = context.tab(&tab).await.unwrap();
        let freed = async || page.scripts.lock().await.freed();
        assert_eq!(
            freed().await,
            2,
            "V8 still had them: the test shows nothing"
        );
        let once = ScriptQuery {
            contains: Some("/once".into()),
            ..Default::default()
        };
        let found = context.scripts(&tab, &once, until()).await.unwrap();
        assert_eq!((found.scripts.len(), found.unread), (2, 0));

        let ticks =
            async || -> u32 { context.tab_info(&tab).await.unwrap().title.parse().unwrap() };
        let seen = ticks().await;
        let deadline = until();
        while ticks().await <= seen {
            assert!(Instant::now() < deadline, "the page is paused");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Freed before the first read, after a navigation: new ids.
        context.navigate(&tab, PAGE).await.unwrap();
        collect().await;
        let again = context.scripts(&tab, &all, until()).await.unwrap();
        assert_eq!(again.scripts.len(), 3);
        let old: Vec<_> = before.scripts.iter().map(|s| &s.id).collect();
        assert!(again.scripts.iter().all(|s| !old.contains(&&s.id)));
    }

    /// How many `Closed` events for `tab` arrive within `wait`.
    async fn closes(
        events: &mut tokio::sync::broadcast::Receiver<TabEvent>,
        tab: &TabId,
        wait: Duration,
    ) -> usize {
        let mut n = 0;
        let _ = tokio::time::timeout(wait, async {
            loop {
                match events.recv().await {
                    Ok(e) if e.tab == *tab && e.kind == TabEventKind::Closed => n += 1,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return,
                }
            }
        })
        .await;
        n
    }

    #[tokio::test]
    async fn ordinary_viewport_screenshots_skip_note_measurements() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some("about:blank")).await.unwrap();
        let shot = context.screenshot(&tab, &Area::Viewport).await.unwrap();
        assert!(shot.geometry.is_none());
    }

    /// #817: at a device pixel ratio of 2, an element screenshot is still
    /// at CSS scale, and a pixel read off it, sent with its observation,
    /// lands on that pixel.
    #[tokio::test]
    async fn an_element_screenshot_at_device_scale_2_maps_to_css_points() {
        let (_chromium, context) = launched().await;
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/pointer.html");
        let url = file_url::file_url(fixture);
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let session = context.tab(&tab).await.unwrap().session.clone();
        let metrics =
            json!({ "width": 800, "height": 600, "deviceScaleFactor": 2, "mobile": false });
        context
            .cdp
            .call(
                Some(&session),
                "Emulation.setDeviceMetricsOverride",
                metrics,
            )
            .await
            .unwrap();
        let eval = |expression: &'static str| {
            let (cdp, session) = (context.cdp.clone(), session.clone());
            async move {
                let reply = cdp
                    .call(
                        Some(&session),
                        "Runtime.evaluate",
                        json!({ "expression": expression, "returnByValue": true }),
                    )
                    .await
                    .unwrap();
                reply["result"]["value"].clone()
            }
        };
        assert_eq!(eval("devicePixelRatio").await, json!(2));

        let page = context.snapshot(&tab).await.unwrap().text;
        let line = page
            .lines()
            .find(|l| l.contains(r#"Canvas "Board""#))
            .unwrap();
        let start = line.find("[ref=").unwrap() + 5;
        let board = line[start..].split(']').next().unwrap().to_owned();
        let shot = context
            .screenshot(&tab, &Area::Element(board.clone()))
            .await
            .unwrap();
        let element = shot.element.expect("an untransformed element is measured");
        assert_eq!(element.scale, 1.0);
        assert_eq!(element.content, [15.0, 15.0, 300.0, 200.0]);

        // The image is 330x230 CSS pixels, not 660x460 device pixels.
        let mut reader = png::Decoder::new(std::io::Cursor::new(&shot.png))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (330, 230));
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        // The red 3x3 mark, downsampled: its reddest pixel.
        let channels = info.color_type.samples();
        let (index, _) = buf[..info.buffer_size()]
            .chunks(channels)
            .enumerate()
            .max_by_key(|(_, p)| i32::from(p[0]) - i32::from(p[1]) - i32::from(p[2]))
            .unwrap();
        let (px, py) = (index as u32 % info.width, index as u32 / info.width);
        let point = |p: u32, offset: f64| f64::from(p) + 0.5 - offset;
        let frame = PointFrame {
            observed: Some(element.observation),
            ..PointFrame::default()
        };
        let click = Pointer::Click([point(px, 15.0), point(py, 15.0)]);
        context.pointer(&tab, &board, &click, frame).await.unwrap();
        let log = eval("document.getElementById('log').textContent").await;
        let log = log.as_str().unwrap();
        let click = log.rsplit(" | ").next().unwrap();
        assert!(click.starts_with("click "), "{log}");
        let got: Vec<f64> = click
            .trim_start_matches("click ")
            .split(',')
            .map(|n| n.parse().unwrap())
            .collect();
        assert!(
            (216.0..219.0).contains(&got[0]) && (132.0..135.0).contains(&got[1]),
            "{log}; the mark is at 216..219, 132..135"
        );
    }

    #[tokio::test]
    async fn site_brief_read_guard_never_thaws_a_frozen_tab() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let guard = context.hold_live_tab(&tab).await.unwrap().unwrap();
        assert!(
            context
                .freeze_idle(Duration::ZERO)
                .await
                .unwrap()
                .is_empty()
        );
        drop(guard);
        assert_eq!(
            context.freeze_idle(Duration::ZERO).await.unwrap(),
            std::slice::from_ref(&tab)
        );
        assert!(context.hold_live_tab(&tab).await.unwrap().is_none());
        assert!(
            context
                .live_selector_count(&tab, "body", "null")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// #661: the focus emulation that shows a woken page kept it from
    /// freezing again.
    #[tokio::test]
    async fn a_woken_tab_freezes_again() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let session = context.tab(&tab).await.unwrap().session.clone();
        let eval = async |expression: &str| {
            let params = json!({
                "expression": expression, "awaitPromise": true, "returnByValue": true,
            });
            let reply = context.cdp.call(Some(&session), "Runtime.evaluate", params);
            reply.await.unwrap()["result"]["value"].clone()
        };
        eval(
            "globalThis.seen = [];
             for (const event of ['freeze', 'resume'])
                 document.addEventListener(event, () => seen.push(event));",
        )
        .await;
        for round in 1..=2 {
            let frozen = context.freeze_idle(Duration::ZERO).await.unwrap();
            assert_eq!(frozen, std::slice::from_ref(&tab), "round {round}");
            context.wake(&tab).await.unwrap();
            let woken = eval(
                "new Promise(done => requestAnimationFrame(
                     () => done([document.visibilityState, ...seen.splice(0)])))",
            )
            .await;
            assert_eq!(
                woken,
                json!(["visible", "freeze", "resume"]),
                "round {round}"
            );
        }
    }

    /// #664: a recorder that outlives the abort of its closed tab, in the
    /// middle of a frame, finds the stop gone. Only a sent stop keeps the
    /// movie.
    #[tokio::test]
    async fn a_recorder_whose_tab_is_gone_discards_its_movie() {
        let (_chromium, context) = launched().await;
        let dir = tempfile::tempdir().unwrap();
        let record_until = async |file: &str, end: fn(tokio::sync::oneshot::Sender<()>)| {
            let file = dir.path().join(file);
            let mut movie = movie::Movie::create(&file, MAX_RECORDING).unwrap();
            // The headers of a 1x1 JPEG.
            let jpeg = b"\xFF\xD8\xFF\xC0\0\x0B\x08\0\x01\0\x01\x01\0\0\0\xFF\xD9";
            movie.push(jpeg, Duration::ZERO).unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            end(stop);
            record(
                context.cdp.clone(),
                "none".into(),
                (
                    context.cdp.route("none", "Page.screencastFrame"),
                    Arc::default(),
                ),
                movie,
                (file, Instant::now()),
                stopped,
            )
            .await
        };
        let kept = record_until("kept.mov", |stop| stop.send(()).unwrap()).await;
        assert_eq!(kept.unwrap().frames, 1);
        let gone = record_until("gone.mov", drop).await;
        assert!(gone.is_err(), "{gone:?}");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["kept.mov"]);
    }

    /// #682: a page that closes itself sends one `Closed` and leaves the
    /// list without anyone listing first; its client's close still succeeds.
    #[tokio::test]
    async fn a_page_that_closes_itself_sends_one_closed() {
        let (_chromium, context) = launched().await;
        let kept = context.open_tab(None).await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        let mut events = context.events().unwrap();
        let session = context.tab(&tab).await.unwrap().session.clone();
        // The reply may never come: the session goes with the page.
        let _ = context
            .cdp
            .call(
                Some(&session),
                "Runtime.evaluate",
                json!({ "expression": "window.close()" }),
            )
            .await;

        assert_eq!(closes(&mut events, &tab, Duration::from_secs(3)).await, 1);
        assert!(
            !context.tabs.lock().await.contains_key(&tab.0),
            "unregistered by the close itself"
        );
        let ids: Vec<TabId> = context
            .list_tabs()
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, [kept]);
        context.close_tab(&tab).await.unwrap();
        assert_eq!(
            closes(&mut events, &tab, Duration::from_millis(300)).await,
            0
        );
    }

    /// #682: a client's close racing the browser's close of the same page
    /// succeeds, and exactly one `Closed` goes out, whichever lands first.
    #[tokio::test]
    async fn a_close_racing_the_browser_sends_one_closed() {
        let (_chromium, context) = launched().await;
        let mut events = context.events().unwrap();
        for _ in 0..5 {
            let tab = context.open_tab(None).await.unwrap();
            let target = context.tab(&tab).await.unwrap().target.clone();
            context
                .cdp
                .send_and_forget(None, "Target.closeTarget", json!({ "targetId": target }));
            context.close_tab(&tab).await.unwrap();
            assert_eq!(closes(&mut events, &tab, Duration::from_secs(1)).await, 1);
        }
    }

    /// #682 (OCR on 17997b45): a session detached while its page lives on
    /// is no close: the tab stays registered and no `Closed` goes out.
    #[tokio::test]
    async fn a_detached_session_on_a_live_page_is_no_close() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let mut events = context.events().unwrap();
        let session = context.tab(&tab).await.unwrap().session.clone();
        context
            .cdp
            .call(
                None,
                "Target.detachFromTarget",
                json!({ "sessionId": session }),
            )
            .await
            .unwrap();
        assert_eq!(closes(&mut events, &tab, Duration::from_secs(1)).await, 0);
        assert!(context.tabs.lock().await.contains_key(&tab.0));
    }

    /// #682: unloading closes the page itself; the tab stays listed and no
    /// `Closed` goes out.
    #[tokio::test]
    async fn unloading_a_tab_sends_no_closed() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let mut events = context.events().unwrap();
        assert_eq!(
            context.unload_idle(Duration::ZERO).await.unwrap(),
            std::slice::from_ref(&tab)
        );
        assert_eq!(closes(&mut events, &tab, Duration::from_secs(1)).await, 0);
        let ids: Vec<TabId> = context
            .list_tabs()
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, [tab]);
    }

    /// #48: closing a page erases its sessionStorage; a tab that loads again
    /// finds it in place before its page's own scripts run.
    #[tokio::test]
    async fn an_unloaded_tab_gets_its_session_storage_back() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // A page that finds `consume` takes the items and moves on.
            let page = "<script>document.title = 'seen=' + sessionStorage.getItem('k'); \
                if (sessionStorage.getItem('consume')) { sessionStorage.clear(); \
                location.replace('/?after'); }</script>";
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(&url)).await.unwrap();
        let session = context.tab(&tab).await.unwrap().session.clone();
        let run = |expression: &str| {
            let params = json!({ "expression": expression, "returnByValue": true });
            context.cdp.call(Some(&session), "Runtime.evaluate", params)
        };
        // `length` is shadowed by a member of `Storage`; it is kept too.
        run("sessionStorage.setItem('k', 'v'); sessionStorage.setItem('length', 'x')")
            .await
            .unwrap();
        assert_eq!(
            context.unload_idle(Duration::ZERO).await.unwrap(),
            std::slice::from_ref(&tab)
        );

        let session = context.tab(&tab).await.unwrap().session.clone();
        assert_eq!(context.tab_info(&tab).await.unwrap().title, "seen=v");
        let read = json!({
            "expression": "[sessionStorage.length, sessionStorage.getItem('length')].join()",
            "returnByValue": true,
        });
        let reply = (context.cdp)
            .call(Some(&session), "Runtime.evaluate", read)
            .await
            .unwrap();
        assert_eq!(reply["result"]["value"], "2,x");

        // A navigation of the unloaded tab within the origin keeps it too.
        assert_eq!(
            context.unload_idle(Duration::ZERO).await.unwrap(),
            std::slice::from_ref(&tab)
        );
        context
            .navigate(&tab, &format!("{url}?again"))
            .await
            .unwrap();
        assert_eq!(context.tab_info(&tab).await.unwrap().title, "seen=v");

        // Written back once: a page that takes the items and redirects
        // within the origin does not get them back there.
        let session = context.tab(&tab).await.unwrap().session.clone();
        let consume = json!({ "expression": "sessionStorage.setItem('consume', '1')" });
        (context.cdp)
            .call(Some(&session), "Runtime.evaluate", consume)
            .await
            .unwrap();
        assert_eq!(
            context.unload_idle(Duration::ZERO).await.unwrap(),
            std::slice::from_ref(&tab)
        );
        context.tab(&tab).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let info = loop {
            let info = context.tab_info(&tab).await.unwrap();
            if info.url.ends_with("?after") && info.title.starts_with("seen=") {
                break info;
            }
            assert!(Instant::now() < deadline, "{info:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(info.title, "seen=null");
    }

    /// Time a call spends using a tab is not idle time: a call longer than
    /// the idle limit leaves the tab loaded, and it unloads only after a
    /// full idle period from the end of that call (Codex review on #633).
    #[tokio::test]
    async fn a_long_call_does_not_count_as_idle() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let tab = context.open_tab(None).await.unwrap();
        let idle = Duration::from_millis(300);

        let call = context.tab(&tab).await.unwrap();
        tokio::time::sleep(2 * idle).await;
        assert!(
            context.unload_idle(idle).await.unwrap().is_empty(),
            "in use"
        );
        drop(call);
        assert!(
            context.unload_idle(idle).await.unwrap().is_empty(),
            "just used: idle starts when the call ends"
        );

        tokio::time::sleep(2 * idle).await;
        assert_eq!(context.unload_idle(idle).await.unwrap(), [tab]);
    }

    /// A tab that got input keeps its page past the idle timer until it
    /// navigates; the loaded-tab cap still unloads it (#939).
    #[tokio::test]
    async fn the_idle_timer_spares_a_tab_that_got_input() {
        let (_chromium, context) = launched().await;
        let page = "data:text/html,%3Cp%3Eone%3C/p%3E";
        let tab = context.open_tab(Some(page)).await.unwrap();
        let idle = Duration::from_millis(200);
        let key: Chord = "a".parse().unwrap();
        context.press(&tab, None, &key).await.unwrap();

        tokio::time::sleep(2 * idle).await;
        assert!(
            context.unload_idle(idle).await.unwrap().is_empty(),
            "touched"
        );

        context
            .navigate(&tab, "data:text/html,%3Cp%3Etwo%3C/p%3E")
            .await
            .unwrap();
        tokio::time::sleep(2 * idle).await;
        assert_eq!(
            context.unload_idle(idle).await.unwrap(),
            std::slice::from_ref(&tab),
            "a navigation clears it"
        );

        context.press(&tab, None, &key).await.unwrap();
        context.set_max_loaded_tabs(Some(1)).unwrap();
        context.open_tab(None).await.unwrap();
        assert_eq!(context.usage().await.unwrap().unloaded_tabs, 1, "the cap");
    }

    /// A page that opens an alert 50 ms after it loads, and records any key
    /// it receives in its text.
    const ALERTING: &str = "data:text/html,%3Cp%3Eready%3C/p%3E%3Cscript%3Ewindow.onkeydown=()=%3Edocument.querySelector('p').textContent='keyed';setTimeout(()=%3Ealert('x'),50)%3C/script%3E";

    async fn until_dialog(context: &ChromiumContext, tab: &TabId) -> Dialog {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(dialog) = context.dialog(tab).await.unwrap() {
                return dialog;
            }
            assert!(Instant::now() < deadline, "no dialog opened");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_viewport_change_resends_the_last_confirmed_value() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(None).await.unwrap();
        let confirmed = Viewport::new(393, 852, 3.0);
        context.set_viewport(&tab, Some(confirmed)).await.unwrap();
        let page = context.tab(&tab).await.unwrap();

        // Model Chromium having applied a change for which the engine has
        // no acknowledgement. A call that a dialog refuses confirms nothing.
        context
            .call(
                &page,
                "Emulation.setDeviceMetricsOverride",
                json!({ "width": 640, "height": 480, "deviceScaleFactor": 2, "mobile": false }),
            )
            .await
            .unwrap();
        context
            .viewport_becomes(&page, [640.0, 480.0])
            .await
            .unwrap();
        page.sizing.lock().await.unsure = true;
        context.cdp.send_and_forget(
            Some(&page.session),
            "Runtime.evaluate",
            json!({ "expression": "alert('resize')" }),
        );
        until_dialog(&context, &tab).await;
        let refused = context
            .set_viewport(&tab, Some(Viewport::new(640, 480, 2.0)))
            .await;
        assert!(matches!(refused, Err(EngineError::DialogOpen(_))));
        context.answer_dialog(&tab, true, None).await.unwrap();
        let [width, height, _, _, scale, _] = context.viewport_sample(&page).await.unwrap();
        assert_eq!([width, height, scale], [640.0, 480.0, 2.0]);

        context.set_viewport(&tab, Some(confirmed)).await.unwrap();
        let [width, height, _, _, scale, _] = context.viewport_sample(&page).await.unwrap();
        assert_eq!([width, height, scale], [393.0, 852.0, 3.0]);
    }

    /// A key refused under a dialog is never sent: it must not reach the
    /// page when the dialog is answered, after the caller was told no.
    /// Reads and the teardown calls that stay unguarded return, rather than
    /// waiting out the CDP timeout behind the modal.
    #[tokio::test]
    async fn a_key_under_a_dialog_is_refused_and_never_reaches_the_page() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(ALERTING)).await.unwrap();
        let dialog = until_dialog(&context, &tab).await;
        assert_eq!(
            (dialog.kind, dialog.message.as_str()),
            (DialogKind::Alert, "x")
        );
        assert!(dialog.url.starts_with("data:"), "{}", dialog.url);

        let key: Chord = "a".parse().unwrap();
        let refused = context.press(&tab, None, &key).await;
        assert!(
            matches!(refused, Err(EngineError::DialogOpen(_))),
            "{refused:?}"
        );
        let started = Instant::now();
        let read = context.snapshot(&tab).await;
        assert!(matches!(read, Err(EngineError::DialogOpen(_))), "{read:?}");
        // A recorded body is read through the blocked page too.
        let requests = context.network(&tab).await.unwrap().entries;
        if let Some(request) = requests.first() {
            let _ = context.response_body(&tab, &request.id, 100).await;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "waited on the page"
        );

        context.answer_dialog(&tab, true, None).await.unwrap();
        assert_eq!(context.dialog(&tab).await.unwrap(), None);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let page = context.snapshot(&tab).await.unwrap().text;
        assert!(page.contains("ready") && !page.contains("keyed"), "{page}");
        let none = context.answer_dialog(&tab, true, None).await;
        assert!(matches!(none, Err(EngineError::NoDialog(_))), "{none:?}");
    }

    /// How many chunks of its first file an upload left on element `r`, in
    /// the isolated world where they are kept.
    async fn staged_chunks(context: &ChromiumContext, tab: &TabId, r: &str) -> u64 {
        const COUNT: &str =
            "function () { return String(this.__clastUpload?.files?.[0]?.length ?? 0); }";
        let tab = context.tab(tab).await.unwrap();
        let node = context.element(&tab, r).await.unwrap();
        let object = context
            .isolated_element(&tab, r, &node, "probe")
            .await
            .unwrap();
        let count = context.on_isolated(&tab, &object, COUNT, json!([])).await;
        let _ = context
            .call(
                &tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": "probe" }),
            )
            .await;
        count.unwrap().parse().unwrap()
    }

    /// #855: a dialog that opens while an upload's chunks are on their way
    /// stops it, and the page cannot take the cleanup then: once the dialog
    /// is answered, the partial copy is gone from the element.
    #[tokio::test]
    async fn an_upload_a_dialog_cuts_short_leaves_no_copy_after_the_answer() {
        const INPUT: &str = "data:text/html,%3Cinput%20type=file%20aria-label=Doc%3E";
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(INPUT)).await.unwrap();
        let page = context.snapshot(&tab).await.unwrap().text;
        let line = page.lines().find(|l| l.contains(r#""Doc""#)).unwrap();
        let start = line.find("[ref=").unwrap() + 5;
        let doc = line[start..].split(']').next().unwrap().to_owned();
        let session = context.tab(&tab).await.unwrap().session.clone();
        let file = UploadFile {
            name: "big.bin".into(),
            mime: String::new(),
            bytes: vec![0; 50_000_000].into(),
        };

        let interrupt = async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while staged_chunks(&context, &tab, &doc).await == 0 {
                assert!(Instant::now() < deadline, "no chunk arrived");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let alert = json!({ "expression": "setTimeout(() => alert('mid'))" });
            context
                .cdp
                .send_and_forget(Some(&session), "Runtime.evaluate", alert);
            until_dialog(&context, &tab).await
        };
        let files = [file];
        let (uploaded, _) = tokio::join!(context.upload(&tab, &doc, &files), interrupt);
        // Opened during a chunk's call, or seen before the next one.
        assert!(
            matches!(
                uploaded,
                Err(EngineError::DialogOpen(_) | EngineError::DialogOpened(_))
            ),
            "{uploaded:?}"
        );

        context.answer_dialog(&tab, true, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while staged_chunks(&context, &tab, &doc).await != 0 {
            assert!(Instant::now() < deadline, "the partial copy stayed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A call timeout shorter than a cold start does not fail the launch:
    /// it is for page calls, not the launch probe.
    #[tokio::test]
    async fn a_short_call_timeout_does_not_fail_the_launch() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            call_timeout: Duration::from_millis(1),
            ..LaunchOptions::default()
        };
        Chromium::launch(&exe, &opts).await.unwrap();
    }

    /// A chord whose key opens a dialog releases its keys once the dialog
    /// closes, even when the dialog outlasts the CDP call timeout: releases
    /// sent behind the blocked page would be dropped, leaving keys down.
    #[tokio::test]
    async fn a_chord_that_opens_a_dialog_releases_its_keys_after_the_answer() {
        const UPS: &str = "data:text/html,%3Cp%3Eready%3C/p%3E%3Cscript%3Ewindow.onkeydown=e=%3E%7Bif(e.key==='Enter')alert('x')%7D;window.onkeyup=e=%3Edocument.querySelector('p').textContent+='%20up:'+e.key%3C/script%3E";
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            call_timeout: Duration::from_secs(2),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let tab = context.open_tab(Some(UPS)).await.unwrap();

        let key: Chord = "Shift+Enter".parse().unwrap();
        let pressed = context.press(&tab, None, &key).await;
        assert!(
            matches!(pressed, Err(EngineError::DialogOpened(_))),
            "{pressed:?}"
        );
        // Past the call timeout: the blocked keyDown's reply has failed.
        tokio::time::sleep(Duration::from_secs(3)).await;
        context.answer_dialog(&tab, true, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let page = context.snapshot(&tab).await.unwrap().text;
            if page.contains("up:Enter") && page.contains("up:Shift") {
                break;
            }
            assert!(Instant::now() < deadline, "keys left down: {page}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Unloading would lose the dialog, so a tab that has one open stays.
    #[tokio::test]
    async fn a_tab_with_an_open_dialog_is_not_unloaded() {
        let (_chromium, context) = launched().await;
        let tab = context.open_tab(Some(ALERTING)).await.unwrap();
        until_dialog(&context, &tab).await;
        let idle = Duration::from_millis(200);
        tokio::time::sleep(2 * idle).await;
        assert!(context.unload_idle(idle).await.unwrap().is_empty());
        assert!(context.dialog(&tab).await.unwrap().is_some());
        context.answer_dialog(&tab, true, None).await.unwrap();
        tokio::time::sleep(2 * idle).await;
        assert_eq!(context.unload_idle(idle).await.unwrap(), [tab]);
    }

    /// A tab whose unload is still closing its page counts as loaded: a
    /// load under the cap waits for that close instead of passing it, and
    /// when the close fails and the tab comes back, it unloads the tab
    /// properly first (Codex review on #635).
    #[tokio::test]
    async fn a_tab_still_unloading_counts_against_the_budget() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(None).await.unwrap();

        // Park `a` as an unload does before it closes the page, holding
        // its lock as the unload would.
        let lock: Arc<Mutex<()>> = Arc::default();
        let held = lock.clone().lock_owned().await;
        let live = {
            let mut registry = context.tabs.lock().await;
            let Some(Slot::Live(tab)) = registry.remove(&a.0) else {
                panic!("a is loaded")
            };
            let parked = Parked {
                info: TabInfo {
                    url: "about:blank".into(),
                    title: String::new(),
                    revision: tab.revision.get(),
                    can_go_back: false,
                    can_go_forward: false,
                    opener: None,
                },
                refs: Refs::default(),
                log: tab.log.clone(),
                restoring: lock.clone(),
                restoring_page: Weak::new(),
                loading: Arc::default(),
                closing: true,
                session_storage: None,
                viewport: None,
                media: MediaFeatures::default(),
                device: DeviceEmulation::default(),
                network: NetworkConditions::default(),
                setup: Arc::default(),
                rules: Arc::default(),
            };
            registry.insert(a.0.clone(), Slot::Unloaded(Box::new(parked)));
            tab
        };
        assert_eq!(context.usage().await.unwrap().loaded_tabs, 1);
        let opening = tokio::spawn({
            let context = context.clone();
            async move { context.open_tab(None).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!opening.is_finished(), "admitted while a's page is open");

        // The close failed: `a` is back, loaded. The open must unload it.
        context
            .tabs
            .lock()
            .await
            .insert(a.0.clone(), Slot::Live(live));
        drop(held);
        let b = opening.await.unwrap().unwrap();
        let usage = context.usage().await.unwrap();
        assert_eq!((usage.loaded_tabs, usage.unloaded_tabs), (1, 1));
        assert!(matches!(
            context.slot(&a, |s| s.holds_page()).await,
            Ok(false)
        ));
        assert!(matches!(
            context.slot(&b, |s| s.holds_page()).await,
            Ok(true)
        ));
    }

    /// #617: a call that waited for an earlier unload's lock waits for the
    /// later one's too, or it would restore the tab without the rules
    /// changed meanwhile.
    #[tokio::test]
    async fn a_restore_waits_for_the_lock_of_the_latest_unload() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(None).await.unwrap();
        let other = context.open_tab(None).await.unwrap();
        context.close_tab(&other).await.unwrap();
        let relock = async || {
            let lock: Arc<Mutex<()>> = Arc::default();
            let held = lock.clone().lock_owned().await;
            let mut registry = context.tabs.lock().await;
            let Some(Slot::Unloaded(parked)) = registry.get_mut(&a.0) else {
                panic!("a is unloaded")
            };
            parked.restoring = lock;
            held
        };
        let first = relock().await;
        let restoring = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move { context.tab(&a).await.map(drop) }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let second = relock().await;
        drop(first);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!restoring.is_finished(), "restored under the old lock");
        let rule = json!({ "url": "*", "action": "block" });
        let rule = RuleChange::Add(serde_json::from_value(rule).unwrap());
        if let Some(Slot::Unloaded(p)) = context.tabs.lock().await.get_mut(&a.0) {
            lock_rules(&p.rules).change(rule).unwrap();
        }
        drop(second);
        restoring.await.unwrap().unwrap();
        let listed = context.change_request_rules(&a, RuleChange::List).await;
        assert_eq!(listed.unwrap().unwrap().rules.len(), 1);
    }

    async fn capped_context(max: usize) -> (Chromium, Arc<ChromiumContext>) {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = Arc::new(chromium.create_context().await.unwrap());
        context.set_max_loaded_tabs(Some(max)).unwrap();
        (chromium, context)
    }

    /// #1050: the release of a click waits for the last link's tab, and one
    /// dropped meanwhile still comes up. A key dropped there never went down.
    #[tokio::test]
    async fn a_click_dropped_while_it_waits_leaves_no_button_down() {
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            adopt_popups: true,
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let page = "data:text/html,<title>-</title><body style=height:90vh><script>\
            for (const k of ['mousedown','mouseup','keydown','keyup'])\
            addEventListener(k, () => { document.title += k + '-' })</script>";
        let tab = context.open_tab(Some(page)).await.unwrap();
        let title = async || context.tab_info(&tab).await.unwrap().title;
        let press = Press {
            platform: true,
            ..Press::default()
        };
        let down = DriveInput::Down {
            at: [50., 50.],
            count: 1,
        };
        let up = DriveInput::Up {
            at: [50., 50.],
            count: 1,
        };
        context
            .drive_press(&tab, &down, press, false)
            .await
            .unwrap();
        let turn = context.linking.clone().lock_owned().await;
        let waits = Duration::from_millis(200);
        let released = context.drive_press(&tab, &up, press, false);
        (tokio::time::timeout(waits, released).await).expect_err("another click is under way");
        let key = DriveInput::Key("Mod+Enter".parse().unwrap());
        let pressed = context.drive_press(&tab, &key, Press::default(), false);
        (tokio::time::timeout(waits, pressed).await).expect_err("another click is under way");
        drop(turn);
        tokio::time::sleep(waits).await;
        assert_eq!(title().await, "-mousedown-mouseup-");
    }

    /// #1050: a link's page names no opener, and neither do the pages this
    /// service makes, those from before anybody listened and those gone again.
    #[test]
    fn a_page_without_an_opener_belongs_to_the_link_that_asked_for_it() {
        let event = |session: Option<&str>, method: &str, params: Value| cdp::Event {
            session: session.map(str::to_owned),
            method: method.into(),
            params,
        };
        let link = |session: &str, allowed: bool| {
            let params = json!({ "userGesture": allowed });
            event(Some(session), cdp::LINK_OPENS, params)
        };
        let created = |target: &str, url: &str| {
            let info = json!({
                "targetId": target, "type": "page", "url": url, "browserContextId": "c",
            });
            let params = json!({ "targetInfo": info });
            event(None, "Target.targetCreated", params)
        };
        let destroyed = |target: &str| {
            let params = json!({ "targetId": target });
            event(None, "Target.targetDestroyed", params)
        };
        let tab = |id: &str| Some(TabId(id.into()));
        let none = OwnPages::default();
        let mut opens = Opens::new("c");
        opens.live("page-a", TabId("t1".into()), "a".into(), Default::default());
        opens.live("page-b", TabId("t2".into()), "b".into(), Default::default());

        for heard in [
            created("before", "about:blank"),
            created("gone", ""),
            destroyed("gone"),
            created("own", ""),
            link("a", true),
            created("clicked", ""),
        ] {
            opens.hear(&heard);
        }
        // The page of a call under way can be there before its reply.
        let making = OwnPages {
            making: 1,
            ..OwnPages::default()
        };
        assert!(opens.match_links(&making), "looks again");
        assert!(!opens.heard("clicked"));
        let own = OwnPages {
            making: 0,
            made: vec![("own".into(), Instant::now())],
        };
        assert!(!opens.match_links(&own));
        assert_eq!(opens.allowed("clicked"), tab("t1"));
        for other in ["before", "gone", "own"] {
            assert!(!opens.heard(other), "{other}");
        }

        // The page can come first, and a script's click opens nothing.
        opens.hear(&created("early", ""));
        assert!(!opens.match_links(&none) && !opens.heard("early"));
        opens.hear(&link("b", false));
        opens.match_links(&none);
        assert_eq!((opens.heard("early"), opens.allowed("early")), (true, None));

        // Held before its first script only after its link was matched, and
        // one that nobody heard being made.
        let attached = |target: &str| {
            let info = json!({ "targetId": target, "url": "", "browserContextId": "c" });
            let params = json!({
                "sessionId": format!("s-{target}"), "waitingForDebugger": true, "targetInfo": info,
            });
            event(None, "Target.attachedToTarget", params)
        };
        opens.hear(&link("a", true));
        opens.hear(&created("late", ""));
        opens.match_links(&none);
        opens.hear(&attached("late"));
        opens.hear(&link("a", true));
        opens.hear(&attached("unheard"));
        opens.match_links(&none);
        for target in ["late", "unheard"] {
            assert_eq!(opens.allowed(target), tab("t1"), "{target}");
            assert_eq!(opens.paused[target].0, format!("s-{target}"));
        }
        assert!(opens.unwanted.is_empty());

        // A link in another context is none of this one's, and lets go of
        // what waited for it.
        opens.hear(&link("elsewhere", true));
        opens.hear(&attached("other"));
        assert!(!opens.match_links(&none));
        assert_eq!(opens.unwanted, [("other".into(), "s-other".into())]);
        assert!(opens.links.is_empty() && !opens.heard("other"));
        opens.lone.clear();

        // Nor does an earlier link that got no page.
        let blocked = Instant::now() - LINK_HEARD_FOR;
        opens.links.push(("a".into(), Some(true), 0, blocked));
        opens.hear(&link("b", true));
        opens.hear(&created("next", ""));
        opens.match_links(&none);
        assert_eq!(opens.allowed("next"), tab("t2"));

        // Nothing says which page is whose: no tab gets the other one's.
        for heard in [
            link("a", true),
            link("b", true),
            created("first", ""),
            created("second", ""),
        ] {
            opens.hear(&heard);
        }
        opens.match_links(&none);
        assert_eq!(opens.allowed("first"), None);
        assert_eq!(opens.allowed("second"), None);
    }

    /// #534: each popup takes the allowance of its own open and names
    /// its own opener, as the pinned Chromium sends them.
    #[test]
    fn a_popup_pairs_with_its_own_open() {
        let event = |session: Option<&str>, method: &str, params: Value| cdp::Event {
            session: session.map(str::to_owned),
            method: method.into(),
            params,
        };
        let open = |session: &str, allowed: bool| {
            event(
                Some(session),
                "Page.windowOpen",
                json!({ "userGesture": allowed }),
            )
        };
        let created = |target: &str, opener: &str| {
            event(
                None,
                "Target.targetCreated",
                json!({ "targetInfo": { "targetId": target, "openerId": opener } }),
            )
        };
        let tab = |id: &str| Some(TabId(id.into()));
        let mut opens = Opens::default();
        opens.live("page-a", TabId("t1".into()), "a".into(), Default::default());
        opens.live("page-b", TabId("t2".into()), "b".into(), Default::default());

        // One click, two window.open calls: the second gets nothing.
        opens.hear(&open("a", true));
        opens.hear(&created("one", "page-a"));
        opens.hear(&open("a", false));
        opens.hear(&created("two", "page-a"));
        assert_eq!(opens.allowed("two"), None);
        assert_eq!(opens.allowed("one"), tab("t1"));

        // A page's own open in one tab while a click opens in another.
        opens.hear(&open("b", false));
        opens.hear(&open("a", true));
        opens.hear(&created("background", "page-b"));
        opens.hear(&created("clicked", "page-a"));
        assert_eq!(opens.allowed("background"), None);
        assert_eq!(opens.allowed("clicked"), tab("t1"));

        // Opens no popup followed allow nothing later.
        opens.hear(&open("a", true));
        opens.hear(&open("a", false));
        opens.hear(&created("late", "page-a"));
        assert_eq!(opens.allowed("late"), None);
        opens.hear(&open("a", false));
        opens.hear(&open("a", true));
        opens.hear(&created("after", "page-a"));
        assert_eq!(opens.allowed("after"), tab("t1"));

        // A popup that opened a tab and closed still names it, though the
        // browser now names its opener's opener.
        opens.hear(&open("a", true));
        opens.hear(&created("step", "page-a"));
        assert_eq!(opens.allowed("step"), tab("t1"));
        opens.live("step", TabId("t3".into()), "s".into(), Default::default());
        opens.hear(&open("s", true));
        opens.hear(&created("next", "step"));
        assert_eq!(opens.allowed("next"), tab("t3"));

        assert_eq!(opens.allowed("unheard"), None, "a popup after a lag");
        opens.hear(&open("x", true));
        opens.hear(&created("stranger", "never-live"));
        assert_eq!(opens.allowed("stranger"), None, "an opener never seen");
    }

    /// #534: a popup whose opener closed is still one, though the browser
    /// no longer names an opener for it.
    #[test]
    fn a_popup_whose_opener_closed_is_still_one() {
        let mut opens = Opens::default();
        opens.hear(&cdp::Event {
            session: None,
            method: "Target.targetCreated".into(),
            params: json!({ "targetInfo": { "targetId": "report", "openerId": "launcher" } }),
        });
        let page = |target: &str, opener: Option<&str>| {
            let mut info = json!({ "targetId": target, "browserContextId": "c", "type": "page" });
            if let Some(opener) = opener {
                info["openerId"] = opener.into();
            }
            info
        };
        let reply = json!({ "targetInfos": [
            page("tab", None),
            page("report", None),
            page("listed", Some("tab")),
            page("other", Some("tab")).as_object().cloned().map(|mut o| {
                o.insert("browserContextId".into(), "d".into());
                Value::Object(o)
            }).unwrap(),
        ] });
        let mut seen = HashSet::from(["gone".to_owned(), "listed".to_owned()]);
        let popups = opens.undecided(&reply, "c", &mut seen).unwrap();
        assert_eq!(popups, ["report"]);
        assert_eq!(seen, HashSet::from(["listed".to_owned()]));

        // Heard long ago, still listed, still undecided: still a popup.
        opens.created[0].3 -= POPUP_HEARD_FOR * 2;
        opens.forget_old();
        let popups = opens.undecided(&reply, "c", &mut seen).unwrap();
        assert_eq!(popups, ["report"]);
        // Its decision holds when asked again, as after a failed close.
        assert_eq!(opens.allowed("report"), None);
        assert_eq!(opens.allowed("report"), None);
        opens.settle("report");
        assert!(!opens.heard("report"));
        // Once the browser no longer lists it, an old one goes.
        opens.hear(&cdp::Event {
            session: None,
            method: "Target.targetCreated".into(),
            params: json!({ "targetInfo": { "targetId": "brief", "openerId": "launcher" } }),
        });
        opens.created[0].3 -= POPUP_HEARD_FOR * 2;
        opens.undecided(&reply, "c", &mut seen).unwrap();
        assert!(!opens.heard("brief"));
    }

    /// #534: a refused popup is reported once, also when only a later scan
    /// shows that its close ran.
    #[test]
    fn a_refused_popup_is_reported_once_it_is_gone() {
        let mut opens = Opens::default();
        opens.live("page-a", TabId("t1".into()), "a".into(), Default::default());
        opens.hear(&cdp::Event {
            session: None,
            method: "Target.targetCreated".into(),
            params: json!({ "targetInfo": { "targetId": "popup", "openerId": "page-a" } }),
        });
        let listed = json!({ "targetInfos": [{ "targetId": "popup" }] });
        let gone = json!({ "targetInfos": [] });
        opens.refuse("popup", &listed);
        assert!(opens.refused_gone(&listed).is_empty(), "still open");
        // Its end wakes a scan, should the close's own have failed.
        let destroyed = |target: &str| cdp::Event {
            session: None,
            method: "Target.targetDestroyed".into(),
            params: json!({ "targetId": target }),
        };
        assert!(!opens.hear(&destroyed("other")));
        assert!(opens.hear(&destroyed("popup")));
        assert_eq!(opens.refused_gone(&gone), [TabId("t1".into())]);
        assert!(opens.refused_gone(&gone).is_empty(), "reported once");
    }

    /// #534: a popup not heard, as after a lag, is reported to the opener
    /// the browser lists for it; a heard one only to the opener heard.
    #[test]
    fn a_refused_popup_is_reported_to_a_certain_opener_only() {
        let mut opens = Opens::default();
        opens.live("page-a", TabId("t1".into()), "a".into(), Default::default());
        opens.hear(&cdp::Event {
            session: None,
            method: "Target.targetCreated".into(),
            params: json!({ "targetInfo": { "targetId": "heard", "openerId": "never-live" } }),
        });
        let reply = json!({ "targetInfos": [
            { "targetId": "missed", "openerId": "page-a" },
            { "targetId": "stranger", "openerId": "never-live" },
            { "targetId": "heard", "openerId": "page-a" },
        ] });
        for target in ["missed", "stranger", "heard"] {
            opens.refuse(target, &reply);
        }
        // A retry after its opener closed lists another; the first holds.
        opens.live("page-b", TabId("t2".into()), "b".into(), Default::default());
        let later = json!({ "targetInfos": [{ "targetId": "missed", "openerId": "page-b" }] });
        opens.refuse("missed", &later);
        let gone = json!({ "targetInfos": [] });
        assert_eq!(opens.refused_gone(&gone), [TabId("t1".into())]);
    }

    /// #534: a refusal reaches an opener that was unloaded to make room,
    /// and none that closed.
    #[tokio::test]
    async fn an_unloaded_opener_hears_of_its_refusal() {
        let (_chromium, context) = capped_context(1).await;
        let opener = context.open_tab(None).await.unwrap();
        context.open_tab(None).await.unwrap();
        assert!(matches!(
            context.tabs.lock().await[&opener.0],
            Slot::Unloaded(_)
        ));
        let mut events = context.events().unwrap();
        context.report_refused(&opener).await;
        let event = events.try_recv().unwrap();
        assert_eq!(
            (event.tab, event.kind),
            (opener.clone(), TabEventKind::PopupRefused)
        );
        context.close_tab(&opener).await.unwrap();
        while events.try_recv().is_ok() {}
        context.report_refused(&opener).await;
        assert!(events.try_recv().is_err());
    }

    /// #546: a popup of the context that the browser holds before its first
    /// script waits for its scan; every other held page is let go.
    #[test]
    fn only_a_popup_of_the_context_waits_for_its_scan() {
        let attached = |session: &str, target: &str, context: &str, opener: bool, waiting| {
            let mut info = json!({ "targetId": target, "browserContextId": context });
            if opener {
                info["openerId"] = "page-a".into();
            }
            cdp::Event {
                session: None,
                method: "Target.attachedToTarget".into(),
                params: json!({
                    "sessionId": session, "targetInfo": info, "waitingForDebugger": waiting,
                }),
            }
        };
        let mut opens = Opens::new("c");
        assert!(opens.hear(&attached("s1", "popup", "c", true, true)));
        assert!(opens.hear(&attached("s2", "fresh-tab", "c", false, true)));
        // Another context's page is its own scan's, and a session this
        // service attached to a page that runs already is no one's to end.
        assert!(!opens.hear(&attached("s3", "popup-elsewhere", "d", true, true)));
        assert!(!opens.hear(&attached("s4", "own-session", "c", true, false)));
        assert_eq!(opens.paused["popup"].0, "s1");
        assert_eq!(opens.paused.len(), 1);
        assert_eq!(opens.unwanted, [("fresh-tab".into(), "s2".into())]);

        // A popup listed before its held session came waits for it; once
        // that wait is over, it is attached to as any page.
        let created = |target: &str, opener: &str| cdp::Event {
            session: None,
            method: "Target.targetCreated".into(),
            params: json!({ "targetInfo": { "targetId": target, "openerId": opener } }),
        };
        opens.hear(&created("early", "page-a"));
        assert!(opens.awaits_session("early"));
        opens.created.last_mut().unwrap().3 -= POPUP_SESSION_WAIT * 2;
        assert!(!opens.awaits_session("early"));
        assert!(!opens.awaits_session("never-heard"));

        // One no scan decided on is let go once it is old.
        opens.paused.get_mut("popup").unwrap().1 -= POPUP_HEARD_FOR * 2;
        opens.forget_old();
        assert!(opens.paused.is_empty());
        assert_eq!(opens.unwanted[1], ("popup".into(), "s1".into()));
    }

    /// #534: a tab is known to adoption from its attach on, so one that
    /// opens a popup and closes before any scan still names it.
    #[tokio::test]
    async fn an_attached_tab_is_known_to_adoption_at_once() {
        let (_chromium, context) = capped_context(4).await;
        *context.attached.lock().unwrap() = Some(Vec::new());
        let tab = context.open_tab(None).await.unwrap();
        let target = match &context.tabs.lock().await[&tab.0] {
            Slot::Live(t) => t.target.clone(),
            Slot::Unloaded(_) => panic!("just opened"),
        };
        let attached = context.attached.lock().unwrap().clone().unwrap();
        let known: Vec<_> = attached
            .iter()
            .map(|(t, id, ..)| (t.clone(), id.clone()))
            .collect();
        assert_eq!(known, [(target, tab)]);
    }

    /// Its opener is gone before the popup is registered, and typed after it.
    #[tokio::test]
    async fn a_popup_hides_what_its_closed_opener_and_that_ones_opener_held() {
        let (_chromium, context) = capped_context(4).await;
        *context.attached.lock().unwrap() = Some(Vec::new());
        let first = context.open_tab(None).await.unwrap();
        let types = async |tab: &TabId, value: &str| {
            let held = held(&context.log(tab).await.unwrap());
            let report = json!(["f", value, true]).to_string();
            held.own.lock().unwrap().record(&report);
        };
        let mut opens = Opens::default();
        for (target, id, session, held) in context.attached.lock().unwrap().take().unwrap() {
            opens.live(&target, id, session, held);
        }
        *context.attached.lock().unwrap() = Some(Vec::new());
        types(&first, "Hunter22").await;
        context.close_tab(&first).await.unwrap();

        let register = async |opener: (TabId, evidence::Held)| {
            let new = json!({ "url": "about:blank", "browserContextId": context.context });
            let new = context.cdp.call(None, "Target.createTarget", new).await;
            let target = str_field(&new.unwrap(), "targetId").unwrap();
            let admission = context.admit(Duration::ZERO).await.unwrap();
            let registered = context.register_target(target, admission, Some(opener), false, None);
            registered.await.unwrap().0
        };
        let popup = register((first.clone(), opens.held(&first))).await;
        types(&popup, "Other333").await;
        // As it was queued when it was attached, before its opener was known.
        let queued = context.attached.lock().unwrap().take().unwrap();
        let (.., from) = queued.into_iter().next().unwrap();
        let next = register((popup.clone(), from)).await;
        types(&popup, "Later444").await;
        let holds = async |tab| context.typed_passwords(tab).await.unwrap();
        assert_eq!(holds(&popup).await, ["Hunter22", "Later444", "Other333"]);
        assert_eq!(holds(&next).await, ["Hunter22", "Later444", "Other333"]);
    }

    /// #534: a popup still names its opener in the next browser.
    #[tokio::test]
    async fn a_carried_popup_keeps_its_opener() {
        let (first, context) = capped_context(4).await;
        let opener = context.open_tab(None).await.unwrap();
        let popup = context.open_tab(None).await.unwrap();
        context
            .openers_lock()
            .insert(popup.0.clone(), opener.clone());
        let carried = context.carry().await.unwrap();
        drop((context, first));

        let (_next, adopting) = capped_context(4).await;
        adopting.adopt_unloaded(carried).await.unwrap();
        let openers: Vec<_> = (adopting.list_tabs().await.unwrap())
            .into_iter()
            .map(|(id, info)| (id, info.opener))
            .collect();
        assert_eq!(openers, [(opener.clone(), None), (popup, Some(opener))]);
    }

    /// #25: every kind of cookie a context holds comes back as it was in a
    /// context of the next browser, and in no other context there.
    #[tokio::test]
    async fn carried_cookies_come_back_as_they_were_in_the_next_browser() {
        let (first, context) = capped_context(4).await;
        let cookies = json!([
            { "name": "host", "value": "1", "url": "http://a.test:8080/p", "httpOnly": true },
            { "name": "dom", "value": "2", "domain": ".a.test", "path": "/", "expires": 4e9 },
            { "name": "strict", "value": "3", "url": "https://a.test/", "secure": true, "sameSite": "Strict" },
            // Set over HTTPS on another port without `Secure`: HTTP gets it too.
            {
                "name": "port", "value": "5", "url": "http://a.test/", "secure": false,
                "sourceScheme": "Secure", "sourcePort": 8443,
            },
            {
                "name": "part", "value": "4", "url": "https://b.test/", "secure": true, "sameSite": "None",
                "sourceScheme": "Secure", "sourcePort": 8444,
                "partitionKey": { "topLevelSite": "https://a.test", "hasCrossSiteAncestor": true },
            },
        ]);
        let jar = |cdp: Arc<Cdp>, context: String| async move {
            let reply = cdp
                .call(
                    None,
                    "Storage.getCookies",
                    json!({ "browserContextId": context }),
                )
                .await
                .unwrap();
            let fields = [
                "name", "value", "domain", "path", "expires", "httpOnly", "secure",
            ];
            let more = [
                "session",
                "sameSite",
                "partitionKey",
                "sourceScheme",
                "sourcePort",
            ];
            let mut list: Vec<Value> = reply["cookies"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    let keep = fields.iter().chain(&more);
                    keep.map(|k| (k.to_string(), c.get(*k).cloned().unwrap_or(Value::Null)))
                        .collect::<serde_json::Map<_, _>>()
                        .into()
                })
                .collect();
            list.sort_by_key(|c: &Value| c["name"].as_str().unwrap().to_owned());
            list
        };
        context
            .cdp
            .call(
                None,
                "Storage.setCookies",
                json!({ "cookies": cookies, "browserContextId": context.context }),
            )
            .await
            .unwrap();
        let before = jar(context.cdp.clone(), context.context.clone()).await;
        assert_eq!(before.len(), 5, "{before:#?}");
        let port = before.iter().find(|c| c["name"] == "port").unwrap();
        let seeded = (&port["secure"], &port["sourceScheme"], &port["sourcePort"]);
        assert_eq!(seeded, (&json!(false), &json!("Secure"), &json!(8443)));
        let part = before.iter().find(|c| c["name"] == "part").unwrap();
        assert_eq!(part["sourcePort"], 8444);
        let carried = context.carry().await.unwrap();
        drop((context, first));

        let (next, adopting) = capped_context(4).await;
        let other = next.create_context().await.unwrap();
        adopting.adopt_unloaded(carried.clone()).await.unwrap();
        let after = jar(adopting.cdp.clone(), adopting.context.clone()).await;
        assert_eq!(after, before);
        // Another context of the same browser gets none of it.
        assert!(
            jar(other.cdp.clone(), other.context.clone())
                .await
                .is_empty()
        );

        // A cookie the browser refuses costs only itself.
        let mut bad = carried;
        bad.site_data
            .cookies
            .push(json!({ "name": "", "value": "", "domain": "", "path": "", "session": true }));
        let third = next.create_context().await.unwrap();
        third.adopt_unloaded(bad).await.unwrap();
        assert_eq!(jar(third.cdp.clone(), third.context.clone()).await, before);
    }

    /// An HTTP proxy that answers every request itself and records the host
    /// and `Cookie` header of each request for `/`.
    async fn cookie_proxy() -> (String, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let record = record.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let mut target = String::new();
                    let mut cookie = String::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.is_empty() {
                            break;
                        }
                        if target.is_empty() {
                            target = line.split(' ').nth(1).unwrap_or_default().to_owned();
                        } else if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("cookie")
                        {
                            cookie = value.trim().to_owned();
                        }
                    }
                    if let Some(host) = target
                        .strip_prefix("http://")
                        .and_then(|t| t.strip_suffix('/'))
                    {
                        record.lock().unwrap().push((host.to_owned(), cookie));
                    }
                    let reply = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = write.write_all(reply.as_bytes()).await;
                });
            }
        });
        (address, seen)
    }

    /// #106: a copied host-only cookie reaches its host and not the host's
    /// subdomains, a replacement Chromium refuses counts as refused even
    /// with the value it was meant to have, and deleted cookies are gone.
    #[tokio::test]
    async fn copied_cookies_reach_their_hosts_and_refusals_count() {
        let (proxy, seen) = cookie_proxy().await;
        let (chromium, _) = capped_context(4).await;
        let context = chromium
            .context_with(json!({ "disposeOnDetach": false, "proxyServer": proxy }))
            .await
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let cookie = |name: &str, domain: &str, expires: Option<i64>| Cookie {
            name: name.into(),
            value: "same".into(),
            domain: domain.into(),
            path: "/".into(),
            expires,
            secure: false,
            http_only: true,
            same_site: Some(clast_browser_engine::SameSite::Lax),
        };
        assert_eq!(
            context.copy_cookies(&[]).await.unwrap(),
            CookieCopy::default()
        );

        let sid = cookie("sid", "auth.example.test", None);
        let pref = cookie("pref", ".auth.example.test", Some(now + 3600));
        // Past the 400-day cap: written and compared as the cap.
        let long = cookie("long", "auth.example.test", Some(now + 3650 * 86_400));
        let copied = context
            .copy_cookies(&[sid.clone(), pref.clone(), long.clone()])
            .await
            .unwrap();
        assert_eq!(copied.copied, vec![sid.key(), pref.key(), long.key()]);
        assert!(copied.refused.is_empty());

        let visit = |host: &'static str| {
            let context = &context;
            let seen = seen.clone();
            async move {
                let tab = context
                    .open_tab(Some(&format!("http://{host}/")))
                    .await
                    .unwrap();
                context.close_tab(&tab).await.unwrap();
                let seen = seen.lock().unwrap();
                let (_, cookie) = seen.iter().rev().find(|(h, _)| h == host).unwrap();
                let mut names: Vec<&str> = cookie
                    .split("; ")
                    .filter_map(|c| c.split_once('=').map(|(n, _)| n))
                    .collect();
                names.sort_unstable();
                names.join(" ")
            }
        };
        assert_eq!(visit("auth.example.test").await, "long pref sid");
        assert_eq!(visit("child.auth.example.test").await, "pref");

        // The workspace already holds `keep`; a replacement with the same
        // value and attributes, only an expiry Chromium will not keep (one
        // past), is refused. Chromium takes any valid replacement, so a
        // session flag alone cannot be refused here; the SDK tests cover
        // that with the fake engine.
        let seeded = json!([{
            "name": "keep", "value": "same", "url": "http://auth.example.test/",
            "httpOnly": true, "sameSite": "Lax", "expires": now + 7200,
        }]);
        context
            .cdp
            .call(
                None,
                "Storage.setCookies",
                json!({ "cookies": seeded, "browserContextId": context.context }),
            )
            .await
            .unwrap();
        let expired = cookie("keep", "auth.example.test", Some(now - 60));
        let refused = context.copy_cookies(&[expired]).await.unwrap();
        assert!(refused.copied.is_empty(), "{refused:?}");
        assert_eq!(refused.refused, ["keep"]);

        // A sleep checkpoint without them, and the context without them.
        let owned = [sid.key(), pref.key()];
        let mut carried = context.carry().await.unwrap();
        Chromium::forget_cookies(&mut carried.site_data, &owned);
        let kept: Vec<&str> = carried
            .site_data
            .cookies
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(kept, ["long"]);
        context.delete_cookies(&owned).await.unwrap();
        assert_eq!(visit("auth.example.test").await, "long");
        assert_eq!(visit("child.auth.example.test").await, "");

        // A domain in another case is copied as Chromium keeps it,
        // lowercase, and owned under that key.
        let mixed = cookie("mixed", "Auth.Example.test", None);
        let copied = context.copy_cookies(&[mixed]).await.unwrap();
        let lower = cookie("mixed", "auth.example.test", None).key();
        assert_eq!(copied.copied, std::slice::from_ref(&lower), "{copied:?}");
        assert_eq!(visit("auth.example.test").await, "long mixed");

        // Prefixed cookies, `HttpOnly` ones included, delete too.
        let prefixed = |name: &str| Cookie {
            secure: true,
            ..cookie(name, "auth.example.test", None)
        };
        let names = ["__Host-Http-a", "__Http-b", "__Host-c", "__Secure-d"];
        let cookies: Vec<Cookie> = names.iter().map(|n| prefixed(n)).collect();
        let keys: Vec<CookieKey> = cookies.iter().map(Cookie::key).collect();
        let copied = context.copy_cookies(&cookies).await.unwrap();
        assert_eq!(copied.copied, keys, "{copied:?}");
        context.delete_cookies(&keys).await.unwrap();
        context.delete_cookies(&[lower]).await.unwrap();
        let reply = context
            .cdp
            .call(
                None,
                "Storage.getCookies",
                json!({ "browserContextId": context.context }),
            )
            .await
            .unwrap();
        let left: Vec<&str> = reply["cookies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(left, ["long"]);
    }

    /// Dropping the last handle disposes the context in the browser, so an
    /// ended session leaves no cookies or storage behind (#905).
    #[tokio::test]
    async fn dropping_a_context_disposes_it_in_the_browser() {
        let (chromium, context) = capped_context(4).await;
        context.open_tab(None).await.unwrap();
        is_disposed_once_dropped(&chromium, context).await;
    }

    /// Also when a dialog nobody answers cut an element's screenshot short:
    /// what waits for the page to be back does not keep the context.
    #[tokio::test]
    async fn a_dialog_during_a_screenshot_keeps_no_dropped_context() {
        let (chromium, context) = capped_context(4).await;
        let page = "data:text/html,<div id=part style='overflow:auto;height:100px'>\
                    <div style='height:900px'></div><button>Pay</button></div>\
                    <script>part.onscroll = () => alert('Sure?')</script>";
        let tab = context.open_tab(Some(page)).await.unwrap();
        let text = context.snapshot(&tab).await.unwrap().text;
        let r = text.split("[ref=").nth(1).unwrap().split(']').next();
        let element = Area::Element(r.unwrap().to_owned());
        let shot = context.screenshot(&tab, &element).await;
        let dialog = matches!(
            shot,
            Err(EngineError::DialogOpened(_) | EngineError::DialogOpen(_))
        );
        assert!(dialog, "{shot:?}");
        is_disposed_once_dropped(&chromium, context).await;
    }

    async fn is_disposed_once_dropped(chromium: &Chromium, context: Arc<ChromiumContext>) {
        let id = context.context.clone();
        let contexts = || async {
            let reply = chromium
                .browser
                .cdp
                .call(None, "Target.getBrowserContexts", json!({}))
                .await
                .unwrap();
            reply["browserContextIds"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        assert!(contexts().await.contains(&id));
        drop(context);
        for _ in 0..100 {
            if !contexts().await.contains(&id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("context {id} is still in the browser");
    }

    /// A tab with a key held down is never evicted for another: its page and
    /// its held keys stay until the key goes up.
    #[tokio::test]
    async fn a_tab_with_held_keys_is_not_unloaded_to_make_room() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(None).await.unwrap();
        let shift = HeldKey::parse("Shift", 0).unwrap();
        context.key_down(&a, &shift).await.unwrap();
        let refused = context.open_tab(None).await;
        assert!(
            matches!(refused, Err(EngineError::OverBudget(1))),
            "{refused:?}"
        );
        context.key_up(&a, &shift).await.unwrap();
        context.open_tab(None).await.unwrap();
        let usage = context.usage().await.unwrap();
        assert_eq!((usage.loaded_tabs, usage.unloaded_tabs), (1, 1));
    }

    /// #728: reads of one tab after the other, as a site brief makes them,
    /// leave a tab to unload each time.
    #[tokio::test]
    async fn short_reads_of_the_loaded_tabs_do_not_refuse_an_open() {
        let (_chromium, context) = capped_context(2).await;
        let first = context.open_tab(None).await.unwrap();
        let tabs = Arc::new(std::sync::Mutex::new(vec![first]));
        let reads = tokio::spawn({
            let (context, tabs) = (context.clone(), tabs.clone());
            async move {
                loop {
                    let open = tabs.lock().unwrap().clone();
                    for tab in open.iter().rev().take(3) {
                        context.tab_info(tab).await.unwrap();
                    }
                }
            }
        });
        for n in 0..40 {
            let opened = context.open_tab(None).await;
            assert!(opened.is_ok(), "open {n}: {opened:?}");
            tabs.lock().unwrap().push(opened.unwrap());
        }
        assert!(!reads.is_finished());
        reads.abort();
    }

    /// #728: a call that is about to end leaves its tab to unload; one that
    /// goes on does not.
    #[tokio::test]
    async fn an_open_waits_a_moment_for_a_tab_in_use() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(None).await.unwrap();
        let read = context.tab(&a).await.unwrap();
        let asked = Instant::now();
        let refused = context.open_tab(None).await;
        let waited = asked.elapsed();
        assert!(
            matches!(refused, Err(EngineError::OverBudget(1))),
            "{refused:?}"
        );
        assert!(waited >= IN_USE_WAIT, "{waited:?}");
        let ends = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(read);
        };
        // A stall of this thread can use up the wait of an open before the
        // read ends, so this waits longer (#1043).
        let room = context.admit(Duration::from_secs(30));
        let (room, ()) = tokio::join!(room, ends);
        drop(room.unwrap());
        context.open_tab(None).await.unwrap();
        let usage = context.usage().await.unwrap();
        assert_eq!((usage.loaded_tabs, usage.unloaded_tabs), (1, 1));
    }

    /// A page that went away on its own frees its place: the next open is
    /// admitted without a `list_tabs` first (Codex review on #635).
    #[tokio::test]
    async fn a_page_gone_on_its_own_frees_its_place_under_the_budget() {
        let (_chromium, context) = capped_context(1).await;
        let gone = context.open_tab(None).await.unwrap();
        let target = context.tab(&gone).await.unwrap().target.clone();
        context
            .cdp
            .call(None, "Target.closeTarget", json!({ "targetId": target }))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while context.live_targets().await.unwrap().contains_key(&target) {
            assert!(std::time::Instant::now() < deadline, "target never closed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        context.open_tab(None).await.unwrap();
        let usage = context.usage().await.unwrap();
        assert_eq!((usage.loaded_tabs, usage.unloaded_tabs), (1, 0));
    }

    /// An open dropped while it evicts another tab (its client
    /// disconnected) still finishes that eviction: the parked tab never
    /// stays `closing` with nobody to settle it (Codex review on #639).
    #[tokio::test]
    async fn an_open_dropped_mid_eviction_leaves_the_budget_usable() {
        let (_chromium, context) = capped_context(1).await;
        // Drop points from before the eviction to after it.
        for micros in (0..60).map(|i| i * 250) {
            context.open_tab(None).await.unwrap();
            let _ =
                tokio::time::timeout(Duration::from_micros(micros), context.open_tab(None)).await;
            // At the cap: this open evicts again, then every tab closes.
            let settled = async {
                context.open_tab(None).await.unwrap();
                for (tab, _) in context.list_tabs().await.unwrap() {
                    context.close_tab(&tab).await.unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(10), settled)
                .await
                .unwrap_or_else(|_| panic!("stuck after a drop at {micros} µs"));
        }
    }

    /// #868: Chromium forgets a close that comes as the page's first document
    /// does. A few of these cuts hit that moment.
    #[tokio::test]
    async fn an_open_dropped_at_any_moment_leaves_no_page() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (_chromium, context) = capped_context(50).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        // The page comes at once, and waits for its image for good.
        let (asked, mut asks) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut images = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                if !request[..read].starts_with(b"GET / ") {
                    images.push(stream);
                    continue;
                }
                let _ = asked.send(());
                let page = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\
                            connection: close\r\n\r\n<img src='image'>";
                let _ = stream.write_all(page.as_bytes()).await;
            }
        });
        // How long this machine takes from an open to its request. The cuts
        // go from the start of an open to a while after that.
        let mut takes = Duration::ZERO;
        for _ in 0..5 {
            let started = Instant::now();
            tokio::select! {
                _ = asks.recv() => takes = started.elapsed(),
                opened = context.open_tab(Some(&url)) => panic!("loaded: {opened:?}"),
            }
        }
        for round in 0..50 {
            let cuts = (0..4).map(|i| {
                let cut = takes * (round + i * 50) / 100;
                tokio::time::timeout(cut, context.open_tab(Some(&url)))
            });
            futures_util::future::join_all(cuts).await;
        }
        let gone = async {
            while !context.live_targets().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let gone = tokio::time::timeout(Duration::from_secs(10), gone).await;
        let left = context.live_targets().await.unwrap();
        assert!(gone.is_ok(), "pages without a tab: {left:?}");
    }

    /// A trace stop dropped mid-way (its client disconnected) still ends
    /// the trace, saves it, closes its stream and leaves the tab free to
    /// unload (Codex review on #639).
    #[tokio::test]
    async fn a_dropped_trace_stop_still_finishes() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(None).await.unwrap();
        context.trace_start(&a).await.unwrap();
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("t.json");
        let mut stop = Box::pin(context.trace_stop(&a, &file));
        // Polled once: the collection starts, then the call is dropped.
        let waker = std::task::Waker::noop();
        let polled = stop
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        assert!(polled.is_pending());
        drop(stop);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !file.exists() {
            assert!(Instant::now() < deadline, "the trace was never saved");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !context
                .tab(&a)
                .await
                .unwrap()
                .tracing
                .load(Ordering::Relaxed)
        );
        // The collection lets go of the tab just after writing the file.
        while context.unload_idle(Duration::ZERO).await.unwrap() != [a.clone()] {
            assert!(Instant::now() < deadline, "the tab never unloaded");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Dropping the caller leaves its collection in flight. A second stop
    /// must never consume the same Chromium trace stream.
    #[tokio::test]
    async fn a_second_stop_cannot_read_the_dropped_stops_stream() {
        let (_chromium, context) = capped_context(1).await;
        let tab = context.open_tab(None).await.unwrap();
        let out = tempfile::tempdir().unwrap();
        let first = out.path().join("first.json");
        let second = out.path().join("second.json");
        context.trace_start(&tab).await.unwrap();
        let mut stop = Box::pin(context.trace_stop(&tab, &first));
        let waker = std::task::Waker::noop();
        assert!(
            stop.as_mut()
                .poll(&mut std::task::Context::from_waker(waker))
                .is_pending()
        );
        drop(stop);

        let refused = context.trace_stop(&tab, &second).await;
        assert!(matches!(refused, Err(EngineError::Busy(_))), "{refused:?}");
        assert!(!second.exists());
        let deadline = Instant::now() + Duration::from_secs(15);
        while !first.exists() {
            assert!(Instant::now() < deadline, "the first trace was never saved");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let json: Value = serde_json::from_slice(&std::fs::read(first).unwrap()).unwrap();
        assert!(!json["traceEvents"].as_array().unwrap().is_empty());
    }

    /// A trace start dropped before Chromium answered: the trace it
    /// started is ended by the late reply, so the browser can trace again.
    #[tokio::test]
    async fn a_dropped_trace_start_ends_its_trace() {
        let (_chromium, context) = capped_context(2).await;
        let a = context.open_tab(None).await.unwrap();
        let waker = std::task::Waker::noop();
        let out = tempfile::tempdir().unwrap();
        loop {
            let mut start = Box::pin(context.trace_start(&a));
            let mut poll = || (start.as_mut()).poll(&mut std::task::Context::from_waker(waker));
            let mut polled = poll();
            // A lock can hold it up before it asks the browser.
            while polled.is_pending() && !context.traced_lock().contains_key(&a.0) {
                tokio::task::yield_now().await;
                polled = poll();
            }
            if polled.is_pending() {
                drop(start);
                assert!(context.traced_lock().is_empty(), "it keeps nothing");
                break;
            }
            // Answered at once under load: a plain start; stop it, try again.
            drop(start);
            let file = out.path().join("t.json");
            context.trace_stop(&a, &file).await.unwrap();
        }
        let b = context.open_tab(None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match context.trace_start(&b).await {
                Ok(()) => break,
                Err(EngineError::Busy(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("the dropped start's trace never ended: {e}"),
            }
        }
        let file = out.path().join("b.json");
        let summary = context.trace_stop(&b, &file).await.unwrap();
        assert_eq!(summary.passwords.map(|held| held.len()), Some(0));
        // One whose start did not record it says that it does not know.
        context.trace_start(&b).await.unwrap();
        context.traced_lock().clear();
        let summary = context.trace_stop(&b, &file).await.unwrap();
        assert!(summary.passwords.is_none());
    }

    /// A context created after its call was dropped is disposed, not left
    /// in the browser until it exits (Codex review on #639).
    #[tokio::test]
    async fn a_dropped_context_creation_leaves_no_context() {
        let (chromium, _context) = capped_context(1).await;
        let contexts = || async {
            let reply = chromium
                .browser
                .cdp
                .call(None, "Target.getBrowserContexts", json!({}))
                .await
                .unwrap();
            reply["browserContextIds"].as_array().unwrap().len()
        };
        // A browser under load can answer before the first poll returns;
        // then the call simply succeeded, and the count is taken again.
        let waker = std::task::Waker::noop();
        let baseline = loop {
            let baseline = contexts().await;
            let mut create = Box::pin(chromium.create_context());
            let polled = create
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker));
            if polled.is_pending() {
                break baseline;
            }
        };
        // Created by the browser, then disposed by the late reply.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while contexts().await != baseline {
            assert!(
                Instant::now() < deadline,
                "the dropped call's context stayed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A close that failed can still take effect after the browser was
    /// asked whether the page is there. The tab stays unloaded, not loaded
    /// without a page, and keeps the setup that the page took meanwhile.
    #[tokio::test]
    async fn a_page_that_goes_as_its_unload_fails_leaves_the_tab_unloaded() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{origin}/");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let page = "<script>document.title = 'seen=' + sessionStorage.getItem('k')</script>";
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let (_chromium, context) = launched().await;
        let a = context.open_tab(Some(&url)).await.unwrap();
        let item = json!({ "session_storage": { "origin": origin, "items": { "k": "v" } } });
        let add = SetupChange::Add(serde_json::from_value(item).unwrap());
        context.change_setup(&a, add).await.unwrap().unwrap();
        let target = context.tab(&a).await.unwrap().target.clone();
        let lock: Arc<Mutex<()>> = Arc::default();
        let held = lock.clone().lock_owned().await;
        let tab = context
            .park(&a.0, &target, Duration::ZERO, false, None, &lock)
            .await
            .expect("no call uses it");
        let last = LastShown {
            url: url.clone(),
            title: "seen=null".into(),
            revision: tab.revision.get(),
            session_storage: None,
        };
        let mut events = context.events.subscribe();

        // The browser said that the page is there, so it comes back.
        let deadline = Instant::now() + Duration::from_secs(10);
        let left = Left {
            url: url.clone(),
            blank: Some(tab.revision.get()),
        };
        context.come_back(&tab, left).await;
        while context.target_info(&target).await.unwrap().1 != "seen=v" {
            assert!(Instant::now() < deadline, "the page never came back");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Now it goes.
        context.close_target(&target).await;
        while !tab.revision.detached() {
            assert!(Instant::now() < deadline, "the page never went");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let unloaded = context
            .settle_unload(&a.0, tab, &lock, Some(last), false)
            .await;
        drop(held);

        assert!(unloaded);
        assert!(!context.slot(&a, Slot::holds_page).await.unwrap());
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event.kind, TabEventKind::Closed), "{event:?}");
        }
        assert_eq!(context.snapshot(&a).await.unwrap().url, url);
        assert_eq!(context.tab_info(&a).await.unwrap().title, "seen=v");
    }

    /// A page that could not be read was not asked to close either. It stays,
    /// also when another inspector ended its session.
    #[tokio::test]
    async fn an_unload_that_read_nothing_closes_no_page() {
        let (_chromium, context) = launched().await;
        let a = context.open_tab(None).await.unwrap();
        let target = context.tab(&a).await.unwrap().target.clone();
        let lock: Arc<Mutex<()>> = Arc::default();
        let tab = context
            .park(&a.0, &target, Duration::ZERO, false, None, &lock)
            .await
            .expect("no call uses it");
        let session = json!({ "sessionId": tab.session });
        (context.cdp)
            .call(None, "Target.detachFromTarget", session)
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !tab.revision.detached() {
            assert!(Instant::now() < deadline, "the session never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!context.settle_unload(&a.0, tab, &lock, None, false).await);
        assert!(context.slot(&a, Slot::holds_page).await.unwrap());
        assert!(context.live_targets().await.unwrap().contains_key(&target));
    }

    /// A call that waits while the tab closes goes on when the close fails, or
    /// the page that is still there would keep its refs and the mouse button.
    #[tokio::test]
    async fn a_call_waiting_for_a_close_that_fails_runs_on_the_page() {
        let (_chromium, context) = capped_context(1).await;
        let url = "data:text/html,<button>Go</button>";
        let a = context.open_tab(Some(url)).await.unwrap();
        assert!(context.snapshot(&a).await.unwrap().text.contains("e1"));
        let at = [300.0, 300.0];
        let down = DriveInput::Down { at, count: 1 };
        context.drive(&a, &down).await.unwrap();
        let tab = context.tab(&a).await.unwrap();
        assert!(tab.pressed.load(Ordering::Relaxed));
        let turn = tab.turn().await.unwrap();
        let calls = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move {
                let up = DriveInput::Up { at, count: 1 };
                context.drive(&a, &up).await.unwrap();
                context.forget_refs(&a).await.unwrap();
            }
        });
        // This one, the registry's and the release's.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&tab.0) < 3 {
            assert!(Instant::now() < deadline, "the release never got the tab");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let closes = [Closing::start(&tab.0), Closing::start(&tab.0)];
        drop(turn);
        for close in closes {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!calls.is_finished(), "ran while the tab closes");
            assert!(tab.pressed.load(Ordering::Relaxed));
            drop(close);
        }
        calls.await.unwrap();
        assert!(!tab.pressed.load(Ordering::Relaxed));
        let click = context.click(&a, "e1").await;
        assert!(
            matches!(click, Err(EngineError::StaleBeforeInput(_))),
            "{click:?}"
        );
    }

    /// A screenshot can take until Chromium's deadline, also once its caller
    /// has gone. A hand back lets go of the button and goes on.
    #[tokio::test]
    async fn a_release_does_not_wait_out_a_long_screenshot() {
        let (_chromium, context) = capped_context(1).await;
        let page = "data:text/html,<script>onmouseup = () => document.title = 'up'</script>";
        let a = context.open_tab(Some(page)).await.unwrap();
        let at = [300.0, 300.0];
        let down = DriveInput::Down { at, count: 1 };
        context.drive(&a, &down).await.unwrap();
        let tab = context.tab(&a).await.unwrap();
        let _shot = tab.capture.lock().await;
        for input in [
            DriveInput::Move { at, pressed: true },
            DriveInput::Up { at, count: 1 },
        ] {
            let sent = context.drive(&a, &input);
            let sent = tokio::time::timeout(Duration::from_secs(5), sent).await;
            sent.expect("no wait for the screenshot").unwrap();
        }
        // The browser hears of the title a moment after the page sets it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while context.tab_info(&a).await.unwrap().title != "up" {
            assert!(Instant::now() < deadline, "the page got no release");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Nor does a size that nobody waits for any more keep the tab: a hand back
    /// and a close would wait as long (#1053).
    #[tokio::test]
    async fn a_size_given_up_during_a_long_screenshot_leaves_the_tab_free() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(Some("about:blank")).await.unwrap();
        let tab = context.tab(&a).await.unwrap();
        let shot = tab.capture.lock().await;
        let size = |width| Some(Viewport::new(width, 500, 1.0));
        let sized = context.set_viewport(&a, size(700));
        let sized = tokio::time::timeout(Duration::from_millis(300), sized).await;
        sized.expect_err("the screenshot is still taken");
        let freed = tokio::time::timeout(Duration::from_secs(5), context.forget_refs(&a)).await;
        freed.expect("the tab's turn").unwrap();
        drop(shot);
        assert_eq!(tab.sizing.lock().await.explicit, None);
        context.set_viewport(&a, size(710)).await.unwrap();
        assert_eq!(context.viewport_sample(&tab).await.unwrap()[0], 710.0);
    }

    /// Input that ends before the page is drawn as it was leaves the wait to
    /// the next one.
    #[tokio::test]
    async fn an_input_cut_off_after_a_screenshot_leaves_the_wait_to_the_next() {
        let (_chromium, context) = capped_context(1).await;
        let a = context
            .open_tab(Some("data:text/html,<p>page"))
            .await
            .unwrap();
        context.screenshot(&a, &Area::Viewport).await.unwrap();
        let tab = context.tab(&a).await.unwrap();
        assert!(tab.captured.load(Ordering::Relaxed));
        // The page is still as it was drawn for a clip.
        tab.clips.send_modify(|clips| clips.open += 1);
        let click = DriveInput::Click {
            at: [300.0, 300.0],
            count: 1,
            extend: false,
        };
        let cut = tokio::time::timeout(Duration::from_millis(100), context.drive(&a, &click));
        assert!(cut.await.is_err());
        assert!(tab.captured.load(Ordering::Relaxed));
        tab.clips.send_modify(|clips| clips.open -= 1);
        context.drive(&a, &click).await.unwrap();
        assert!(!tab.captured.load(Ordering::Relaxed));
    }

    /// A call that waits for its turn while the tab closes fails like any
    /// call on a closed tab. It must not describe the blank page that a tab
    /// with request rules is left on first (review of #645).
    #[tokio::test]
    async fn a_call_waiting_while_its_tab_closes_finds_no_tab() {
        let (_chromium, context) = capped_context(2).await;
        let url = "data:text/html,<title>kept</title>";
        let a = context.open_tab(Some(url)).await.unwrap();
        let rule = json!({ "url": "http://nowhere.test/*", "action": "block" });
        let rule = RuleChange::Add(serde_json::from_value(rule).unwrap());
        context
            .change_request_rules(&a, rule)
            .await
            .unwrap()
            .unwrap();
        let tab = context.tab(&a).await.unwrap();
        let turn = tab.turn().await.unwrap();
        let shot = tab.capture.lock().await;
        let snapshot = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move { context.snapshot(&a).await.map(|_| ()) }
        });
        let screenshot = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move { context.screenshot(&a, &Area::Viewport).await.map(|_| ()) }
        });
        // This one, the registry's and one of each call.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&tab.0) < 4 {
            assert!(Instant::now() < deadline, "the calls never got the tab");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let closing = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move { context.close_tab(&a).await }
        });
        while !tab.leaving.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "the page was never left");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop((turn, shot));
        for call in [snapshot, screenshot] {
            let answer = call.await.unwrap();
            assert!(
                matches!(&answer, Err(EngineError::UnknownTab(id)) if *id == a.0),
                "{answer:?}"
            );
        }
        closing.await.unwrap().unwrap();
        // Closed for good, also for one that still holds it.
        let late = tab.turn().await.map(drop);
        assert!(matches!(late, Err(EngineError::UnknownTab(_))), "{late:?}");
    }

    /// Serves a page titled `kept`, from the second request on only after
    /// `delay`, or with `None` answers that there is no page.
    async fn slow_to_return(delay: impl Into<Option<Duration>>) -> String {
        returns_with(delay.into(), String::new()).await
    }

    /// [`slow_to_return`], with `more` in the page from the second request on.
    async fn returns_with(delay: Option<Duration>, more: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut first = true;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                if !request[..read].starts_with(b"GET / ") {
                    continue;
                }
                let (wait, more) = match first {
                    true => (Some(Duration::ZERO), String::new()),
                    false => (delay, more.clone()),
                };
                first = false;
                tokio::spawn(async move {
                    let Some(wait) = wait else {
                        let none = b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
                        let _ = stream.write_all(none).await;
                        return;
                    };
                    tokio::time::sleep(wait).await;
                    let page = format!("<title>kept</title><button>Go</button>{more}");
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                        page.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        url
    }

    /// A tab on `url` with a request rule, so that its page is left before the
    /// tab closes, in a browser that closes no page.
    async fn ruled_and_kept(context: &ChromiumContext, url: &str) -> TabId {
        let tab = context.open_tab(Some(url)).await.unwrap();
        let rule = json!({ "url": "http://nowhere.test/*", "action": "block" });
        let rule = RuleChange::Add(serde_json::from_value(rule).unwrap());
        let added = context.change_request_rules(&tab, rule).await;
        added.unwrap().unwrap();
        context.closes_fail.store(true, Ordering::Relaxed);
        tab
    }

    /// #624: a refused popup that does not close yet hears of no location
    /// either, also with the permission.
    #[tokio::test]
    async fn a_refused_popup_never_learns_where_the_computer_is() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            adopt_popups: true,
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = chromium.create_context().await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            // Asks for a position in the popup that it opens without a click.
            let page = "<script>if (opener) navigator.geolocation.getCurrentPosition(
                () => { opener.said = 'a position' },
                (e) => { opener.said = 'error ' + e.code }, { timeout: 3000 });
                else open('/')</script>";
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let asked = SetupPermission {
            origin: origin.clone(),
            state: PermissionState::Granted,
        };
        let granted = test_setup::permit(&context.cdp, &context.context, &asked);
        granted.await.unwrap();
        context.closes_fail.store(true, Ordering::Relaxed);
        let tab = context.open_tab(Some(&origin)).await.unwrap();
        let live = context.tab(&tab).await.unwrap();
        let said = async {
            loop {
                let said = context
                    .call(
                        &live,
                        "Runtime.evaluate",
                        json!({ "expression": "window.said" }),
                    )
                    .await
                    .unwrap();
                if let Some(said) = said["result"]["value"].as_str() {
                    break said.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let said = tokio::time::timeout(Duration::from_secs(10), said).await;
        assert_eq!(said.expect("the popup asks"), "error 2");

        // The popup that does not close holds up the scan, which then finds a
        // tab that has a location by now, and leaves it that.
        let there = json!({ "location": { "latitude": 1, "longitude": 2 } });
        let there = SetupChange::Add(serde_json::from_value(there).unwrap());
        let other = context.open_tab(None).await.unwrap();
        context.change_setup(&other, there).await.unwrap().unwrap();
        // The page loads only once the scan let it go.
        context.navigate(&other, &origin).await.unwrap();
        let live = context.tab(&other).await.unwrap();
        let ask = json!({ "awaitPromise": true, "expression":
            "new Promise((done) => navigator.geolocation.getCurrentPosition(
                (p) => done(p.coords.latitude), (e) => done('error ' + e.code)))" });
        let said = context.call(&live, "Runtime.evaluate", ask).await.unwrap();
        assert_eq!(said["result"]["value"], 1, "{said}");
        context.closes_fail.store(false, Ordering::Relaxed);
    }

    /// #735: a page can take longer to come back after a close that failed
    /// than the close waits for it. Chromium holds back most calls until then,
    /// but takes a screenshot of the blank page.
    #[tokio::test]
    async fn a_call_after_a_failed_close_finds_the_page_that_came_back() {
        let (_chromium, context) = capped_context(2).await;
        let url = slow_to_return(LEAVE_TIMEOUT + Duration::from_secs(2)).await;
        let a = ruled_and_kept(&context, &url).await;
        let shoot = async |context: Arc<ChromiumContext>, a: TabId| {
            context.screenshot(&a, &Area::Viewport).await.map(|s| s.png)
        };
        let kept = shoot(context.clone(), a.clone()).await.unwrap();
        for unloads in [false, true] {
            let tab = context.tab(&a).await.unwrap();
            let target = tab.target.clone();
            let mut waiting = None;
            if unloads {
                drop(tab);
                let unloaded = context.unload(&a.0, &target, Duration::ZERO, false, None);
                assert_eq!(unloaded.await, Some(false));
            } else {
                // A call that waits for its turn as the close starts.
                let turn = tab.capture.clone().lock_owned().await;
                waiting = Some(tokio::spawn(shoot(context.clone(), a.clone())));
                let deadline = Instant::now() + Duration::from_secs(10);
                while Arc::strong_count(&tab.0) < 3 {
                    assert!(Instant::now() < deadline, "the call never got the tab");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let close = tokio::spawn({
                    let (context, a) = (context.clone(), a.clone());
                    async move { context.close_tab(&a).await }
                });
                while !tab.is_closing() {
                    assert!(Instant::now() < deadline, "the close never started");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                drop((turn, tab));
                assert!(close.await.unwrap().is_err());
            }

            // Nobody is told of the blank page nor reloads it, and the tab
            // does not unload there.
            assert!(context.tab(&a).await.unwrap().is_returning());
            assert_eq!(context.tab_info(&a).await.unwrap().url, url);
            // Input to other tabs would wait for these.
            for input in [DriveInput::Reload, DriveInput::Paste("x".into())] {
                let given = context.drive(&a, &input).await;
                let refused = matches!(given, Err(EngineError::Timeout(_)));
                // Dropped while the page is on its way, as other input is.
                let dropped = matches!((&input, &given), (DriveInput::Paste(_), Ok(_)));
                assert!(refused || dropped, "{given:?}");
            }
            let again = context.unload(&a.0, &target, Duration::ZERO, false, None);
            assert_eq!(again.await, None, "unloaded at the blank page");

            let shot = match waiting {
                Some(call) => call.await.unwrap(),
                None => shoot(context.clone(), a.clone()).await,
            };
            assert!(shot.unwrap() == kept, "unloads: {unloads}: another page");
        }
    }

    /// #735: while the page of a failed close is on its way, a call that waits
    /// for it holds up neither a hand back nor a load of another page.
    #[tokio::test]
    async fn a_tab_whose_page_does_not_come_back_loads_another() {
        let (_chromium, context) = capped_context(2).await;
        let url = slow_to_return(Duration::from_secs(600)).await;
        let a = ruled_and_kept(&context, &url).await;
        assert!(context.close_tab(&a).await.is_err());
        let waiting = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move { context.snapshot(&a).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "described the blank page");
        let other = "data:text/html,<title>other</title>";
        let within = Duration::from_secs(10);
        tokio::time::timeout(within, async {
            context.forget_refs(&a).await.unwrap();
            context.navigate(&a, other).await.unwrap();
            assert_eq!(waiting.await.unwrap().unwrap().url, other);
        })
        .await
        .expect("held up by the call that waits");
        // It also closes, once it can.
        context.closes_fail.store(false, Ordering::Relaxed);
        context.close_tab(&a).await.unwrap();
        assert!(context.list_tabs().await.unwrap().is_empty());
    }

    /// #735: a server can answer that there is no page any more. The blank one
    /// is still not the tab's, also not for the next close that fails.
    #[tokio::test]
    async fn a_page_that_is_gone_after_a_failed_close_leaves_an_error() {
        let (_chromium, context) = capped_context(2).await;
        let url = slow_to_return(None).await;
        let a = ruled_and_kept(&context, &url).await;
        for _ in 0..2 {
            assert!(context.close_tab(&a).await.is_err());
            let seen = context.snapshot(&a).await;
            assert!(matches!(seen, Err(EngineError::Timeout(_))), "{seen:?}");
            let shot = context.screenshot(&a, &Area::Viewport).await.map(drop);
            assert!(matches!(shot, Err(EngineError::Timeout(_))), "{shot:?}");
            assert_eq!(context.tab_info(&a).await.unwrap().url, url);
            assert_eq!(context.list_tabs().await.unwrap()[0].1.url, url);
            let tab = context.tab(&a).await.unwrap();
            let left = tab.returning.borrow().as_ref().map(|now| now.url.clone());
            assert_eq!(left.as_ref(), Some(&url));
        }
        // It makes room for another tab, and a later call tries its page.
        context.set_max_loaded_tabs(Some(1)).unwrap();
        context.closes_fail.store(false, Ordering::Relaxed);
        let b = context.open_tab(None).await.unwrap();
        assert_eq!(context.tab_info(&a).await.unwrap().url, url);
        context.close_tab(&b).await.unwrap();
        let other = "data:text/html,<title>other</title>";
        context.navigate(&a, other).await.unwrap();
        assert_eq!(context.snapshot(&a).await.unwrap().url, other);
    }

    /// #735: an unload that fails holds up the tab that needs the place only
    /// until its page is back, not until all of the page has loaded.
    #[tokio::test]
    async fn a_failed_unload_does_not_wait_for_the_whole_page() {
        let (_chromium, context) = capped_context(1).await;
        // Connects, and is never answered.
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let image = stalled.local_addr().unwrap();
        let more = format!("<img src='http://{image}/'>");
        let url = returns_with(Some(Duration::ZERO), more).await;
        let a = ruled_and_kept(&context, &url).await;
        let target = context.tab(&a).await.unwrap().target.clone();
        let unload = context.unload(&a.0, &target, Duration::ZERO, false, None);
        assert_eq!(unload.await, Some(false));
        let tab = context.tab(&a).await.unwrap();
        assert!(tab.is_returning(), "waited for the image");
        assert!(context.snapshot(&a).await.unwrap().text.contains("Go"));
    }

    /// #735: a page that never left for the blank one is still the tab's when
    /// it does not load again.
    #[tokio::test]
    async fn a_page_that_did_not_leave_before_a_failed_close_stays() {
        let (_chromium, context) = capped_context(1).await;
        let url = slow_to_return(None).await;
        let a = context.open_tab(Some(&url)).await.unwrap();
        let tab = context.tab(&a).await.unwrap();
        let left = Left {
            url: url.clone(),
            blank: None,
        };
        context.come_back(&tab, left).await;
        assert_eq!(context.snapshot(&a).await.unwrap().url, url);
    }

    /// #735: the second of two closes must not take the blank page of the
    /// first for the tab's own.
    #[tokio::test]
    async fn two_closes_that_fail_leave_the_tab_its_page() {
        let (_chromium, context) = capped_context(2).await;
        let url = slow_to_return(Duration::from_millis(500)).await;
        let a = ruled_and_kept(&context, &url).await;
        let target = context.tab(&a).await.unwrap().target.clone();
        let close = || {
            let (context, a) = (context.clone(), a.clone());
            tokio::spawn(async move { context.close_tab(&a).await })
        };
        let first = close();
        let deadline = Instant::now() + Duration::from_secs(10);
        while context.target_info(&target).await.unwrap().0 != "about:blank" {
            assert!(Instant::now() < deadline, "the page was never left");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let second = close();
        for close in [first, second] {
            assert!(close.await.unwrap().is_err());
        }
        assert_eq!(context.snapshot(&a).await.unwrap().url, url);
        assert_eq!(context.tab_info(&a).await.unwrap().title, "kept");
    }

    /// #735: the service hands a tab back under the lock that every person's
    /// input takes.
    #[tokio::test]
    async fn forgetting_refs_does_not_wait_for_a_close() {
        let (_chromium, context) = capped_context(1).await;
        let url = "data:text/html,<button>Go</button>";
        let a = context.open_tab(Some(url)).await.unwrap();
        assert!(context.snapshot(&a).await.unwrap().text.contains("e1"));
        let tab = context.tab(&a).await.unwrap();
        // It waits for a call, until a close starts.
        let turn = tab.turn().await.unwrap();
        let forget = tokio::spawn({
            let (context, a) = (context.clone(), a.clone());
            async move { context.forget_refs(&a).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!forget.is_finished(), "the call may resolve its ref again");
        let close = Closing::start(&tab.0);
        let within = Duration::from_secs(5);
        let forgot = tokio::time::timeout(within, forget).await;
        forgot.expect("waits for the close").unwrap().unwrap();
        // The close failed: the ref is stale on the page that stays.
        drop((turn, close));
        let click = context.click(&a, "e1").await;
        assert!(
            matches!(click, Err(EngineError::StaleBeforeInput(_))),
            "{click:?}"
        );
    }

    /// #763: what a feature or the notes clear while an unload fails is gone
    /// from the page that comes back.
    #[tokio::test]
    async fn a_clear_during_an_unload_reaches_the_page_that_comes_back() {
        let (_chromium, context) = capped_context(2).await;
        let url = "data:text/html,<button>One</button>";
        let a = context.open_tab(Some(url)).await.unwrap();
        let found = context.locate(&a, "button").await.unwrap().unwrap();
        let revision = context.tab_info(&a).await.unwrap().revision;
        let item = OverlayItem {
            r#ref: found.r#ref.clone(),
            badge: Some("One".into()),
            outline: false,
        };
        let marker = clast_browser_engine::MarkerTarget {
            note: "n1".into(),
            r#ref: found.r#ref,
            ..Default::default()
        };
        let layers = "[...(globalThis.__clastOverlay?.layers.keys() ?? [])].length";
        for unloads in [false, true] {
            if !unloads {
                let (item, marker) = (std::slice::from_ref(&item), std::slice::from_ref(&marker));
                let drawn = context.set_overlay(&a, "reporter", revision, item);
                drawn.await.unwrap();
                let placed = context.set_markers(&a, Some(revision), marker);
                placed.await.unwrap();
                let page = context.tab(&a).await.unwrap();
                assert_eq!(context.in_world(&page, layers).await.unwrap(), 2);
            }
            let target = context.tab(&a).await.unwrap().target.clone();
            let lock: Arc<Mutex<()>> = Arc::default();
            let held = lock.clone().lock_owned().await;
            let parked = context.park(&a.0, &target, Duration::ZERO, false, None, &lock);
            let tab = parked.await.expect("no call uses it");
            let clears = tokio::spawn({
                let (context, a) = (context.clone(), a.clone());
                async move {
                    tokio::try_join!(
                        context.clear_overlay(&a, "reporter"),
                        context.set_markers(&a, None, &[]),
                    )
                }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            let last = unloads.then(|| LastShown {
                url: url.into(),
                title: String::new(),
                revision,
                session_storage: None,
            });
            if unloads {
                context.close_target(&target).await;
            }
            let unloaded = context.settle_unload(&a.0, tab, &lock, last, unloads);
            assert_eq!(unloaded.await, unloads);
            drop(held);
            clears.await.unwrap().unwrap();
            if unloads {
                let loaded = context.slot(&a, Slot::holds_page).await;
                assert!(!loaded.unwrap(), "a clear loaded the page");
            } else {
                let page = context.tab(&a).await.unwrap();
                assert_eq!(context.in_world(&page, layers).await.unwrap(), 0);
            }
        }
    }

    /// Closing a tab whose unload is still closing its page waits for that
    /// unload, so the tab keeps its place until the page is gone (Codex
    /// review on #635).
    #[tokio::test]
    async fn closing_a_tab_mid_unload_waits_for_its_page_to_close() {
        let (_chromium, context) = capped_context(1).await;
        let a = context.open_tab(None).await.unwrap();
        let lock: Arc<Mutex<()>> = Arc::default();
        let held = lock.clone().lock_owned().await;
        let target = {
            let mut registry = context.tabs.lock().await;
            let Some(Slot::Live(tab)) = registry.remove(&a.0) else {
                panic!("a is loaded")
            };
            let parked = Parked {
                info: TabInfo {
                    url: "about:blank".into(),
                    title: String::new(),
                    revision: tab.revision.get(),
                    can_go_back: false,
                    can_go_forward: false,
                    opener: None,
                },
                refs: Refs::default(),
                log: tab.log.clone(),
                restoring: lock.clone(),
                restoring_page: Weak::new(),
                loading: Arc::default(),
                closing: true,
                session_storage: None,
                viewport: None,
                media: MediaFeatures::default(),
                device: DeviceEmulation::default(),
                network: NetworkConditions::default(),
                setup: Arc::default(),
                rules: Arc::default(),
            };
            registry.insert(a.0.clone(), Slot::Unloaded(Box::new(parked)));
            tab.target.clone()
        };
        let closing = tokio::spawn({
            let context = context.clone();
            let a = a.clone();
            async move { context.close_tab(&a).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!closing.is_finished(), "closed while a's page is open");
        assert_eq!(context.usage().await.unwrap().loaded_tabs, 1);

        // The unload closes the page and finishes.
        context.close_target(&target).await;
        if let Some(Slot::Unloaded(p)) = context.tabs.lock().await.get_mut(&a.0) {
            p.closing = false;
        }
        drop(held);
        closing.await.unwrap().unwrap();
        let usage = context.usage().await.unwrap();
        assert_eq!((usage.loaded_tabs, usage.unloaded_tabs), (0, 0));
    }

    #[test]
    fn refs_go_stale_when_the_document_changes_and_never_repeat() {
        let mut refs = Refs::default();
        refs.enter(1);
        assert_eq!(refs.assign(10), "e1");
        assert_eq!(refs.assign(11), "e2");
        assert_eq!(refs.assign(10), "e1", "same element keeps its ref");
        assert_eq!(refs.resolve("e2").unwrap().node, 11);

        refs.enter(2);
        assert!(matches!(refs.resolve("e1"), Err(EngineError::StaleRef(_))));
        assert_eq!(refs.assign(10), "e3", "counter continues across documents");
        assert!(matches!(
            refs.resolve("e9"),
            Err(EngineError::UnknownRef(_))
        ));
        assert!(matches!(
            refs.resolve("x1"),
            Err(EngineError::UnknownRef(_))
        ));

        refs.forget();
        assert!(matches!(refs.resolve("e3"), Err(EngineError::StaleRef(_))));
        assert_eq!(refs.assign(10), "e4", "a forgotten element gets a new ref");
    }

    #[test]
    fn click_point_is_the_center_of_the_visible_part() {
        let vp = (800.0, 600.0);
        assert_eq!(
            visible_center(&json!([0, 0, 10, 0, 10, 20, 0, 20]), vp),
            Some((5.0, 10.0))
        );
        // 2000 px wide from the left edge: the visible part is 0..800.
        assert_eq!(
            visible_center(&json!([0, 0, 2000, 0, 2000, 40, 0, 40]), vp),
            Some((400.0, 20.0))
        );
        assert_eq!(visible_center(&json!([0, 0, 0, 0, 0, 0, 0, 0]), vp), None);
        // Entirely off-screen.
        assert_eq!(
            visible_center(&json!([900, 0, 950, 0, 950, 20, 900, 20]), vp),
            None
        );
    }
}
