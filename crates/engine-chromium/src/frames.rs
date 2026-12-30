//! Elements in a page's frames: which document a ref belongs to, reading
//! the frames for a snapshot, and input to an element inside one.
//!
//! Backend DOM node ids are counted per renderer process, so a frame that
//! navigates to another process can give the id of an old element to a new
//! one. A ref in a frame therefore names the frame's document by its loader
//! id, and is stale once the frame shows another.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use clast_browser_engine::drive_script::SEND_PASTE;
use clast_browser_engine::{EngineError, Result};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::snapshot::{self, Document};
use crate::{
    FRAME_WITHIN, FrameWorld, INPUT_WORLD, MAX_FRAME_DEPTH, Shared, Tab, keys, lock_frames,
    lock_held, str_field, verdict,
};

/// How many frames of a page a snapshot reads; it marks the others unread.
pub(crate) const MAX_FRAMES: usize = 64;

/// How long a snapshot waits for one frame: a renderer that does not answer
/// leaves its frame unread, not the page.
pub(crate) const READ_WITHIN: Duration = Duration::from_secs(2);

/// How long focus and the pointer get to reach a frame. The browser process
/// passes both on to a frame with a renderer of its own.
const REACH_WITHIN: Duration = Duration::from_secs(1);

/// Run on an element: its document's viewport, and its boxes in it.
const BOXES: &str = "function () {
    const boxes = Array.from(this.getClientRects(), (r) => [r.left, r.top, r.right, r.bottom]);
    return JSON.stringify([[innerWidth, innerHeight], boxes]);
}";

/// Run on a frame element: its document's viewport, where the frame's
/// content starts in it, how much a transform scales that, and where it
/// starts in the element's border box.
const PLACE: &str = "function () {
    const box = this.getBoundingClientRect();
    const style = getComputedStyle(this);
    const inset = [
        this.clientLeft + parseFloat(style.paddingLeft),
        this.clientTop + parseFloat(style.paddingTop),
    ];
    const scale = [box.width / this.offsetWidth || 1, box.height / this.offsetHeight || 1];
    const at = [box.left + inset[0] * scale[0], box.top + inset[1] * scale[1]];
    return JSON.stringify([[innerWidth, innerHeight], at, scale, inset]);
}";

/// Run on an element: notes where the pointer moves in its document from now
/// on, for [`HEARD`].
const LISTEN: &str = "function () {
    globalThis.__clastPointer?.stop();
    const heard = new AbortController();
    const pointer = globalThis.__clastPointer = { at: null, stop: () => heard.abort() };
    for (const type of ['pointermove', 'mousemove']) {
        addEventListener(type, (event) => {
            if (event.isTrusted) pointer.at = [event.clientX, event.clientY];
        }, { capture: true, signal: heard.signal });
    }
}";

/// Run on an element after [`LISTEN`]: whether the pointer came to `(x, y)`.
/// Events round to whole pixels.
const HEARD: &str = "function (x, y) {
    const at = globalThis.__clastPointer?.at;
    if (!at || Math.abs(at[0] - x) > 1 || Math.abs(at[1] - y) > 1) return 'elsewhere';
    globalThis.__clastPointer.stop();
    return 'ok';
}";

/// Run on a frame element: whether the focus is in it.
const FOCUSED: &str = "function () {
    return this.getRootNode().activeElement === this ? 'ok' : 'elsewhere';
}";

/// Run on an element, or on a closed shadow root: the element with the focus
/// in its document, or in that root, as far as open shadow roots lead. An
/// image named `activeElement` hides the document's own, hence the prototypes.
const ACTIVE: &str = "function () {
    const getter = (proto, name) => {
        const get = Object.getOwnPropertyDescriptor(proto, name).get;
        return (node) => get.call(node);
    };
    const inRoot = getter(ShadowRoot.prototype, 'activeElement');
    const shadowOf = getter(Element.prototype, 'shadowRoot');
    let at = this instanceof ShadowRoot
        ? inRoot(this)
        : getter(Document.prototype, 'activeElement')(document);
    for (let root; at && (root = shadowOf(at));) {
        const inner = inRoot(root);
        if (!inner) break;
        at = inner;
    }
    return at;
}";

/// Called with what [`ACTIVE`] finds: whether it is a field text goes into.
/// Nothing can be hidden in one, unlike in an element that is [`EDITABLE`].
const FIELD: &str = "(at) => at instanceof HTMLInputElement
    ? /^(text|search|url|tel|email|password|number)$/.test(at.type) && !at.readOnly
    : at instanceof HTMLTextAreaElement && !at.readOnly";

/// Run on an element that is no [`FIELD`]: whether text goes into it. An
/// `EditContext` takes text for an element that holds none itself.
const EDITABLE: &str = "function () {
    const field = this instanceof HTMLInputElement || this instanceof HTMLTextAreaElement;
    return !field && Boolean(this.isContentEditable || this.editContext);
}";

/// Run on a frame element: whether its document can read the one it shows. No
/// for an `embed`, which does not say.
const READABLE: &str = "function () { return Boolean(this.contentDocument); }";

/// Run on the closed shadow root that has the focus, or on the document
/// without one, with the payload and what had the focus: sends the `paste`
/// event there, or to a [`FIELD`] that has the focus now. `elsewhere`, and
/// nobody hears of it, for anything else: it can hide a frame. The same with
/// `own` if the document cannot read all those around it: the frame shows
/// another one than when it was found.
fn paste_script() -> String {
    format!(
        "function (text, had, own) {{
    const active = {ACTIVE};
    const root = this instanceof ShadowRoot;
    const at = active.call(this)
        ?? (root ? active.call(this.host.getRootNode()) : null);
    // Without a body nothing has the focus. In a root that means it left.
    const target = at ?? (root ? null : document.documentElement);
    let here = target && (at === had || ({FIELD})(at))
        && Document.prototype.hasFocus.call(document);
    for (let view = window; own && view !== view.parent; view = view.parent) {{
        here &&= view.frameElement;
        if (!here) break;
    }}
    return here ? ({SEND_PASTE})(target, text) : 'elsewhere';
}}"
    )
}

/// Where the focus is.
pub(crate) struct Focus {
    /// Why not, if a document on the way there cannot be read.
    pub(crate) document: Result<FocusedDocument>,
    /// Whether a frame on the way there is of another origin than the document
    /// around it, or the way ends in a frame without what has the focus.
    pub(crate) foreign: bool,
}

/// The document that has the focus.
pub(crate) struct FocusedDocument {
    /// Whether what has the focus in it takes text.
    pub(crate) takes_text: bool,
    /// The innermost closed shadow root around that, or the one of the host
    /// that has the focus itself.
    root: Option<i64>,
    /// What has the focus. Not always known for a text field.
    element: Option<i64>,
    /// Its isolated world, which no other document gets: the session and the
    /// context.
    pub(crate) document: (String, i64),
}

impl FrameWorld {
    fn focused(&self, takes_text: bool) -> FocusedDocument {
        FocusedDocument {
            takes_text,
            root: None,
            element: None,
            document: (self.session.clone(), self.context),
        }
    }
}

/// The elements that can show another document.
const FRAME_OWNERS: [&str; 4] = ["iframe", "frame", "object", "embed"];

/// A document a frame shows.
#[derive(Debug)]
pub(crate) struct FrameDocument {
    frame: String,
    loader: String,
    session: String,
    /// The frame element, in the document around it.
    element: Element,
    /// Known once the document was read, before any ref names it.
    origin: OnceLock<String>,
}

/// An element by its backend DOM node id, and the frame it is in; none for
/// one in the page's own document.
#[derive(Clone, Debug)]
pub(crate) struct Element {
    pub(crate) node: i64,
    pub(crate) frame: Option<Arc<FrameDocument>>,
}

impl FrameDocument {
    /// Chromium's id of the frame, which its next documents keep.
    pub(crate) fn id(&self) -> &str {
        &self.frame
    }

    pub(crate) fn loader(&self) -> &str {
        &self.loader
    }

    /// `scheme://host:port`, or `null` for one with no origin of its own.
    pub(crate) fn origin(&self) -> &str {
        self.origin.get().map_or("null", String::as_str)
    }
}

impl From<i64> for Element {
    fn from(node: i64) -> Self {
        Self { node, frame: None }
    }
}

impl Element {
    /// The session of the renderer the element is in.
    pub(crate) fn session<'a>(&'a self, tab: &'a Tab) -> &'a str {
        self.frame.as_ref().map_or(&tab.session, |f| &f.session)
    }

    /// The element, then the frame elements around it.
    pub(crate) fn outwards(&self) -> Vec<&Element> {
        let mut through = vec![self];
        while let Some(frame) = &through[through.len() - 1].frame {
            through.push(&frame.element);
        }
        through
    }

    /// Tells the frame's document from any other; none for the page's own.
    pub(crate) fn loader(&self) -> Option<&str> {
        self.frame.as_ref().map(|f| f.loader())
    }
}

/// What has the focus in a document, for a person's text.
enum TextFocus {
    /// An element of the document.
    Element(FocusedDocument),
    /// The frame with this id, and whether it is of another origin.
    Frame(String, bool),
}

/// An element as an object in the isolated world of its document.
pub(crate) struct Object {
    pub(crate) session: String,
    pub(crate) id: String,
}

/// `frame` in a `Page.getFrameTree` reply's `frameTree`.
fn find_frame<'a>(tree: &'a Value, frame: &str) -> Option<&'a Value> {
    if tree["frame"]["id"] == frame {
        return Some(&tree["frame"]);
    }
    let children = tree["childFrames"].as_array()?;
    children.iter().find_map(|child| find_frame(child, frame))
}

/// The closed shadow root of a `DOM.describeNode` node: a script cannot look
/// into one from outside.
fn closed_root(node: &Value) -> Option<i64> {
    let roots = node["shadowRoots"].as_array()?;
    let root = roots.iter().find(|r| r["shadowRootType"] == "closed")?;
    root["backendNodeId"].as_i64()
}

impl Shared {
    /// Whether the frame still shows `document`.
    async fn shows(&self, tab: &Tab, document: &FrameDocument) -> Result<bool> {
        let session = Some(document.session.as_str());
        let tree = self.frame_call(tab, session, "Page.getFrameTree", json!({}));
        match tree.await {
            Ok(tree) => Ok(find_frame(&tree["frameTree"], &document.frame)
                .is_some_and(|frame| frame["loaderId"] == document.loader)),
            // The session went with the frame.
            Err(EngineError::Engine(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether `element`'s document is gone, or the page is past `revision`.
    pub(crate) async fn moved(&self, tab: &Tab, revision: u64, element: &Element) -> Result<bool> {
        if tab.revision.get() != revision {
            return Ok(true);
        }
        match &element.frame {
            Some(frame) => Ok(!self.shows(tab, frame).await?),
            None => Ok(false),
        }
    }

    /// The isolated world of the document `element` is in. Chromium answers
    /// the same one for each call until the frame navigates.
    pub(crate) async fn world_of(&self, tab: &Tab, element: &Element) -> Result<i64> {
        let Some(frame) = &element.frame else {
            return self.isolated_world(tab).await;
        };
        let params = json!({ "frameId": frame.frame, "worldName": INPUT_WORLD });
        let world = self
            .frame_call(
                tab,
                Some(&frame.session),
                "Page.createIsolatedWorld",
                params,
            )
            .await?;
        world["executionContextId"]
            .as_i64()
            .ok_or_else(|| EngineError::Engine("isolated world without a context".into()))
    }

    /// Frees the objects of `group` in `element`'s renderer.
    pub(crate) async fn release(&self, tab: &Tab, element: &Element, group: &str) {
        let params = json!({ "objectGroup": group });
        let session = Some(element.session(tab));
        let _ = self
            .frame_call(tab, session, "Runtime.releaseObjectGroup", params)
            .await;
    }

    /// The page's document and those of its frames, each with the frame it
    /// is in. A frame that cannot be read, or that navigates meanwhile, is
    /// left out and marked in the document around it. Last, which of them
    /// their frame no longer showed after all were read.
    pub(crate) async fn documents(
        &self,
        tab: &Tab,
        show_revealed_passwords: bool,
    ) -> Result<(
        Vec<Document>,
        Vec<Option<Arc<FrameDocument>>>,
        HashSet<usize>,
    )> {
        let mut documents = vec![
            self.document(tab, &Element::from(0), show_revealed_passwords)
                .await?,
        ];
        let mut frames: Vec<Option<Arc<FrameDocument>>> = vec![None];
        let mut around = vec![0];
        let mut level = 0..1;
        for _ in 0..MAX_FRAME_DEPTH {
            let mut found: Vec<(usize, i64)> = level
                .flat_map(|i| documents[i].frames.keys().map(move |&node| (i, node)))
                .collect();
            found.sort_unstable();
            found.truncate(MAX_FRAMES + 1 - documents.len());
            let reads = found.iter().map(|&(i, node)| {
                let frame = frames[i].clone();
                let read =
                    self.frame_document(tab, Element { node, frame }, show_revealed_passwords);
                tokio::time::timeout(READ_WITHIN, read)
            });
            let reads = join_all(reads).await;
            level = documents.len()..documents.len();
            for ((parent, node), read) in found.into_iter().zip(reads) {
                match read {
                    Ok(Ok((document, frame))) => {
                        let shown = documents.len();
                        documents[parent].frames.insert(node, Some(shown));
                        documents.push(document);
                        frames.push(Some(frame));
                        around.push(parent);
                    }
                    Ok(Err(
                        e @ (EngineError::DialogOpen(_)
                        | EngineError::DialogOpened(_)
                        | EngineError::Crashed(_)),
                    )) => return Err(e),
                    Ok(Err(_)) | Err(_) => {}
                }
            }
            level.end = documents.len();
            if level.is_empty() {
                break;
            }
        }
        // What was read of a document that is gone would get refs into the
        // next one.
        let shown = frames.iter().map(|frame| async {
            match frame {
                Some(frame) => tokio::time::timeout(READ_WITHIN, self.shows(tab, frame))
                    .await
                    .map_or(None, Result::ok),
                None => Some(true),
            }
        });
        let mut gone = HashSet::new();
        for (i, shown) in join_all(shown).await.into_iter().enumerate() {
            if shown == Some(false) {
                gone.insert(i);
            }
            if shown != Some(true) {
                for frame in documents[around[i]].frames.values_mut() {
                    if *frame == Some(i) {
                        *frame = None;
                    }
                }
            }
        }
        Ok((documents, frames, gone))
    }

    /// The document the frame `element` shows.
    async fn frame_document(
        &self,
        tab: &Tab,
        element: Element,
        show_revealed_passwords: bool,
    ) -> Result<(Document, Arc<FrameDocument>)> {
        let around = element.session(tab).to_owned();
        let node = json!({ "backendNodeId": element.node });
        let node = self
            .frame_call(tab, Some(&around), "DOM.describeNode", node)
            .await?;
        let frame = str_field(&node["node"], "frameId")?;
        let session = tab.revision.frame_session(&frame).unwrap_or(around);
        let tree = self
            .frame_call(tab, Some(&session), "Page.getFrameTree", json!({}))
            .await?;
        let shown = find_frame(&tree["frameTree"], &frame)
            .ok_or_else(|| EngineError::Engine("the frame is gone".into()))?;
        let frame = Arc::new(FrameDocument {
            loader: str_field(shown, "loaderId")?,
            frame,
            session,
            element,
            origin: OnceLock::new(),
        });
        // Any node: only its document counts.
        let within = Element {
            node: 0,
            frame: Some(frame.clone()),
        };
        let mut document = self.document(tab, &within, show_revealed_passwords).await?;
        // The frame tree has only the URL's: a `srcdoc` frame has the one of
        // the page around it.
        let origin = json!({
            "expression": "origin",
            "contextId": self.world_of(tab, &within).await?,
            "returnByValue": true,
        });
        let session = Some(within.session(tab));
        let origin = self
            .frame_call(tab, session, "Runtime.evaluate", origin)
            .await?;
        document.origin = str_field(&origin["result"], "value")?;
        let _ = frame.origin.set(document.origin.clone());
        Ok((document, frame))
    }

    /// The accessibility tree of the document `within` is in.
    async fn document(
        &self,
        tab: &Tab,
        within: &Element,
        show_revealed_passwords: bool,
    ) -> Result<Document> {
        let frame = within.frame.as_ref();
        let session = Some(within.session(tab));
        let (mut missing, passwords) = self
            .snapshot_elements(tab, within, show_revealed_passwords)
            .await?;
        let params = frame.map_or(json!({}), |f| json!({ "frameId": f.frame }));
        let mut tree = self
            .frame_call(tab, session, "Accessibility.getFullAXTree", params)
            .await?;
        let draggable = missing.keys().copied().collect();
        let mut nodes = match tree["nodes"].take() {
            Value::Array(nodes) => nodes,
            _ => Vec::new(),
        };
        if !missing.is_empty() {
            for node in &nodes {
                if let Some(backend) = node["backendDOMNodeId"].as_i64() {
                    missing.remove(&backend);
                }
            }
        }
        let params = json!({ "computedStyles": [] });
        if !missing.is_empty()
            && let Ok(dom) = self
                .frame_call(tab, session, "DOMSnapshot.captureSnapshot", params)
                .await
            && let Some(document) = match frame {
                None => dom["documents"].get(0),
                Some(frame) => dom["documents"].as_array().and_then(|documents| {
                    documents.iter().find(|d| {
                        let id = d["frameId"].as_u64().map(|i| &dom["strings"][i as usize]);
                        id.is_some_and(|id| *id == frame.frame)
                    })
                }),
            }
        {
            snapshot::restore_draggables(&mut nodes, &missing, document);
        }
        let frames: HashMap<_, _> = snapshot::frame_elements(&nodes)
            .map(|node| (node, None))
            .collect();
        Ok(Document {
            nodes,
            draggable,
            passwords,
            origin: String::new(),
            frames,
        })
    }

    /// Waits until the focus is in the document of `element`, so that a key or
    /// text does not go to another one. Where in it is the page's choice.
    pub(crate) async fn focus_reaches(&self, tab: &Tab, r: &str, element: &Element) -> Result<()> {
        let deadline = Instant::now() + REACH_WITHIN;
        let wait = async |why: &str| {
            if Instant::now() >= deadline {
                return Err(EngineError::NotInteractable(r.to_owned(), why.into()));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(())
        };
        let group = "clast-focus";
        let stays = async {
            while self.focus_below(tab, r, element, group).await? {
                wait("the focus is in a frame below it").await?;
            }
            Ok(())
        }
        .await;
        self.release(tab, element, group).await;
        stays?;
        for frame in &element.outwards()[1..] {
            let holds = async {
                let object = self.isolated_element(tab, r, frame, group).await?;
                while self.on_isolated(tab, &object, FOCUSED, json!([])).await? != "ok" {
                    wait("the focus is not in its frame").await?;
                }
                Ok(())
            }
            .await;
            self.release(tab, frame, group).await;
            holds?;
        }
        Ok(())
    }

    /// Whether the focus of `element`'s document is in a frame of it. Not for
    /// a frame element of the page itself: its text is for what it shows.
    async fn focus_below(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
        group: &str,
    ) -> Result<bool> {
        let mut within = element.clone();
        loop {
            let object = self.isolated_element(tab, r, &within, group).await?;
            let session = Some(object.session.as_str());
            let active = json!({
                "objectId": object.id,
                "functionDeclaration": ACTIVE,
                "objectGroup": group,
            });
            let active = self
                .frame_call(tab, session, "Runtime.callFunctionOn", active)
                .await?;
            let Some(active) = active["result"]["objectId"].as_str() else {
                return Ok(false);
            };
            let node = json!({ "objectId": active, "depth": 0 });
            let node = self
                .frame_call(tab, session, "DOM.describeNode", node)
                .await?;
            let node = &node["node"];
            let owner = node["localName"].as_str().unwrap_or_default();
            if FRAME_OWNERS.contains(&owner) && node["frameId"].is_string() {
                return Ok(element.frame.is_some() || node["backendNodeId"] != element.node);
            }
            let Some(closed) = closed_root(node) else {
                return Ok(false);
            };
            within.node = closed;
        }
    }

    /// Whether what has the focus takes text. Chromium does not ask: it puts
    /// inserted and composed text into the last text field, and the focus with
    /// it. True for a page that cannot be read: its text goes where it did.
    pub(crate) async fn focus_takes_text(&self, tab: &Tab) -> bool {
        let focus = self.text_focus_now(tab).await.document.ok();
        focus.is_none_or(|focus| focus.takes_text)
    }

    pub(crate) async fn text_focus_now(&self, tab: &Tab) -> Focus {
        let mut foreign = false;
        let document = self.find_text_focus(tab, &mut foreign).await;
        Focus { document, foreign }
    }

    /// Sets `foreign` for [`Focus::foreign`], also when it fails.
    async fn find_text_focus(&self, tab: &Tab, foreign: &mut bool) -> Result<FocusedDocument> {
        let page = Element::from(0);
        let mut world = Arc::new(self.element_world(tab, &page).await?);
        let mut focus = self.text_focus(tab, &world).await;
        if focus.is_err() {
            self.forget_world(tab).await;
        }
        if let Err(EngineError::Engine(_)) = focus {
            world = Arc::new(self.element_world(tab, &page).await?);
            focus = self.text_focus(tab, &world).await;
        }
        let mut depth = 0;
        let mut crossed = false;
        loop {
            let frame = match focus? {
                TextFocus::Element(focused) => {
                    *foreign = crossed;
                    return Ok(focused);
                }
                TextFocus::Frame(frame, of_another) => {
                    crossed |= of_another;
                    // Until what has the focus is found.
                    *foreign = true;
                    frame
                }
            };
            // Each one from there on can take the whole wait below.
            if depth == MAX_FRAME_DEPTH {
                return Ok(world.focused(true));
            }
            depth += usize::from(crossed);
            let inner = self.text_focus_in(tab, &world, frame);
            (world, focus) = if crossed {
                tokio::time::timeout(FRAME_WITHIN, inner)
                    .await
                    .map_err(|_| EngineError::Engine("a frame did not answer".into()))??
            } else {
                // As busy as the page itself, whose process it is in.
                inner.await?
            };
        }
    }

    /// The isolated world of the document `element` is in.
    async fn element_world(&self, tab: &Tab, element: &Element) -> Result<FrameWorld> {
        Ok(FrameWorld {
            cdp: self.cdp.clone(),
            session: element.session(tab).to_owned(),
            attached: false,
            context: self.world_of(tab, element).await?,
        })
    }

    /// What has the focus in the document of `element`, which is in a frame.
    pub(crate) async fn focus_beside(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
    ) -> Result<FocusedDocument> {
        let stale = || EngineError::StaleRef(r.to_owned());
        let found = async {
            let world = self.element_world(tab, element).await?;
            self.text_focus(tab, &world).await
        }
        .await;
        // It can be the focus of the frame's next document.
        if self.moved(tab, tab.revision.get(), element).await? {
            return Err(stale());
        }
        match found? {
            TextFocus::Element(focused) => Ok(focused),
            TextFocus::Frame(..) => Err(stale()),
        }
    }

    /// Sends the `paste` event to what has the focus in `focus`: `insert`,
    /// `cancelled` by the page, or `elsewhere` if the focus is not there any
    /// more, or the page is past `revision`. Then nobody hears of it. For an
    /// `element` in a frame its document may hear, else only one of the page's
    /// own origin.
    pub(crate) async fn send_paste(
        &self,
        tab: &Tab,
        revision: u64,
        element: &Element,
        focus: &FocusedDocument,
        text: &str,
    ) -> Result<String> {
        const GROUP: &str = "clast-paste";
        let (session, context) = &focus.document;
        let session = Some(session.as_str());
        let sent = async {
            let mut call = json!({
                "functionDeclaration": paste_script(),
                "arguments": [{ "value": text }, { "value": null }, { "value": element.frame.is_none() }],
                "returnByValue": true,
            });
            let object = async |node: i64| {
                let node = json!({
                    "backendNodeId": node,
                    "executionContextId": context,
                    "objectGroup": GROUP,
                });
                let node = self
                    .frame_call(tab, session, "DOM.resolveNode", node)
                    .await?;
                Ok::<_, EngineError>(node["object"]["objectId"].clone())
            };
            if let Some(element) = focus.element {
                call["arguments"][1] = json!({ "objectId": object(element).await? });
            }
            call["objectId"] = match focus.root {
                Some(root) => object(root).await?,
                None => {
                    let document = json!({
                        "expression": "document",
                        "contextId": context,
                        "objectGroup": GROUP,
                    });
                    let document = self.frame_call(tab, session, "Runtime.evaluate", document);
                    document.await?["result"]["objectId"].clone()
                }
            };
            // Another renderer can give a context the same number. The object
            // ends with its document.
            if self.moved(tab, revision, element).await? {
                return Err(EngineError::Engine("another document came".into()));
            }
            self.frame_call(tab, session, "Runtime.callFunctionOn", call)
                .await
        }
        .await;
        let release = json!({ "objectGroup": GROUP });
        self.cdp
            .send_and_forget(session, "Runtime.releaseObjectGroup", release);
        match sent {
            Ok(sent) => Ok(sent["result"]["value"].as_str().unwrap_or("").to_owned()),
            // The document or the element is gone.
            Err(EngineError::Engine(_)) => Ok("elsewhere".to_owned()),
            Err(e) => Err(e),
        }
    }

    /// [`Self::text_focus`] in `frame`, a frame of `parent`'s document.
    async fn text_focus_in(
        &self,
        tab: &Tab,
        parent: &FrameWorld,
        frame: String,
    ) -> Result<(Arc<FrameWorld>, Result<TextFocus>)> {
        let known = lock_frames(tab).worlds.get(&frame).cloned();
        if let Some(world) = known
            && let Ok(focus) = self.text_focus(tab, &world).await
        {
            return Ok((world, Ok(focus)));
        }
        // Not seen before, or it shows another document now.
        let world = Arc::new(self.frame_world(tab, parent, &frame).await?);
        lock_frames(tab).worlds.insert(frame, world.clone());
        let focus = self.text_focus(tab, &world).await;
        Ok((world, focus))
    }

    /// What has the focus in the document of `world`.
    async fn text_focus(&self, tab: &Tab, world: &FrameWorld) -> Result<TextFocus> {
        const GROUP: &str = "clast-text-focus";
        let session = Some(world.session.as_str());
        // At once, so that the page cannot move the focus in between.
        let look = format!(
            "function () {{ const at = ({ACTIVE}).call(this); return ({FIELD})(at) || at; }}"
        );
        let found = async {
            let mut within = json!({ "executionContextId": world.context });
            let mut root = None;
            let mut host: Option<(Option<i64>, String)> = None;
            let element = |takes_text, root, element| {
                let focused = world.focused(takes_text);
                TextFocus::Element(FocusedDocument {
                    root,
                    element,
                    ..focused
                })
            };
            let editable = async |object: &str| {
                let call = json!({
                    "objectId": object,
                    "functionDeclaration": EDITABLE,
                    "returnByValue": true,
                });
                let told = self.frame_call(tab, session, "Runtime.callFunctionOn", call);
                Ok::<_, EngineError>(told.await?["result"]["value"] == true)
            };
            loop {
                within["functionDeclaration"] = json!(look);
                within["objectGroup"] = json!(GROUP);
                let active = self
                    .frame_call(tab, session, "Runtime.callFunctionOn", within)
                    .await?;
                let Some(active) = active["result"]["objectId"].as_str() else {
                    if active["result"]["value"] == true {
                        return Ok(element(true, root, None));
                    }
                    // Nothing in a closed shadow root: its host has the focus.
                    return Ok(match host {
                        Some((at, host)) => element(editable(&host).await?, root, at),
                        None => element(false, root, None),
                    });
                };
                let node = json!({ "objectId": active, "depth": 0 });
                let node = self
                    .frame_call(tab, session, "DOM.describeNode", node)
                    .await?;
                let node = &node["node"];
                let at = node["backendNodeId"].as_i64();
                if FRAME_OWNERS.contains(&node["localName"].as_str().unwrap_or_default()) {
                    // Without a frame it is a plugin, such as a PDF's form.
                    let Some(frame) = node["frameId"].as_str() else {
                        return Ok(element(true, root, at));
                    };
                    let readable = json!({
                        "objectId": active,
                        "functionDeclaration": READABLE,
                        "returnByValue": true,
                    });
                    // Without an answer the frame counts as foreign.
                    let readable = self
                        .frame_call(tab, session, "Runtime.callFunctionOn", readable)
                        .await
                        .is_ok_and(|told| told["result"]["value"] == true);
                    return Ok(TextFocus::Frame(frame.to_owned(), !readable));
                }
                let Some(closed) = closed_root(node) else {
                    return Ok(element(editable(active).await?, root, at));
                };
                (root, host) = (Some(closed), Some((at, active.to_owned())));
                let node = json!({
                    "backendNodeId": closed,
                    "executionContextId": world.context,
                    "objectGroup": GROUP,
                });
                let node = self
                    .frame_call(tab, session, "DOM.resolveNode", node)
                    .await?;
                within = json!({ "objectId": node["object"]["objectId"] });
            }
        }
        .await;
        let release = json!({ "objectGroup": GROUP });
        self.cdp
            .send_and_forget(session, "Runtime.releaseObjectGroup", release);
        found
    }

    /// The loader ids of the frame documents refs name that are gone.
    pub(crate) async fn gone_documents(&self, tab: &Tab) -> HashSet<String> {
        let known: HashMap<String, Arc<FrameDocument>> = {
            let refs = tab.refs.lock().await;
            let framed = refs.by_ref.values().filter_map(|e| e.frame.clone());
            framed.map(|f| (f.loader.clone(), f)).collect()
        };
        let checks = known.values().map(|frame| async {
            let shows = tokio::time::timeout(READ_WITHIN, self.shows(tab, frame)).await;
            matches!(shows, Ok(Ok(false))).then(|| frame.loader.clone())
        });
        join_all(checks).await.into_iter().flatten().collect()
    }

    /// A click on an element inside a frame: as for one in the page, with
    /// each document on the way checked at the point the click goes through.
    pub(crate) async fn click_in_frame(&self, tab: &Tab, r: &str, element: &Element) -> Result<()> {
        let group = "clast-click";
        let through = element.outwards();
        let ready = self.point_in_frame(tab, r, &through, group).await;
        // Not waited for: the press follows the last check at once.
        for element in &through {
            let release = json!({ "objectGroup": group });
            let session = Some(element.session(tab));
            self.cdp
                .send_and_forget(session, "Runtime.releaseObjectGroup", release);
        }
        self.press_at(tab, ready?).await
    }

    /// Scrolls to the element, moves the pointer onto it and checks that it
    /// arrived: the point in the page.
    async fn point_in_frame(
        &self,
        tab: &Tab,
        r: &str,
        through: &[&Element],
        group: &str,
    ) -> Result<[f64; 2]> {
        let hidden = || EngineError::NotInteractable(r.to_owned(), "no visible box".into());
        let mut objects = Vec::new();
        for element in through {
            objects.push(self.isolated_element(tab, r, element, group).await?);
        }
        let target = &objects[0];
        self.scroll_to(tab, r, target, None).await?;
        let (view, boxes): ([f64; 2], Vec<[f64; 4]>) = self.measure(tab, target, BOXES).await?;
        let mut shown = boxes
            .into_iter()
            .find_map(|b| visible(b, view))
            .ok_or_else(hidden)?;
        // Where each frame's content starts in the document around it, and
        // its scale there.
        let mut places = Vec::new();
        for frame in &objects[1..] {
            let place: Place = self.measure(tab, frame, PLACE).await?;
            let [left, top] = place.3;
            let rect = [
                shown[0] + left,
                shown[1] + top,
                shown[2] + left,
                shown[3] + top,
            ];
            self.scroll_to(tab, r, frame, Some(rect)).await?;
            let (view, at, scale, _): Place = self.measure(tab, frame, PLACE).await?;
            let out = |x: f64, axis: usize| x * scale[axis] + at[axis];
            let [left, top, right, bottom] = shown;
            shown = visible(
                [out(left, 0), out(top, 1), out(right, 0), out(bottom, 1)],
                view,
            )
            .ok_or_else(hidden)?;
            places.push((at, scale));
        }
        let point = [(shown[0] + shown[2]) / 2.0, (shown[1] + shown[3]) / 2.0];
        // The same point in each document, the element's first.
        let mut points = vec![point];
        for (at, scale) in places.iter().rev() {
            let [x, y] = points[points.len() - 1];
            points.push([(x - at[0]) / scale[0], (y - at[1]) / scale[1]]);
        }
        points.reverse();

        let hits = async || {
            for (object, point) in objects.iter().zip(&points) {
                verdict(r, &self.hit_check(tab, object, *point).await?, "ok")?;
            }
            Ok::<_, EngineError>(())
        };
        self.on_isolated(tab, target, LISTEN, json!([])).await?;
        let deadline = Instant::now() + REACH_WITHIN;
        let modifiers = keys::modifiers(&lock_held(tab));
        loop {
            self.call(
                tab,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": point[0], "y": point[1], "modifiers": modifiers }),
            )
            .await?;
            hits().await?;
            // The browser picks the renderer by the last frame it drew, which
            // a scroll can be ahead of.
            let [x, y] = points[0];
            let at = json!([{ "value": x }, { "value": y }]);
            if self.on_isolated(tab, target, HEARD, at).await? == "ok" {
                // The hover can have replaced the frame's document or put
                // something over the element.
                self.element(tab, r).await?;
                hits().await?;
                return Ok(point);
            }
            if Instant::now() >= deadline {
                let why = "the pointer does not reach its frame";
                return Err(EngineError::NotInteractable(r.to_owned(), why.into()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Scrolls `object`, or `rect` in its border box, into view.
    async fn scroll_to(
        &self,
        tab: &Tab,
        r: &str,
        object: &Object,
        rect: Option<[f64; 4]>,
    ) -> Result<()> {
        let mut params = json!({ "objectId": object.id });
        if let Some([left, top, right, bottom]) = rect {
            params["rect"] =
                json!({ "x": left, "y": top, "width": right - left, "height": bottom - top });
        }
        self.on_element(
            tab,
            r,
            &object.session,
            "DOM.scrollIntoViewIfNeeded",
            params,
        )
        .await
        .map(drop)
    }

    async fn measure<T: serde::de::DeserializeOwned>(
        &self,
        tab: &Tab,
        object: &Object,
        function: &str,
    ) -> Result<T> {
        let got = self.on_isolated(tab, object, function, json!([])).await?;
        serde_json::from_str(&got).map_err(|e| EngineError::Engine(format!("frame geometry: {e}")))
    }
}

/// What [`PLACE`] answers.
type Place = ([f64; 2], [f64; 2], [f64; 2], [f64; 2]);

/// The part of a box `[left, top, right, bottom]` inside the viewport.
fn visible([left, top, right, bottom]: [f64; 4], [width, height]: [f64; 2]) -> Option<[f64; 4]> {
    let part = [
        left.max(0.0),
        top.max(0.0),
        right.min(width),
        bottom.min(height),
    ];
    (part[2] - part[0] > 1.0 && part[3] - part[1] > 1.0).then_some(part)
}

#[cfg(test)]
mod tests {
    use clast_browser_engine::{Context, Engine};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Semaphore;

    use super::*;
    use crate::{Chromium, LaunchOptions, Refs, default_cache_dir, ensure_chrome};

    fn within(loader: &str, node: i64) -> Element {
        Element {
            node,
            frame: Some(Arc::new(FrameDocument {
                frame: "F".into(),
                loader: loader.into(),
                session: "S".into(),
                element: Element::from(1),
                origin: OnceLock::new(),
            })),
        }
    }

    #[test]
    fn refs_tell_documents_apart_and_let_go_of_a_gone_one() {
        let mut refs = Refs::default();
        refs.enter(1);
        assert_eq!(refs.assign(5), "e1");
        assert_eq!(refs.assign(within("L1", 5)), "e2");
        assert_eq!(refs.assign(within("L2", 5)), "e3", "the same node id");
        assert_eq!(refs.assign(within("L1", 5)), "e2");
        refs.retire(&HashSet::from(["L1".to_owned()]));
        assert!(matches!(refs.resolve("e2"), Err(EngineError::StaleRef(_))));
        assert_eq!(refs.resolve("e1").unwrap().node, 5);
        assert_eq!(refs.resolve("e3").unwrap().loader(), Some("L2"));
        assert_eq!((refs.by_ref.len(), refs.by_node.len()), (2, 2));
    }

    /// Serves `page`. `/told?WHAT` is answered once `/wait` was asked for,
    /// that once `/arrived` was, and any other `/told` never.
    async fn serve(page: fn(&str) -> &'static str, what: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let [told, arrived] = [(); 2].map(|()| Arc::new(Semaphore::new(0)));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (told, arrived) = (told.clone(), arrived.clone());
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    let read = stream.read(&mut request).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&request[..read]).into_owned();
                    let path = request.split(' ').nth(1).unwrap_or_default();
                    match path.split_once('?').unwrap_or((path, "")) {
                        ("/told", asked) if asked != what => std::future::pending().await,
                        ("/told", _) => told.acquire().await.unwrap().forget(),
                        ("/wait", _) => {
                            told.add_permits(1);
                            arrived.acquire().await.unwrap().forget();
                        }
                        ("/arrived", _) => arrived.add_permits(1),
                        _ => {}
                    }
                    let body = page(path).replace("PORT", &port.to_string());
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close";
                    let length = body.len();
                    let reply = format!("{head}\r\ncontent-length: {length}\r\n\r\n{body}");
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        port
    }

    /// #656: `Trap`, two frames down in a renderer of its own, is read after
    /// the frames beside those around it. Its read has one of them navigate or
    /// hang, and ends once that happened, so before the last check.
    #[tokio::test]
    async fn a_root_whose_frame_left_during_the_snapshot_is_stale() {
        const ASK: &str = "const ask = (path) => { const r = new XMLHttpRequest();\
            r.open('GET', path, false); r.send(); };";
        // What a request ends with when the machine's network changes, and how
        // a frame then shows for good. The page is opened again (#718).
        const CHANGED: &str = "net::ERR_NETWORK_CHANGED";
        const ERROR_PAGE: &str = "[frame=null]";
        let page = |path: &str| match path {
            "/" => {
                "<iframe title=Moves src=/moves></iframe>\
                 <iframe title=Hangs src=http://hangs.localhost:PORT/hangs></iframe>\
                 <iframe title=Outer src=/outer></iframe>"
            }
            "/moves" => {
                "<button>Moves</button><iframe title=In src=/in></iframe>\
                 <script>fetch('/told?move').then(() => location = '/next')</script>"
            }
            "/in" => "<button>In</button>",
            "/next" => "<button>Next</button><script>fetch('/arrived')</script>",
            "/hangs" => {
                "<button>Hangs</button><script>fetch('/told?hang').then(() => {\
                 const r = new XMLHttpRequest(); r.open('GET', '/arrived', false); r.send();\
                 for (const end = Date.now() + 5000; Date.now() < end;); })</script>"
            }
            "/outer" => "<iframe title=Middle src=/middle></iframe>",
            "/middle" => "<iframe title=Trap src=http://trap.localhost:PORT/trap></iframe>",
            "/trap" => {
                "<button>Trap</button>\
                 <iframe title=Deep src=http://127.0.0.1:PORT/deep></iframe>"
            }
            "/deep" => {
                "<button>Deep</button>\
                 <script>fetch('/told?deep').then(() => location = '/next')</script>"
            }
            _ => "",
        };
        let exe = tokio::task::spawn_blocking(|| ensure_chrome(&default_cache_dir()))
            .await
            .unwrap()
            .unwrap();
        let opts = LaunchOptions {
            no_sandbox: std::env::var_os("CLAST_BROWSER_NO_SANDBOX").is_some_and(|v| v == "1"),
            isolate_sites: true,
            ..LaunchOptions::default()
        };
        let chromium = Chromium::launch(&exe, &opts).await.unwrap();
        let context = &chromium.create_context().await.unwrap();
        let root = async |name: &str, what: &'static str| {
            let named = |text: &str, name: &str| {
                let (_, rest) = text.split_once(&format!("- button \"{name}\" [ref="))?;
                Some(rest.split_once(']')?.0.to_owned())
            };
            let missing = |text: &str| {
                let mut all = vec!["Moves", "In", "Hangs", "Trap", "Deep"];
                all.retain(|name| named(text, name).is_none());
                all
            };
            let mut text = String::new();
            let ready = async {
                loop {
                    let port = serve(page, what).await;
                    let url = format!("http://127.0.0.1:{port}/");
                    text.clear();
                    let tab = match context.open_tab(Some(&url)).await {
                        Err(EngineError::NavigationFailed(why)) if why.contains(CHANGED) => {
                            continue;
                        }
                        opened => opened.unwrap(),
                    };
                    while !text.contains(ERROR_PAGE) {
                        text = context.snapshot(&tab).await.unwrap().text;
                        if missing(&text).is_empty() {
                            return tab;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    context.close_tab(&tab).await.unwrap();
                }
            };
            let ready = tokio::time::timeout(Duration::from_secs(20), ready).await;
            let tab = ready.unwrap_or_else(|_| panic!("no {:?} in\n{text}", missing(&text)));
            let (root, trap) = named(&text, name).zip(named(&text, "Trap")).unwrap();
            let page = context.tab(&tab).await.unwrap();
            if what == "hide" {
                let hide = "document.querySelector('iframe').contentDocument\
                            .querySelector('iframe').style.display = 'none'";
                context.in_world(&page, hide).await.unwrap();
            } else {
                let trap = context.element(&page, &trap).await.unwrap();
                let arm = json!({
                    "expression": format!(
                        "{ASK} const {{ refs }} = __clastPasswordFields;\
                         Object.defineProperty(__clastPasswordFields, 'refs', {{ get() {{\
                             ask('/wait'); return refs; }} }})"
                    ),
                    "contextId": context.world_of(&page, &trap).await.unwrap(),
                });
                let session = Some(trap.session(&page));
                let armed = context.frame_call(&page, session, "Runtime.evaluate", arm);
                let armed = armed.await.unwrap();
                assert!(armed.get("exceptionDetails").is_none(), "{armed}");
            }
            let started = Instant::now();
            let read = context.snapshot_root(&tab, &root).await;
            let took = started.elapsed();
            // `Trap` may still wait, and the next tab would share its renderer.
            context.close_tab(&tab).await.unwrap();
            (read.map(|part| part.text), took)
        };
        // One after the other: the tabs share their renderers. A snapshot this
        // slow gave up on `Trap` before the others acted.
        let in_time = async |name: &str, what: &'static str, within: Duration| {
            for _ in 0..5 {
                let (read, took) = root(name, what).await;
                if took < within {
                    return read;
                }
            }
            panic!("{name}: every snapshot was too slow");
        };
        let moved = in_time("Moves", "move", READ_WITHIN).await;
        let below = in_time("In", "move", READ_WITHIN).await;
        // Another document is read in its frame, after `Trap`.
        let replaced = in_time("Deep", "deep", READ_WITHIN).await;
        // Its last check waits as long as the read of `Trap` may.
        let hung = in_time("Hangs", "hang", READ_WITHIN * 2).await;
        assert!(matches!(moved, Err(EngineError::StaleRef(_))), "{moved:?}");
        assert!(matches!(below, Err(EngineError::StaleRef(_))), "{below:?}");
        let stale = matches!(replaced, Err(EngineError::StaleRef(_)));
        assert!(stale, "{replaced:?}");
        assert_eq!(root("In", "hide").await.0.unwrap(), "");
        let retry = matches!(&hung, Err(EngineError::Engine(why)) if why.ends_with("; retry"));
        assert!(retry, "{hung:?}");
    }

    /// #684: the script's own error, not that its reply has no object.
    #[tokio::test]
    async fn a_failed_snapshot_script_says_why() {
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
        let tab = context.open_tab(Some("data:text/html,<p>x")).await.unwrap();
        let page = context.tab(&tab).await.unwrap();
        let broken = "__clastPasswordFields.mark = () => { throw new Error('broken') }";
        context.in_world(&page, broken).await.unwrap();
        let why = context.snapshot(&tab).await.unwrap_err().to_string();
        assert!(why.contains("snapshot script failed"), "{why}");
        assert!(why.contains("broken"), "{why}");
    }
}
